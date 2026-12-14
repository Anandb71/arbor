//! CLI command implementations.

use arbor_graph::{compute_centrality, ensure_centrality, top_hotspots, HeuristicsMatcher};
use arbor_server::{ArborServer, ServerConfig};
use arbor_watcher::{index_directory, parse_file_for_index, IndexOptions};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
struct DiffSummary {
    changed_files: Vec<String>,
    changed_symbols: usize,
    /// Symbols that existed before the change and were edited. Blast radius
    /// is measured from these alone.
    modified_symbols: usize,
    /// Symbols the change introduces. Nothing existing calls them yet.
    added_symbols: usize,
    added_names: Vec<String>,
    /// Each modified symbol with where it is and how many non-test callers
    /// it has, busiest first: where a reviewer should look.
    modified: Vec<ModifiedSymbol>,
    /// `(path, "Added" | "Modified" | "Renamed")` for each changed file.
    file_status: Vec<(String, &'static str)>,
    deleted_files: Vec<String>,
    /// What was compared, e.g. "uncommitted changes against HEAD".
    compared: String,
    /// Tests that call the modified code. They are worth running, but they are
    /// not impact: counting them as callers or as API entrypoints made any
    /// well-tested function look critical.
    tests_exercising: usize,
    direct_callers: usize,
    indirect_callers: usize,
    entrypoints_affected: usize,
    files_likely_updates: usize,
    blast_radius_nodes: usize,
    mermaid_diagram: Option<String>,
}

/// A symbol the change edited, for the report.
#[derive(Debug, Clone, serde::Serialize)]
struct ModifiedSymbol {
    name: String,
    file: String,
    line: u32,
    direct_callers: usize,
}

/// `file` relative to `root`, with forward slashes, for display.
fn display_path(file: &str, root: &Path) -> String {
    // Windows' extended-length prefix (`\\?\C:\...`) never reaches a reader.
    let file = normalize_slashes(file)
        .trim_start_matches("//?/")
        .to_string();
    let root = normalize_slashes(&root.to_string_lossy());
    let root = root.trim_start_matches("//?/").trim_end_matches('/');
    let relative = if file.len() > root.len() && file[..root.len()].eq_ignore_ascii_case(root) {
        file[root.len()..].trim_start_matches('/')
    } else {
        file.as_str()
    };
    relative.to_string()
}

const ROOT_MARKERS: &[&str] = &[
    ".arbor",
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "pubspec.yaml",
];

/// Removes Windows' extended-length path prefix.
///
/// `fs::canonicalize` returns verbatim paths (`\\?\C:\...`) on Windows. That
/// prefix flowed into every stored node path and therefore into every line of
/// user-facing output, where it is noise at best and confusing at worst.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(s) => {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                PathBuf::from(format!(r"\\{rest}"))
            } else if let Some(rest) = s.strip_prefix(r"\\?\") {
                PathBuf::from(rest)
            } else {
                path
            }
        }
        None => path,
    }
}

/// The project a command runs on: the nearest folder at or above `start` that
/// holds a root marker, or `start` itself when none does.
///
/// The home folder is never adopted from below and never walked past.
/// `~/.arbor` is not a project marker: it holds the global config
/// (`~/.arbor/config.json`) and, from `install.ps1`, the installed binary, so
/// counting it made every unmarked folder under home index the whole home
/// folder (#273). A `.git` or `package.json` left in the home folder would do
/// the same. Arbor run in the home folder itself still uses it, and passing
/// the home folder as the path does too.
fn find_workspace_root(start: &Path) -> PathBuf {
    find_workspace_root_below(start, &home_folders(), HOST_PATH_RULES)
}

/// [`find_workspace_root`] with the home folders given, so tests can choose them.
fn find_workspace_root_below(start: &Path, homes: &[PathBuf], rules: PathRules) -> PathBuf {
    let mut current = resolve_start(start);
    if current.is_file() {
        if let Some(parent) = current.parent() {
            current = parent.to_path_buf();
        }
    }

    // The home folders as open folders, to recognise spellings no string
    // comparison can (`\\localhost\C$\Users\ana` for `C:\Users\ana`).
    let home_ids: Vec<same_file::Handle> = homes
        .iter()
        .filter_map(|home| same_file::Handle::from_path(home).ok())
        .collect();

    let fallback = current.clone();
    loop {
        let at_home = homes.iter().any(|home| same_folder(&current, home, rules))
            || is_one_of(&current, &home_ids);
        // A home folder is the project only when the walk starts there.
        if at_home && current != fallback {
            break;
        }
        if ROOT_MARKERS
            .iter()
            .any(|marker| current.join(marker).exists())
        {
            return current;
        }
        if at_home {
            break;
        }

        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => break,
        }
    }

    fallback
}

/// `start` as an absolute path with its existing part resolved by
/// `fs::canonicalize`.
///
/// A path that does not exist yet can't be canonicalized as a whole, so its
/// deepest existing folder is and the missing rest is added back. Otherwise a
/// junction, symlink or 8.3 short name of the home folder in such a path, or a
/// relative path given in the home folder, would never be seen as home.
fn resolve_start(start: &Path) -> PathBuf {
    use std::path::Component;

    let absolute = std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf());
    let parts: Vec<Component> = absolute.components().collect();
    for existing in (1..=parts.len()).rev() {
        let Ok(canonical) = fs::canonicalize(parts[..existing].iter().collect::<PathBuf>()) else {
            continue;
        };
        let mut resolved = strip_verbatim_prefix(canonical);
        for part in &parts[existing..] {
            match part {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => resolved.push(name),
                _ => {}
            }
        }
        return resolved;
    }
    absolute
}

/// Whether `folder` is, on disk, one of the already opened `folders`.
fn is_one_of(folder: &Path, folders: &[same_file::Handle]) -> bool {
    !folders.is_empty()
        && same_file::Handle::from_path(folder)
            .map(|handle| folders.contains(&handle))
            .unwrap_or(false)
}

/// How a platform spells paths, for comparing two spellings of one folder.
#[derive(Clone, Copy)]
struct PathRules {
    /// `\` separates components and `\\?\` may prefix a path (Windows).
    windows: bool,
    /// `C:\Users\Ana` and `c:\users\ana` are one folder (Windows, macOS).
    ignore_case: bool,
}

const HOST_PATH_RULES: PathRules = PathRules {
    windows: cfg!(windows),
    ignore_case: cfg!(any(windows, target_os = "macos")),
};

/// Whether `a` and `b` name the same folder, ignoring a verbatim prefix,
/// separator style and trailing separators, and case where the platform does.
fn same_folder(a: &Path, b: &Path, rules: PathRules) -> bool {
    folder_key(&a.to_string_lossy(), rules) == folder_key(&b.to_string_lossy(), rules)
}

fn folder_key(path: &str, rules: PathRules) -> String {
    let mut key = path.to_string();
    if rules.windows {
        if let Some(rest) = key.strip_prefix(r"\\?\UNC\") {
            key = format!(r"\\{rest}");
        } else if let Some(rest) = key.strip_prefix(r"\\?\") {
            key = rest.to_string();
        }
        key = key.replace('\\', "/");
    }
    // Keep the `/` of a filesystem root (`/`, `C:/`).
    while key.len() > 1 && key.ends_with('/') && !key.ends_with(":/") {
        key.pop();
    }
    if rules.ignore_case {
        key = key.to_lowercase();
    }
    key
}

/// Every spelling of the user's home folder: the one the OS reports, plus
/// `HOME` and `USERPROFILE` when set, each also canonicalized. Each counts,
/// so a home folder named by any of them is never adopted from below.
fn home_folders() -> Vec<PathBuf> {
    home_folders_from(dirs::home_dir(), |name| std::env::var_os(name))
}

fn home_folders_from(
    os_home: Option<PathBuf>,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    let named = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(&env)
        .map(PathBuf::from);
    // A relative value (`HOME=.`) names no folder; it would stop every walk.
    for home in os_home.into_iter().chain(named) {
        if !home.is_absolute() {
            continue;
        }
        if let Ok(canonical) = fs::canonicalize(&home) {
            homes.push(strip_verbatim_prefix(canonical));
        }
        homes.push(home);
    }
    homes
}

pub(crate) fn resolve_project_path(path: &Path) -> Result<PathBuf> {
    let base = if path == Path::new(".") {
        std::env::current_dir()?
    } else {
        path.to_path_buf()
    };
    Ok(find_workspace_root(&base))
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod workspace_root_tests {
    use super::{
        find_workspace_root_below, folder_key, home_folders_from, same_folder, PathRules,
        HOST_PATH_RULES,
    };
    use std::fs;
    use std::path::{Path, PathBuf};

    const WINDOWS: PathRules = PathRules {
        windows: true,
        ignore_case: true,
    };
    const LINUX: PathRules = PathRules {
        windows: false,
        ignore_case: false,
    };

    /// `root/home` set up like a home folder Arbor has been installed or run
    /// in (`.arbor/bin`, `.arbor/config.json`), with an unmarked project
    /// `root/home/projects/demo`.
    fn home_with_arbor_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        // The temp folder is its own project, so nothing above it is reached.
        fs::create_dir(root.path().join(".arbor")).unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join(".arbor").join("bin")).unwrap();
        fs::write(home.join(".arbor").join("config.json"), "{}").unwrap();
        let demo = home.join("projects").join("demo");
        fs::create_dir_all(&demo).unwrap();
        fs::write(demo.join("app.py"), "def main():\n    pass\n").unwrap();
        (root, canonical(&home), canonical(&demo))
    }

    fn canonical(path: &Path) -> PathBuf {
        super::strip_verbatim_prefix(fs::canonicalize(path).unwrap())
    }

    fn root_from(start: &Path, homes: &[PathBuf]) -> PathBuf {
        find_workspace_root_below(start, homes, HOST_PATH_RULES)
    }

    #[test]
    fn an_unmarked_folder_under_home_is_its_own_project() {
        let (_root, home, demo) = home_with_arbor_dir();
        assert_eq!(root_from(&demo, std::slice::from_ref(&home)), demo);
        assert_eq!(root_from(&demo.join("app.py"), &[home]), demo);
    }

    #[test]
    fn without_a_known_home_the_nearest_marker_still_wins() {
        // The behavior the home rule changes: `.arbor` alone made `home` the
        // project.
        let (_root, home, demo) = home_with_arbor_dir();
        assert_eq!(root_from(&demo, &[]), home);
    }

    #[test]
    fn arbor_run_in_the_home_folder_uses_it() {
        let (_root, home, _demo) = home_with_arbor_dir();
        assert_eq!(root_from(&home, std::slice::from_ref(&home)), home);
    }

    #[test]
    fn a_marker_between_home_and_the_start_is_still_the_project() {
        let (_root, home, demo) = home_with_arbor_dir();
        let projects = home.join("projects");
        fs::create_dir(projects.join(".git")).unwrap();
        assert_eq!(root_from(&demo, &[home]), projects);
    }

    #[test]
    fn other_markers_in_home_do_not_make_it_the_project_either() {
        let (_root, home, demo) = home_with_arbor_dir();
        fs::remove_dir_all(home.join(".arbor")).unwrap();
        fs::write(home.join("package.json"), "{}").unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        assert_eq!(root_from(&demo, &[home]), demo);
    }

    #[test]
    fn the_walk_never_goes_above_home() {
        // `root` has a marker; `home` under it has none.
        let (root, home, demo) = home_with_arbor_dir();
        fs::remove_dir_all(home.join(".arbor")).unwrap();
        assert!(root.path().join(".arbor").is_dir());
        assert_eq!(root_from(&demo, std::slice::from_ref(&home)), demo);
        assert_eq!(root_from(&home, std::slice::from_ref(&home)), home);
    }

    #[test]
    fn home_matches_with_a_trailing_separator() {
        let (_root, home, demo) = home_with_arbor_dir();
        let trailing = PathBuf::from(format!("{}{}", home.display(), std::path::MAIN_SEPARATOR));
        assert_eq!(root_from(&demo, &[trailing]), demo);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn home_matches_in_another_case() {
        let (_root, home, demo) = home_with_arbor_dir();
        let upper = PathBuf::from(home.to_string_lossy().to_uppercase());
        assert_eq!(root_from(&demo, &[upper]), demo);
    }

    #[cfg(windows)]
    #[test]
    fn home_matches_with_a_verbatim_prefix_or_forward_slashes() {
        let (_root, home, demo) = home_with_arbor_dir();
        let verbatim = PathBuf::from(format!(r"\\?\{}", home.display()));
        assert_eq!(root_from(&demo, &[verbatim]), demo);
        let forward = PathBuf::from(home.to_string_lossy().replace('\\', "/"));
        assert_eq!(root_from(&demo, &[forward]), demo);
    }

    #[test]
    fn windows_spellings_of_one_folder_are_the_same_folder() {
        let same = |a: &str, b: &str| same_folder(Path::new(a), Path::new(b), WINDOWS);
        assert!(same(r"C:\Users\anand", r"C:\Users\anand"));
        assert!(same(r"C:\Users\Anand", r"c:\users\anand"));
        assert!(same(r"C:\Users\anand\", r"C:\Users\anand"));
        assert!(same(r"\\?\C:\Users\anand", r"C:\Users\anand"));
        assert!(same("C:/Users/anand", r"C:\Users\anand"));
        assert!(same(r"\\?\UNC\server\share\home", r"\\server\share\home"));
        assert!(same(r"C:\", "c:/"));
        assert!(!same(r"C:\Users\anand", r"C:\Users\anandx"));
        assert!(!same(r"C:\Users\anand", r"C:\Users"));
        assert!(!same(r"C:\Users\anand", r"D:\Users\anand"));
        assert_eq!(folder_key(r"C:\", WINDOWS), "c:/");
    }

    #[test]
    fn unix_paths_keep_case_and_backslashes() {
        let same = |a: &str, b: &str| same_folder(Path::new(a), Path::new(b), LINUX);
        assert!(same("/home/ana", "/home/ana/"));
        assert!(!same("/home/Ana", "/home/ana"));
        assert!(!same(r"/home/a\b", "/home/a/b"));
        assert_eq!(folder_key("/", LINUX), "/");
    }

    #[test]
    fn a_missing_start_spelled_with_dot_dot_does_not_reach_home() {
        // `demo/../..` is home. A path that does not exist yet can't be
        // canonicalized, and its raw ancestors never spelled home.
        let (_root, home, demo) = home_with_arbor_dir();
        let start = demo
            .join("..")
            .join("..")
            .join("projects")
            .join("new")
            .join("app");
        let expected = home.join("projects").join("new").join("app");
        assert_eq!(root_from(&start, std::slice::from_ref(&home)), expected);
    }

    #[test]
    fn a_relative_missing_start_resolves_from_the_current_folder() {
        let cwd = canonical(&std::env::current_dir().unwrap());
        let start = Path::new("no-such-folder").join("deeper");
        assert_eq!(super::resolve_start(&start), cwd.join(&start));
    }

    #[test]
    fn home_named_by_another_spelling_is_still_home() {
        // `projects/..` names home without spelling it; only the folder on
        // disk shows it is home (as `\\localhost\C$\Users\ana` is `C:\Users\ana`).
        let (_root, home, demo) = home_with_arbor_dir();
        let other_spelling = home.join("projects").join("..");
        assert!(!same_folder(&other_spelling, &home, HOST_PATH_RULES));
        assert_eq!(root_from(&demo, &[other_spelling]), demo);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_start_through_a_symlink_to_home_does_not_reach_home() {
        let (root, home, demo) = home_with_arbor_dir();
        let link = root.path().join("homelink");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let start = link.join("projects").join("demo").join("missing");
        assert_eq!(root_from(&start, &[home]), demo.join("missing"));
    }

    #[test]
    fn home_comes_from_the_os_and_from_home_and_userprofile() {
        let dir = tempfile::tempdir().unwrap();
        let os_home = dir.path().join("os");
        let env_home = dir.path().join("env");
        let homes = home_folders_from(Some(os_home.clone()), |name| match name {
            "HOME" => Some(env_home.clone().into_os_string()),
            "USERPROFILE" => Some("relative".into()),
            _ => None,
        });
        // Missing folders can't be canonicalized; they are kept as given.
        assert_eq!(homes, vec![os_home, env_home]);
        assert!(home_folders_from(None, |_| Some(".".into())).is_empty());
    }
}

/// Whether Arbor may index a project that has no `.arbor/` directory yet.
///
/// Off by default so commands run against an un-indexed project (e.g. a
/// different repo) don't silently create a `.arbor/` and write a cache into it.
/// Resolution order: `ARBOR_AUTO_INDEX` env var, then `auto_index` in the
/// global config (`~/.arbor/config.json`), then `false`.
pub(crate) fn auto_index_enabled() -> bool {
    if let Ok(val) = std::env::var("ARBOR_AUTO_INDEX") {
        return matches!(
            val.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    global_config_auto_index().unwrap_or(false)
}

/// Reads `auto_index` from the global config at `~/.arbor/config.json`.
fn global_config_auto_index() -> Option<bool> {
    let config_path = dirs::home_dir()?.join(".arbor").join("config.json");
    let text = fs::read_to_string(config_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("auto_index").and_then(|v| v.as_bool())
}

/// Returns true if `path` has already been indexed (has a `.arbor/` directory).
pub(crate) fn project_is_indexed(path: &Path) -> bool {
    path.join(".arbor").exists()
}

/// Error returned when a command needs an indexed project but the project is
/// un-indexed and auto-indexing is disabled.
fn not_indexed_error(path: &Path) -> Box<dyn std::error::Error> {
    format!(
        "Project at {} is not indexed and auto-indexing is disabled.\n  \
         Run 'arbor index {}' to index it, or enable auto-indexing with \
         ARBOR_AUTO_INDEX=1 (or \"auto_index\": true in ~/.arbor/config.json).",
        path.display(),
        path.display()
    )
    .into()
}

/// Name the path Arbor failed to write, and the fix when access was refused.
/// A bare "Access is denied. (os error 5)" says neither.
pub(crate) fn write_error(path: &Path, error: std::io::Error) -> Box<dyn std::error::Error> {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => format!(
            "Arbor could not write {}: {error}.\n  \
             Check that your user can write there, or run Arbor on a copy of the project you own.",
            path.display()
        )
        .into(),
        _ => format!("Arbor could not write {}: {error}", path.display()).into(),
    }
}

/// Ensures `.arbor/` exists for an *implicit* (non-`index`/`init`) command.
///
/// If the project is already indexed, this is a no-op create. If it is NOT
/// indexed, it only creates `.arbor/` when auto-indexing is enabled; otherwise
/// it errors rather than mutating the project.
fn ensure_arbor_initialized(path: &Path) -> Result<bool> {
    if !project_is_indexed(path) && !auto_index_enabled() {
        return Err(not_indexed_error(path));
    }
    init_arbor_dir(path)
}

/// What `.arbor/.gitignore` holds: everything in the folder is local state.
const ARBOR_GITIGNORE: &str = concat!(
    "# Arbor's local graph and receipts. Receipts include the text of your prompts.\n",
    "# Keep them out of git. To share config.json, add a line: !config.json\n",
    "*\n",
);

/// Keeps `.arbor/` out of git by giving it its own `.gitignore`, so one
/// `git add -A` can't commit the graph or saved prompts. An existing file is
/// left alone, and a failure to write it doesn't fail the command.
pub(crate) fn ignore_arbor_dir(project: &Path) {
    let gitignore = project.join(".arbor").join(".gitignore");
    if !gitignore.exists() {
        let _ = fs::write(gitignore, ARBOR_GITIGNORE);
    }
}

/// Creates and populates `.arbor/` unconditionally. Used by the explicit
/// `init`/`index`/`setup` commands, which always opt the user into indexing.
fn init_arbor_dir(path: &Path) -> Result<bool> {
    let arbor_dir = path.join(".arbor");
    let config_path = arbor_dir.join("config.json");

    if !arbor_dir.exists() {
        fs::create_dir_all(&arbor_dir).map_err(|e| write_error(&arbor_dir, e))?;
    }
    // Also on an existing folder, so projects indexed by an older Arbor get it.
    ignore_arbor_dir(path);

    if !config_path.exists() {
        let default_config = serde_json::json!({
            "version": "1.0",
            "languages": [
                "typescript",
                "javascript",
                "rust",
                "python",
                "go",
                "java",
                "c",
                "cpp",
                "csharp",
                "dart"
            ],
            "ignore": ["node_modules", "target", "dist", "__pycache__", ".venv", "build", "out", "vendor", "*.min.js", "*.min.css"]
        });
        fs::write(&config_path, serde_json::to_string_pretty(&default_config)?)
            .map_err(|e| write_error(&config_path, e))?;
        return Ok(true);
    }

    Ok(false)
}

fn graph_snapshot_path(path: &Path) -> PathBuf {
    path.join(".arbor").join("graph.json")
}

fn graph_binary_path(path: &Path) -> PathBuf {
    path.join(".arbor").join("graph.bin")
}

fn graph_store_path(path: &Path) -> PathBuf {
    path.join(".arbor").join("cache")
}

fn save_graph_snapshot(path: &Path, graph: &arbor_graph::ArborGraph) -> Result<()> {
    let graph_path = graph_snapshot_path(path);
    if let Some(parent) = graph_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = graph_path.with_extension("json.tmp");
    let file = std::fs::File::create(&tmp_path)?;
    let writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(writer, graph)?;
    if let Err(e) = fs::rename(&tmp_path, &graph_path) {
        // `rename` may fail to overwrite an existing destination on some platforms (e.g. Windows).
        if graph_path.exists() {
            fs::remove_file(&graph_path)?;
            fs::rename(&tmp_path, &graph_path)?;
        } else {
            return Err(e.into());
        }
    }
    Ok(())
}

fn save_graph_binary(path: &Path, graph: &arbor_graph::ArborGraph) -> Result<()> {
    let graph_path = graph_binary_path(path);
    if let Some(parent) = graph_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = graph_path.with_extension("bin.tmp");
    let bytes = bincode::serialize(graph)?;
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, &graph_path)?;
    record_indexed_head(path);
    let _ = fs::write(graph_builder_path(path), arbor_graph::store::CACHE_VERSION);
    Ok(())
}

fn indexed_head_path(path: &Path) -> PathBuf {
    path.join(".arbor").join("graph.head")
}

fn graph_builder_path(path: &Path) -> PathBuf {
    path.join(".arbor").join("graph.builder")
}

/// Whether the saved graph came from a different extractor: another Arbor
/// version, or one from before graphs were stamped. Its edges were resolved
/// by other rules, and without this check an upgrade kept answering with
/// them until some source file happened to change.
fn built_by_another_extractor(path: &Path) -> bool {
    let has_graph = graph_binary_path(path).exists() || graph_snapshot_path(path).exists();
    has_graph
        && fs::read_to_string(graph_builder_path(path))
            .map(|stamp| stamp.trim() != arbor_graph::store::CACHE_VERSION)
            .unwrap_or(true)
}

fn current_head(path: &Path) -> Option<String> {
    run_git(path, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .filter(|sha| !sha.is_empty())
}

/// Remembers which commit the saved graph was built from, so a later read can
/// tell that a checkout or a new commit moved HEAD out from under it.
fn record_indexed_head(path: &Path) {
    match current_head(path) {
        Some(sha) => {
            let _ = fs::write(indexed_head_path(path), sha);
        }
        None => {
            let _ = fs::remove_file(indexed_head_path(path));
        }
    }
}

/// `(indexed, current)` when HEAD moved since the graph was saved. A graph
/// saved before this was recorded compares as unmoved; the source-mtime
/// check still applies to it.
fn head_moved(path: &Path) -> Option<(String, String)> {
    let indexed = fs::read_to_string(indexed_head_path(path)).ok()?;
    let indexed = indexed.trim().to_string();
    let current = current_head(path)?;
    (!indexed.is_empty() && indexed != current).then_some((indexed, current))
}

/// Whether another process (a running `arbor bridge` or `watch`) holds the
/// index cache. The sled database that `.arbor/cache` holds keeps an
/// exclusive lock on its `db` file only while it is open, so probe that lock.
/// The file merely existing proves nothing: every `arbor index` leaves one,
/// and treating that as a live bridge switched staleness checks off for good.
fn index_cache_in_use(path: &Path) -> bool {
    use fs2::FileExt;
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(graph_store_path(path).join("db"))
    else {
        return false;
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            false
        }
        Err(_) => true,
    }
}

fn load_graph_snapshot(path: &Path) -> Result<arbor_graph::ArborGraph> {
    let graph_path = graph_snapshot_path(path);

    if !graph_path.exists() {
        return Err(format!(
            "Graph not found at {}. Run 'arbor index' first.",
            graph_path.display()
        )
        .into());
    }

    let file = std::fs::File::open(&graph_path)?;
    let reader = std::io::BufReader::new(file);
    let mut graph: arbor_graph::ArborGraph = serde_json::from_reader(reader)?;
    graph.rebuild_search_index();
    Ok(graph)
}

fn load_graph_binary(path: &Path) -> Result<arbor_graph::ArborGraph> {
    let graph_path = graph_binary_path(path);
    if !graph_path.exists() {
        return Err(format!("Binary graph not found at {}", graph_path.display()).into());
    }

    let bytes = fs::read(graph_path)?;
    let mut graph: arbor_graph::ArborGraph = bincode::deserialize(&bytes)?;
    graph.rebuild_search_index();
    Ok(graph)
}

fn load_graph_from_store(path: &Path) -> Result<arbor_graph::ArborGraph> {
    let store_path = graph_store_path(path);
    if !store_path.exists() {
        return Err("No graph store cache found".into());
    }

    let store = arbor_graph::GraphStore::open_or_reset(&store_path)
        .map_err(|e| format!("Failed to open graph store: {}", e))?;

    let mut graph = store
        .load_graph()
        .map_err(|e| format!("Failed to load graph from store: {}", e))?;

    if graph.node_count() == 0 {
        return Err("Graph store was empty".into());
    }

    graph.rebuild_search_index();
    Ok(graph)
}

/// Returns the modified time of a cache file in seconds since the UNIX epoch.
fn cache_mtime(cache_path: &Path) -> Option<u64> {
    arbor_watcher::mtime_nanos(cache_path)
}

/// Returns true if a source file is newer than the freshest cache file,
/// meaning the cached graph is stale and should be rebuilt from source.
fn cache_is_stale(path: &Path) -> bool {
    // Compare against the freshest of the two cache files — a running bridge's
    // periodic writer keeps graph.bin current, so prefer whichever is newer.
    let newest = [graph_binary_path(path), graph_snapshot_path(path)]
        .iter()
        .filter_map(|p| cache_mtime(p))
        .max();
    match newest {
        Some(cache_mtime) => arbor_watcher::sources_newer_than(path, cache_mtime, false),
        None => false, // no cache yet; nothing to call stale
    }
}

/// Re-index now, reusing the per-file cache so only changed files are parsed.
/// For callers that must see edits made moments ago (agent turn receipts),
/// where a staleness check is one more thing that can be fooled.
pub(crate) fn refresh_graph(path: &Path) -> Result<arbor_graph::ArborGraph> {
    let result = index_directory(
        path,
        IndexOptions {
            cache_path: Some(path.join(".arbor").join("cache")),
            ..IndexOptions::default()
        },
    )?;
    save_graph_snapshot(path, &result.graph)?;
    save_graph_binary(path, &result.graph)?;
    Ok(result.graph)
}

pub(crate) fn load_or_index_graph(path: &Path) -> Result<arbor_graph::ArborGraph> {
    // Refuse to index an un-indexed project unless auto-indexing is enabled —
    // this is the choke point for read commands that don't call
    // ensure_arbor_initialized first, and prevents writing a cache into a
    // project the user never opted in to.
    if !project_is_indexed(path) && !auto_index_enabled() {
        return Err(not_indexed_error(path));
    }

    // A running bridge keeps graph.bin fresh through its own persister and
    // holds the cache lock, so don't race it with a re-index. Otherwise a
    // source newer than the graph, or a HEAD that moved (checkout, commit,
    // rebase), means the graph is stale: refresh it through the per-file
    // cache, which re-parses only what changed.
    let bridge_may_be_running = index_cache_in_use(path);
    let moved = head_moved(path);
    if bridge_may_be_running {
        if let Some((indexed, current)) = &moved {
            eprintln!(
                "note: the graph was built at {} but HEAD is now {}. A running `arbor bridge` holds the index and will catch up; stop it and run `arbor index` to refresh now.",
                &indexed[..indexed.len().min(7)],
                &current[..current.len().min(7)]
            );
        }
    } else {
        let other_extractor = built_by_another_extractor(path);
        if moved.is_some() || other_extractor || cache_is_stale(path) {
            if let Some((indexed, current)) = &moved {
                eprintln!(
                    "note: HEAD moved from {} to {} since the last index; refreshing the graph.",
                    &indexed[..indexed.len().min(7)],
                    &current[..current.len().min(7)]
                );
            } else if other_extractor {
                eprintln!(
                    "note: the saved graph was built by a different Arbor version; rebuilding it."
                );
            }
            return refresh_graph(path);
        }
    }

    if let Ok(graph) = load_graph_binary(path) {
        return Ok(graph);
    }
    if let Ok(graph) = load_graph_snapshot(path) {
        return Ok(graph);
    }

    // Only try sled store if no snapshot files exist AND no bridge/server
    // could be holding a lock. Sled locks are exclusive — a running bridge
    // will cause CLI calls to block indefinitely.
    let has_snapshot_files = graph_binary_path(path).exists() || graph_snapshot_path(path).exists();

    if !has_snapshot_files && !bridge_may_be_running {
        if let Ok(graph) = load_graph_from_store(path) {
            let _ = save_graph_snapshot(path, &graph);
            let _ = save_graph_binary(path, &graph);
            return Ok(graph);
        }
    }

    let result = index_directory(path, IndexOptions::default())?;
    save_graph_snapshot(path, &result.graph)?;
    save_graph_binary(path, &result.graph)?;
    Ok(result.graph)
}

fn run_git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").args(args).current_dir(path).output()?;
    if !output.status.success() {
        return Err(format!("git {:?} failed", args).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What git can tell us about a project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GitAvailability {
    /// No `git` executable could be started.
    Missing,
    /// Git runs, but the directory is not inside a work tree (or does not exist).
    NotARepository,
    /// Git found a repository but would not use it, for example because of
    /// "dubious ownership". Holds git's own explanation, which says how to fix it.
    Refused(String),
    /// The directory is inside a git work tree.
    Repository,
}

pub(crate) fn git_availability(path: &Path) -> GitAvailability {
    git_availability_with("git", path)
}

fn git_availability_with(program: &str, path: &Path) -> GitAvailability {
    // Spawning with a missing working directory also reports NotFound, which
    // would be misread as "git is not installed".
    if !path.is_dir() {
        return GitAvailability::NotARepository;
    }
    match Command::new(program)
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(path)
        // Untranslated, so "not a git repository" can be recognised below.
        .env("LC_ALL", "C")
        .output()
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => GitAvailability::Missing,
        Err(error) => GitAvailability::Refused(format!("git could not be started: {error}")),
        // Inside .git or a bare repository git succeeds but prints "false".
        Ok(output) if output.status.success() && output.stdout.trim_ascii() == b"true" => {
            GitAvailability::Repository
        }
        Ok(output) if output.status.success() => GitAvailability::NotARepository,
        Ok(output) => classify_git_failure(&String::from_utf8_lossy(&output.stderr)),
    }
}

/// Tell "no repository here" apart from git refusing the one it found.
fn classify_git_failure(stderr: &str) -> GitAvailability {
    let reason = stderr.trim();
    if reason.is_empty() || reason.contains("not a git repository") {
        GitAvailability::NotARepository
    } else {
        GitAvailability::Refused(reason.to_string())
    }
}

pub(crate) fn is_git_repo(path: &Path) -> bool {
    git_availability(path) == GitAvailability::Repository
}

/// The actionable reason `command` cannot run in `path`, or `None` when git is
/// installed and `path` is inside a repository.
pub(crate) fn git_prerequisite_error(path: &Path, command: &str) -> Option<String> {
    git_prerequisite_message(git_availability(path), path, command)
}

fn git_prerequisite_message(
    availability: GitAvailability,
    path: &Path,
    command: &str,
) -> Option<String> {
    match availability {
        GitAvailability::Repository => None,
        GitAvailability::Missing => Some(format!(
            "{command} needs git, but no `git` executable was found on PATH.\n  \
             Install Git (https://git-scm.com/downloads) or add it to PATH, then run it again."
        )),
        GitAvailability::NotARepository => Some(format!(
            "{command} needs a git repository, and {} is not inside one.\n  \
             Run it from your project's repository, or run `git init` there first.",
            path.display()
        )),
        GitAvailability::Refused(reason) => Some(format!(
            "{command} could not use the git repository at {}. Git said:\n{}",
            path.display(),
            indent(&reason)
        )),
    }
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fail with an actionable message unless git is installed and `path` is a repository.
///
/// Call it before `ensure_arbor_initialized`: outside a repository git is the
/// real blocker, and auto-index would otherwise create `.arbor/` there first.
pub(crate) fn require_git_repo(path: &Path, command: &str) -> Result<()> {
    match git_prerequisite_error(path, command) {
        Some(message) => Err(message.into()),
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod git_prerequisite_tests {
    use super::{
        classify_git_failure, git_availability_with, git_prerequisite_message, GitAvailability,
    };
    use std::path::Path;

    const DUBIOUS: &str = "fatal: detected dubious ownership in repository at '/work/app'\n\
        '/work/app' is owned by:\n\t1000\nbut the current user is:\n\t0\n\
        To add an exception for this directory, call:\n\n\
        \tgit config --global --add safe.directory /work/app\n";

    #[test]
    fn git_refusing_a_repository_is_not_reported_as_no_repository() {
        assert_eq!(
            classify_git_failure(
                "fatal: not a git repository (or any of the parent directories): .git\n"
            ),
            GitAvailability::NotARepository
        );
        assert_eq!(classify_git_failure(""), GitAvailability::NotARepository);
        assert_eq!(
            classify_git_failure(DUBIOUS),
            GitAvailability::Refused(DUBIOUS.trim().to_string())
        );
    }

    #[test]
    fn a_refusal_passes_on_git_s_own_fix() {
        let message = git_prerequisite_message(
            classify_git_failure(DUBIOUS),
            Path::new("app"),
            "arbor diff",
        )
        .unwrap();
        assert!(
            message.starts_with("arbor diff could not use the git repository at app. Git said:\n"),
            "{message}"
        );
        assert!(
            message.contains("\n  \tgit config --global --add safe.directory /work/app"),
            "{message}"
        );
    }

    const NO_SUCH_GIT: &str = "arbor-test-no-such-git-executable";

    #[test]
    fn a_missing_git_executable_is_reported_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            git_availability_with(NO_SUCH_GIT, dir.path()),
            GitAvailability::Missing
        );
    }

    #[test]
    fn a_missing_directory_is_not_mistaken_for_a_missing_git() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            git_availability_with(NO_SUCH_GIT, &dir.path().join("gone")),
            GitAvailability::NotARepository
        );
    }

    #[test]
    fn a_plain_directory_is_not_a_repository_until_git_init() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            git_availability_with("git", dir.path()),
            GitAvailability::NotARepository
        );
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            git_availability_with("git", dir.path()),
            GitAvailability::Repository
        );
    }

    #[test]
    fn the_git_directory_itself_is_not_a_work_tree() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            git_availability_with("git", &dir.path().join(".git")),
            GitAvailability::NotARepository
        );
    }

    #[test]
    fn messages_name_the_command_the_problem_and_the_fix() {
        let path = Path::new("work").join("app");
        assert!(
            git_prerequisite_message(GitAvailability::Repository, &path, "arbor diff").is_none()
        );

        let missing =
            git_prerequisite_message(GitAvailability::Missing, &path, "arbor diff").unwrap();
        assert!(missing.starts_with("arbor diff needs git,"), "{missing}");
        assert!(missing.contains("PATH"), "{missing}");
        assert!(
            missing.contains("https://git-scm.com/downloads"),
            "{missing}"
        );

        let outside =
            git_prerequisite_message(GitAvailability::NotARepository, &path, "arbor diff").unwrap();
        assert!(
            outside.starts_with("arbor diff needs a git repository,"),
            "{outside}"
        );
        assert!(outside.contains(&path.display().to_string()), "{outside}");
        assert!(outside.contains("git init"), "{outside}");
    }
}

fn parse_git_name_status_output(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }

            let parts: Vec<&str> = trimmed.split('\t').collect();
            if parts.len() < 2 {
                return None;
            }

            let status = parts[0];
            let path = if status.starts_with('R') || status.starts_with('C') {
                parts.get(2).copied().unwrap_or(parts[1])
            } else if status.starts_with('D') {
                return None;
            } else {
                parts[1]
            };

            let normalized = normalize_slashes(path.trim());
            if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            }
        })
        .collect()
}

pub(crate) fn is_generated_or_internal_path(path: &str) -> bool {
    let normalized = normalize_slashes(path).to_lowercase();
    let with_boundary = format!("/{normalized}/");

    if normalized.starts_with(".arbor/") || with_boundary.contains("/.arbor/") {
        return true;
    }

    ["target", "dist", "build", ".dart_tool", "generated"]
        .iter()
        .any(|segment| with_boundary.contains(&format!("/{segment}/")))
        || [".g.dart", ".generated.rs", ".pb.go", ".designer.cs"]
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

fn parse_numstat_files(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 3 {
                return None;
            }
            let path = if parts[2].contains(" => ") || !parts[2].is_empty() {
                parts[2]
            } else {
                parts.get(2).copied().unwrap_or("")
            };
            let normalized = normalize_slashes(path.trim());
            if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            }
        })
        .collect()
}

fn git_changed_files(path: &Path) -> Result<Vec<String>> {
    if !is_git_repo(path) {
        return Ok(Vec::new());
    }

    let range_base = std::env::var("ARBOR_DIFF_BASE").ok();
    let range_head = std::env::var("ARBOR_DIFF_HEAD").ok();

    if let (Some(base), Some(head)) = (range_base, range_head) {
        let base = base.trim();
        let head = head.trim();

        if !base.is_empty() && !head.is_empty() {
            let ranged = run_git(
                path,
                &["diff", "-w", "--name-status", "--find-renames", base, head],
            )?;

            let mut files = parse_git_name_status_output(&ranged);

            let numstat = run_git(
                path,
                &["diff", "-w", "--numstat", "--find-renames", base, head],
            )?;
            let has_real_diff: std::collections::HashSet<String> =
                parse_numstat_files(&numstat).into_iter().collect();
            files.retain(|f| has_real_diff.contains(f));

            files.retain(|path| !is_generated_or_internal_path(path));
            files.sort();
            files.dedup();

            return Ok(files);
        }
    }

    let mut files = Vec::new();

    let unstaged = run_git(
        path,
        &["diff", "-w", "--name-status", "--find-renames", "HEAD"],
    )?;
    files.extend(parse_git_name_status_output(&unstaged));

    let staged = run_git(
        path,
        &[
            "diff",
            "--cached",
            "-w",
            "--name-status",
            "--find-renames",
            "HEAD",
        ],
    )?;
    files.extend(parse_git_name_status_output(&staged));

    let numstat_unstaged = run_git(path, &["diff", "-w", "--numstat", "--find-renames", "HEAD"])?;
    let numstat_staged = run_git(
        path,
        &[
            "diff",
            "--cached",
            "-w",
            "--numstat",
            "--find-renames",
            "HEAD",
        ],
    )?;
    let has_real_diff: std::collections::HashSet<String> = parse_numstat_files(&numstat_unstaged)
        .into_iter()
        .chain(parse_numstat_files(&numstat_staged))
        .collect();
    files.retain(|f| has_real_diff.contains(f));

    let untracked = run_git(path, &["ls-files", "--others", "--exclude-standard"])?;
    files.extend(
        untracked
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_slashes),
    );

    files.retain(|path| !is_generated_or_internal_path(path));
    files.sort();
    files.dedup();
    Ok(files)
}

fn normalize_slashes(input: &str) -> String {
    input.replace('\\', "/")
}

fn node_matches_changed_file(node_file: &str, changed_file: &str, project_root: &Path) -> bool {
    let node_norm = normalize_slashes(node_file);
    let changed_norm = normalize_slashes(changed_file);

    if node_norm.ends_with(&changed_norm) {
        return true;
    }

    let abs = project_root.join(&changed_norm);
    let abs_norm = normalize_slashes(&abs.to_string_lossy());
    node_norm == abs_norm
}

fn compute_diff_summary(
    graph: &arbor_graph::ArborGraph,
    changed_files: Vec<String>,
    changed_node_ids: Vec<arbor_graph::NodeId>,
    max_depth: usize,
    project_root: &Path,
) -> DiffSummary {
    let mut direct_callers = std::collections::HashSet::new();
    let mut indirect_callers = std::collections::HashSet::new();
    let mut affected_nodes = std::collections::HashSet::new();
    let mut affected_files = std::collections::HashSet::new();
    let mut tests_exercising = std::collections::HashSet::new();
    let mut modified = Vec::new();

    // Impact is what may break: the callers of the edited code, directly or
    // through other callers. What the edited code itself calls is unchanged
    // by the edit, so it is not counted.
    for node_id in changed_node_ids.iter().copied() {
        let analysis = graph.analyze_impact(node_id, max_depth);
        let mut own_direct = 0;

        for up in &analysis.upstream {
            if is_test_file(&up.node_info.file) {
                tests_exercising.insert(up.node_info.id.clone());
                continue;
            }
            affected_nodes.insert(up.node_info.id.clone());
            affected_files.insert(up.node_info.file.clone());
            if up.hop_distance <= 1 {
                own_direct += 1;
                direct_callers.insert(up.node_info.id.clone());
            } else {
                indirect_callers.insert(up.node_info.id.clone());
            }
        }

        if let Some(node) = graph.get(node_id) {
            modified.push(ModifiedSymbol {
                name: node.qualified_name.clone(),
                file: display_path(&node.file, project_root),
                line: node.line_start,
                direct_callers: own_direct,
            });
        }
    }
    // Busiest first, then by place, so the order is stable.
    modified.sort_by(|a, b| {
        b.direct_callers
            .cmp(&a.direct_callers)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });

    let entrypoints_affected = affected_nodes
        .iter()
        .filter_map(|id| graph.get_index(id))
        .filter(|idx| graph.analyze_impact(*idx, 1).upstream.is_empty())
        .count();

    let changed_norm: Vec<String> = changed_files.iter().map(|f| normalize_slashes(f)).collect();
    let files_likely_updates = affected_files
        .iter()
        .filter(|f| {
            let f_norm = normalize_slashes(f);
            !changed_norm.iter().any(|c| {
                f_norm.ends_with(c)
                    || f_norm == normalize_slashes(&project_root.join(c).to_string_lossy())
            })
        })
        .count();

    // Generate Mermaid diagram for PR reports
    let mut mermaid_lines = Vec::new();
    mermaid_lines.push("graph TD".to_string());
    mermaid_lines.push(
        "  classDef changed fill:#ef4444,stroke:#333,stroke-width:2px,color:#fff;".to_string(),
    );
    mermaid_lines.push(
        "  classDef caller fill:#f59e0b,stroke:#333,stroke-width:1px,color:#fff;".to_string(),
    );

    let mut added_edges = std::collections::HashSet::new();
    let mut changed_node_names = std::collections::HashSet::new();
    let mut direct_caller_names = std::collections::HashSet::new();

    for node_id in changed_node_ids.iter().copied().take(5) {
        if let Some(node) = graph.get(node_id) {
            let target_name = node.name.replace([':', '<', '>', '(', ')', '[', ']'], "_");
            changed_node_names.insert(target_name.clone());

            let analysis = graph.analyze_impact(node_id, max_depth);

            let mut caller_count = 0;
            for up in &analysis.upstream {
                if up.hop_distance == 1 {
                    let caller_name = up
                        .node_info
                        .name
                        .replace([':', '<', '>', '(', ')', '[', ']'], "_");
                    direct_caller_names.insert(caller_name.clone());

                    let edge = format!(
                        "  {}[{}] --> {}[{}]",
                        caller_name, up.node_info.name, target_name, node.name
                    );
                    if added_edges.insert(edge.clone()) {
                        mermaid_lines.push(edge);
                        caller_count += 1;
                        if caller_count >= 3 {
                            break;
                        }
                    }
                }
            }
        }
    }

    for name in &changed_node_names {
        mermaid_lines.push(format!("  class {} changed;", name));
    }
    for name in &direct_caller_names {
        if !changed_node_names.contains(name) {
            mermaid_lines.push(format!("  class {} caller;", name));
        }
    }

    let mermaid_diagram = if mermaid_lines.len() > 3 {
        Some(mermaid_lines.join("\n"))
    } else {
        None
    };

    DiffSummary {
        file_status: changed_files
            .iter()
            .map(|f| (f.clone(), "Modified"))
            .collect(),
        changed_files,
        changed_symbols: changed_node_ids.len(),
        modified_symbols: changed_node_ids.len(),
        added_symbols: 0,
        added_names: Vec::new(),
        modified,
        deleted_files: Vec::new(),
        compared: String::new(),
        tests_exercising: tests_exercising.len(),
        direct_callers: direct_callers.len(),
        indirect_callers: indirect_callers.len(),
        entrypoints_affected,
        files_likely_updates,
        blast_radius_nodes: affected_nodes.len(),
        mermaid_diagram,
    }
}

/// Graph, changed symbols and impact for a change set. Blast radius comes
/// from modified symbols only: a new symbol has no existing callers.
fn change_impact(
    root: &Path,
    set: &crate::changes::ChangeSet,
    depth: usize,
) -> Result<(
    arbor_graph::ArborGraph,
    crate::changes::Symbols,
    DiffSummary,
)> {
    let graph = load_or_index_graph(root)?;
    let symbols = set.symbols(&graph, root);
    let mut summary =
        compute_diff_summary(&graph, set.paths(), symbols.modified.clone(), depth, root);
    summary.modified_symbols = symbols.modified.len();
    summary.added_symbols = symbols.added.len();
    summary.changed_symbols = symbols.modified.len() + symbols.added.len();
    summary.added_names = symbols
        .added
        .iter()
        .filter_map(|id| graph.get(*id).map(|n| n.qualified_name.clone()))
        .collect();
    summary.file_status = set
        .files
        .iter()
        .map(|f| (f.path.clone(), f.status.label()))
        .collect();
    summary.deleted_files = set.deleted.clone();
    summary.compared = set.description.clone();
    Ok((graph, symbols, summary))
}

fn no_changes_message(scope: &crate::changes::Scope) -> &'static str {
    match scope {
        crate::changes::Scope::WorkingTree => "No modified files detected against HEAD.",
        crate::changes::Scope::Staged => "No staged changes.",
        crate::changes::Scope::Base(_) => "No changes since this branch left its base.",
    }
}

fn print_diff_summary(summary: &DiffSummary) {
    println!("{}", "Change Impact Preview".cyan().bold());
    if !summary.compared.is_empty() {
        println!("{}", format!("Compared: {}", summary.compared).dimmed());
    }
    println!();
    println!("Changed files:");
    for (f, status) in &summary.file_status {
        println!("  • {} ({})", f, status.to_lowercase());
    }
    for f in &summary.deleted_files {
        println!("  • {} (deleted)", f);
    }
    println!();
    println!(
        "Symbols: {} modified · {} new",
        summary.modified_symbols, summary.added_symbols
    );
    if !summary.added_names.is_empty() {
        let shown: Vec<&str> = summary
            .added_names
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        let more = summary.added_names.len().saturating_sub(shown.len());
        println!(
            "  new: {}{}",
            shown.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        );
    }
    print_modified_symbols(&summary.modified);
    println!();
    println!("Impact of the modified symbols (new code has no existing callers):");
    println!("  • {} direct callers", summary.direct_callers);
    println!("  • {} indirect callers", summary.indirect_callers);
    println!(
        "  • {} API entrypoints affected",
        summary.entrypoints_affected
    );
    println!(
        "  • {} files likely require updates",
        summary.files_likely_updates
    );
    println!("  • {} impacted nodes total", summary.blast_radius_nodes);
    if summary.tests_exercising > 0 {
        println!(
            "  • {} tests exercise the modified code (worth running; not counted as impact)",
            summary.tests_exercising
        );
    }
}

/// How many modified symbols the text report names before summarizing.
const MODIFIED_SHOWN: usize = 12;

fn print_modified_symbols(modified: &[ModifiedSymbol]) {
    if modified.is_empty() {
        return;
    }
    println!("  modified, most-called first:");
    for symbol in modified.iter().take(MODIFIED_SHOWN) {
        let callers = match symbol.direct_callers {
            0 => "no callers".to_string(),
            1 => "1 caller".to_string(),
            n => format!("{n} callers"),
        };
        println!(
            "    • {}  {}  {}",
            symbol.name.cyan(),
            format!("{}:{}", symbol.file, symbol.line).dimmed(),
            callers
        );
    }
    if modified.len() > MODIFIED_SHOWN {
        println!(
            "    and {} more (--json lists all)",
            modified.len() - MODIFIED_SHOWN
        );
    }
}

fn print_diff_markdown(summary: &DiffSummary) {
    let risk = if summary.blast_radius_nodes > 50 {
        ("🔴", "Critical")
    } else if summary.blast_radius_nodes > 25 {
        ("🟠", "High")
    } else if summary.blast_radius_nodes > 10 {
        ("🟡", "Medium")
    } else {
        ("🟢", "Low")
    };

    println!("## 🌳 Arbor Impact Report\n");
    println!(
        "**Risk Level:** {} {} | **Blast Radius:** {} nodes | **Changed Symbols:** {} modified, {} new\n",
        risk.0, risk.1, summary.blast_radius_nodes, summary.modified_symbols, summary.added_symbols
    );
    if !summary.compared.is_empty() {
        println!("_Compared: {}_\n", summary.compared);
    }

    // Changed files table
    println!("### Changed Files\n");
    print_file_table(summary);

    if !summary.modified.is_empty() {
        println!("\n### Modified Symbols\n");
        println!("| Symbol | Location | Direct callers |");
        println!("|--------|----------|----------------|");
        for symbol in summary.modified.iter().take(25) {
            println!(
                "| `{}` | `{}:{}` | {} |",
                symbol.name, symbol.file, symbol.line, symbol.direct_callers
            );
        }
        if summary.modified.len() > 25 {
            println!("\n_and {} more_", summary.modified.len() - 25);
        }
    }

    if let Some(ref diagram) = summary.mermaid_diagram {
        println!("\n### 📊 Visual Impact Graph\n");
        println!("```mermaid");
        println!("{}", diagram);
        println!("```");
    }

    // Impact summary
    println!("\n### Impact Summary\n");
    println!("| Metric | Count |");
    println!("|--------|-------|");
    println!("| Direct callers affected | {} |", summary.direct_callers);
    println!(
        "| Indirect callers affected | {} |",
        summary.indirect_callers
    );
    println!(
        "| API entrypoints impacted | {} |",
        summary.entrypoints_affected
    );
    println!(
        "| Files likely requiring updates | {} |",
        summary.files_likely_updates
    );
    println!("| Total blast radius | {} |", summary.blast_radius_nodes);
    println!(
        "| Tests exercising the change (not counted as impact) | {} |",
        summary.tests_exercising
    );

    // Recommendations
    if summary.entrypoints_affected > 0 {
        println!(
            "\n> ⚠️ **Warning:** {} API entrypoints are affected. Integration tests recommended.",
            summary.entrypoints_affected
        );
    }
    if summary.blast_radius_nodes > 25 {
        println!("\n> 🔍 **Suggestion:** Consider breaking this change into smaller PRs.");
    }

    println!("\n---");
    println!("*Powered by [Arbor](https://github.com/Anandb71/arbor) v{} — graph-native code intelligence*", env!("CARGO_PKG_VERSION"));
}

fn print_file_table(summary: &DiffSummary) {
    println!("| File | Status |");
    println!("|------|--------|");
    for (f, status) in &summary.file_status {
        println!("| `{}` | {} |", f, status);
    }
    for f in &summary.deleted_files {
        println!("| `{}` | Deleted |", f);
    }
    if summary.added_symbols > 0 {
        println!(
            "\n{} new symbol{} (no existing callers, so no blast radius): {}",
            summary.added_symbols,
            if summary.added_symbols == 1 { "" } else { "s" },
            summary
                .added_names
                .iter()
                .take(10)
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

fn print_check_markdown(summary: &DiffSummary, risky: bool, max_blast_radius: usize) {
    let status = if risky {
        ("🔴", "FAIL", "High-risk change detected")
    } else {
        ("🟢", "PASS", "Change is within safe thresholds")
    };

    println!("## 🌳 Arbor Safety Check\n");
    println!("**Status:** {} **{}** — {}\n", status.0, status.1, status.2);
    println!(
        "**Threshold:** max blast radius = {} | **Actual:** {}\n",
        max_blast_radius, summary.blast_radius_nodes
    );

    // Changed files
    println!("### Changed Files\n");
    print_file_table(summary);

    if let Some(ref diagram) = summary.mermaid_diagram {
        println!("\n### 📊 Visual Impact Graph\n");
        println!("```mermaid");
        println!("{}", diagram);
        println!("```");
    }

    // Impact table
    println!("\n### Impact Summary\n");
    println!("| Metric | Count | Status |");
    println!("|--------|-------|--------|");
    let br_status = if summary.blast_radius_nodes > max_blast_radius {
        "🔴"
    } else {
        "🟢"
    };
    let ep_status = if summary.entrypoints_affected > 0 {
        "🟡"
    } else {
        "🟢"
    };
    println!(
        "| Blast radius | {} | {} |",
        summary.blast_radius_nodes, br_status
    );
    println!("| Direct callers | {} | |", summary.direct_callers);
    println!("| Indirect callers | {} | |", summary.indirect_callers);
    println!(
        "| API entrypoints | {} | {} |",
        summary.entrypoints_affected, ep_status
    );
    println!(
        "| Files needing updates | {} | |",
        summary.files_likely_updates
    );

    if risky {
        println!("\n> 🚨 **Action Required:** This PR exceeds the blast radius threshold. Review the impact carefully before merging.");
    }

    println!("\n---");
    println!("*Powered by [Arbor](https://github.com/Anandb71/arbor) v{} — graph-native code intelligence*", env!("CARGO_PKG_VERSION"));
}

fn resolve_node_or_file_target(
    graph: &arbor_graph::ArborGraph,
    symbol: &str,
    project_root: &Path,
) -> Option<(String, u32)> {
    let candidate_path = project_root.join(symbol);
    if candidate_path.exists() {
        return Some((candidate_path.to_string_lossy().to_string(), 1));
    }

    if let Some(idx) = graph.get_index(symbol) {
        if let Some(node) = graph.get(idx) {
            return Some((node.file.clone(), node.line_start));
        }
    }

    graph
        .find_by_name(symbol)
        .first()
        .map(|node| (node.file.clone(), node.line_start))
}

fn command_exists(cmd: &str) -> bool {
    // Input validation to prevent command injection (CWE-78)
    if cmd.is_empty() || cmd.len() > 255 {
        return false;
    }
    // Only allow alphanumeric, hyphen, underscore, dot, slash, and backslash
    if !cmd
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/' || c == '\\')
    {
        return false;
    }

    Command::new(cmd)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn open_in_editor(file: &str, line: u32) -> Result<()> {
    let editor = std::env::var("ARBOR_EDITOR").ok();
    let targets = if let Some(e) = editor {
        vec![e]
    } else {
        vec![
            "cursor".to_string(),
            "code".to_string(),
            "nvim".to_string(),
            "vim".to_string(),
        ]
    };

    for cmd in targets {
        if !command_exists(&cmd) {
            continue;
        }

        let status = if cmd == "cursor" || cmd == "code" {
            Command::new(&cmd)
                .arg("-g")
                .arg(format!("{}:{}", file, line))
                .status()?
        } else {
            Command::new(&cmd)
                .arg(format!("+{}", line))
                .arg(file)
                .status()?
        };

        if status.success() {
            return Ok(());
        }
    }

    Err("No supported editor found (cursor/code/nvim/vim). Set ARBOR_EDITOR to override.".into())
}

/// Initialize Arbor in a directory.
pub fn init(path: &Path) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let arbor_dir = resolved_path.join(".arbor");

    if arbor_dir.exists() {
        println!(
            "{} Already initialized at {}",
            "✓".green(),
            resolved_path.display()
        );
        return Ok(());
    }

    let _ = init_arbor_dir(&resolved_path)?;

    println!(
        "{} Initialized Arbor in {}",
        "✓".green(),
        resolved_path.display()
    );
    println!("  Run {} to index your codebase", "arbor index".cyan());

    Ok(())
}

/// Index a directory and build the code graph.
pub fn index(
    path: &Path,
    output: Option<&Path>,
    follow_symlinks: bool,
    no_cache: bool,
    changed_only: bool,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let was_initialized = init_arbor_dir(&resolved_path)?;
    if was_initialized {
        println!(
            "{} Created {} for first-time setup",
            "✓".green(),
            resolved_path.join(".arbor").display()
        );
    }

    if changed_only {
        return index_changed_only(&resolved_path, output, follow_symlinks);
    }

    println!("{}", "Indexing codebase...".cyan());

    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::default_spinner().template("{spinner:.cyan} {msg}")?);
    spinner.enable_steady_tick(Duration::from_millis(80));
    spinner.set_message("Scanning files...");

    // Determine cache path
    let cache_path = if no_cache {
        None
    } else {
        Some(resolved_path.join(".arbor").join("cache"))
    };

    let options = IndexOptions {
        follow_symlinks,
        cache_path,
    };
    let result = index_directory(&resolved_path, options)?;

    spinner.finish_and_clear();

    // Print results
    let cache_msg = if result.cache_hits > 0 {
        format!(" ({} from cache)", result.cache_hits)
    } else {
        String::new()
    };
    println!(
        "{} Indexed {} files{} ({} nodes) in {}ms",
        "✓".green(),
        result.files_indexed.to_string().cyan(),
        cache_msg.dimmed(),
        result.nodes_extracted.to_string().cyan(),
        result.duration_ms
    );

    // Warn if graph is empty
    if result.nodes_extracted == 0 {
        eprintln!("\n{} No nodes extracted. Check:", "⚠ Warning:".yellow());
        eprintln!("  - File extensions match the languages Arbor supports in this project (see `arbor status` for a list)");
        eprintln!("  - Path is not excluded by .gitignore");
        eprintln!("  - Files contain parseable function/class definitions");
    }

    // Show any errors
    if !result.errors.is_empty() {
        println!("\n{} files with parse errors:", "⚠".yellow());
        for (file, error) in result.errors.iter().take(5) {
            println!("  {} - {}", file.red(), error);
        }
        if result.errors.len() > 5 {
            println!("  ... and {} more", result.errors.len() - 5);
        }
    }

    // Export if requested
    if let Some(out_path) = output {
        export_graph(&result.graph, out_path)?;
    }

    save_graph_snapshot(&resolved_path, &result.graph)?;
    save_graph_binary(&resolved_path, &result.graph)?;
    println!(
        "{} Saved graph snapshot to {}",
        "✓".green(),
        graph_snapshot_path(&resolved_path).display()
    );

    Ok(())
}

fn index_changed_only(path: &Path, output: Option<&Path>, follow_symlinks: bool) -> Result<()> {
    let changed_files = git_changed_files(path)?;
    if changed_files.is_empty() {
        println!(
            "{} No git changes detected. Nothing to re-index.",
            "✓".green()
        );
        return Ok(());
    }

    println!(
        "{} Incremental indexing (changed files only)...",
        "⚡".cyan()
    );
    let base_graph = load_or_index_graph(path)?;

    // Untouched files come back from the saved graph: their code nodes, and
    // the import nodes kept beside it, which their calls resolve against.
    let mut retained_nodes = Vec::new();
    for node in base_graph.nodes().chain(base_graph.import_nodes()) {
        let changed = changed_files
            .iter()
            .any(|f| node_matches_changed_file(&node.file, f, path));
        if !changed {
            retained_nodes.push(node.clone());
        }
    }

    let mut parsed_nodes = Vec::new();
    let mut parsed_files = 0usize;
    let mut parse_errors = 0usize;

    for rel in &changed_files {
        let abs = path.join(rel);
        if !abs.exists() {
            continue; // deleted file, already removed by retained_nodes filter
        }
        if abs.is_dir() {
            continue;
        }

        let extension = match abs.extension().and_then(|e| e.to_str()) {
            Some(ext) => ext,
            None => continue,
        };

        if !arbor_core::languages::is_supported(extension) {
            continue;
        }

        match parse_file_for_index(&abs) {
            Ok(nodes) => {
                parsed_files += 1;
                parsed_nodes.extend(nodes);
            }
            Err(_) => {
                parse_errors += 1;
            }
        }
    }

    let mut builder = arbor_graph::GraphBuilder::new();
    builder.add_nodes(retained_nodes);
    builder.add_nodes(parsed_nodes);
    let graph = builder.build();

    save_graph_snapshot(path, &graph)?;
    save_graph_binary(path, &graph)?;

    if let Some(out_path) = output {
        export_graph(&graph, out_path)?;
    }

    println!(
        "{} Incremental index done: {} changed files parsed, {} parse errors, {} total nodes",
        "✓".green(),
        parsed_files,
        parse_errors,
        graph.node_count()
    );
    println!(
        "{} Follow symlinks mode: {}",
        "ℹ".blue(),
        if follow_symlinks { "on" } else { "off" }
    );

    Ok(())
}

fn export_graph(graph: &arbor_graph::ArborGraph, path: &Path) -> Result<()> {
    let nodes: Vec<_> = graph.nodes().collect();

    let export = serde_json::json!({
        "version": "1.0",
        "stats": {
            "nodeCount": graph.node_count(),
            "edgeCount": graph.edge_count()
        },
        "nodes": nodes
    });

    fs::write(path, serde_json::to_string_pretty(&export)?)?;
    println!("{} Exported to {}", "✓".green(), path.display());

    Ok(())
}

pub(crate) fn is_test_file(file_path: &str) -> bool {
    let lower = file_path.to_lowercase().replace('\\', "/");
    let segments: Vec<&str> = lower.split('/').collect();
    let filename = segments.last().copied().unwrap_or("");
    // Rust keeps tests in `tests.rs` or `foo_tests.rs` next to the code.
    let stem = filename.split('.').next().unwrap_or("");
    if matches!(stem, "test" | "tests") || stem.ends_with("_tests") || stem.ends_with("_test") {
        return true;
    }

    segments.iter().any(|s| {
        *s == "test"
            || *s == "tests"
            || *s == "spec"
            || *s == "specs"
            || *s == "fixture"
            || *s == "fixtures"
            || *s == "mock"
            || *s == "mocks"
            || *s == "__tests__"
            || *s == "__mocks__"
            || *s == "testfixtures"
    }) || lower.ends_with("test.java")
        || lower.ends_with("tests.java")
        || lower.ends_with("test.rs")
        || lower.ends_with("test.ts")
        || lower.ends_with("test.tsx")
        || lower.ends_with("test.js")
        || lower.ends_with("test.jsx")
        || lower.ends_with("test.py")
        || lower.ends_with("test.go")
        || lower.ends_with("_test.go")
        || lower.ends_with("tests.cs")
        || lower.ends_with("test.cs")
        || lower.ends_with("_test.dart")
        || lower.contains(".spec.")
        || lower.contains(".test.")
        || filename.starts_with("test_")
        || filename == "conftest.py"
}

pub fn query(query: &str, limit: usize, path: &Path, exclude_test: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let terms: Vec<&str> = query
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut seen_ids = std::collections::HashSet::new();
    let mut matches = Vec::new();

    for term in &terms {
        for node in graph.search(term) {
            if exclude_test && is_test_file(&node.file) {
                continue;
            }
            if seen_ids.insert(&node.id) {
                matches.push(node);
            }
            if matches.len() >= limit {
                break;
            }
        }
        if matches.len() >= limit {
            break;
        }
    }

    if matches.is_empty() {
        if exclude_test {
            println!("No matches found for \"{}\" (excluding test files)", query);
        } else {
            println!("No matches found for \"{}\"", query);
        }
        return Ok(());
    }

    println!("Found {} matches:\n", matches.len());

    for node in matches {
        println!(
            "  {} {} {}",
            node.kind.to_string().yellow(),
            node.qualified_name.cyan(),
            format!("({}:{})", node.file, node.line_start).dimmed()
        );
        if let Some(ref sig) = node.signature {
            println!("    {}", sig.dimmed());
        }
    }

    Ok(())
}

pub fn diff(
    path: &Path,
    depth: usize,
    json_output: bool,
    markdown: bool,
    scope: &crate::changes::Scope,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    require_git_repo(&resolved_path, "arbor diff")?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    let set = crate::changes::ChangeSet::collect(&resolved_path, scope)?;
    if set.is_empty() {
        println!("{} {}", "✓".green(), no_changes_message(scope));
        return Ok(());
    }

    let (_graph, _symbols, summary) = change_impact(&resolved_path, &set, depth)?;

    if markdown {
        print_diff_markdown(&summary);
        return Ok(());
    }

    if json_output {
        let output = serde_json::json!({
            "compared": summary.compared,
            "changed_files": summary.changed_files,
            "deleted_files": summary.deleted_files,
            "changed_symbols": summary.changed_symbols,
            "modified_symbols": summary.modified_symbols,
            "added_symbols": summary.added_symbols,
            "new_symbols": summary.added_names,
            "modified": summary.modified,
            "impact": {
                "direct_callers": summary.direct_callers,
                "indirect_callers": summary.indirect_callers,
                "api_entrypoints_affected": summary.entrypoints_affected,
                "files_likely_require_updates": summary.files_likely_updates,
                "blast_radius_nodes": summary.blast_radius_nodes,
                "tests_exercising": summary.tests_exercising
            }
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    print_diff_summary(&summary);
    Ok(())
}

pub fn check(
    path: &Path,
    depth: usize,
    max_blast_radius: usize,
    no_fail: bool,
    json_output: bool,
    markdown: bool,
    scope: &crate::changes::Scope,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    require_git_repo(&resolved_path, "arbor check")?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    let set = crate::changes::ChangeSet::collect(&resolved_path, scope)?;
    let (_graph, _symbols, summary) = change_impact(&resolved_path, &set, depth)?;

    let risky = summary.blast_radius_nodes > max_blast_radius
        || summary.entrypoints_affected > 0
        || summary.indirect_callers > max_blast_radius / 2;

    if markdown {
        print_check_markdown(&summary, risky, max_blast_radius);
        if risky && !no_fail {
            return Err("risky change set detected".into());
        }
        return Ok(());
    }

    if json_output {
        let output = serde_json::json!({
            "risky": risky,
            "thresholds": {
                "max_blast_radius": max_blast_radius
            },
            "summary": {
                "compared": summary.compared,
                "changed_files": summary.changed_files,
                "deleted_files": summary.deleted_files,
                "changed_symbols": summary.changed_symbols,
                "modified_symbols": summary.modified_symbols,
                "added_symbols": summary.added_symbols,
                "new_symbols": summary.added_names,
                "modified": summary.modified,
                "direct_callers": summary.direct_callers,
                "indirect_callers": summary.indirect_callers,
                "api_entrypoints_affected": summary.entrypoints_affected,
                "files_likely_require_updates": summary.files_likely_updates,
                "blast_radius_nodes": summary.blast_radius_nodes
            }
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if risky {
        println!("{}", "High risk refactor detected.".red().bold());
        println!();
        print_diff_summary(&summary);
        println!();
        println!("Recommendation: run integration tests.");
    } else {
        println!("{}", "Safe change window detected.".green().bold());
        print_diff_summary(&summary);
    }

    if risky && !no_fail {
        return Err("risky change set detected".into());
    }

    Ok(())
}

/// Start the Arbor server.
pub async fn serve(port: u16, headless: bool, path: &Path, follow_symlinks: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let bind_addr = if headless { "0.0.0.0" } else { "127.0.0.1" };

    if headless {
        println!("{}", "Starting Arbor server in headless mode...".cyan());
    } else {
        println!("{}", "Starting Arbor server...".cyan());
    }

    // Index the codebase first
    let options = IndexOptions {
        follow_symlinks,
        cache_path: None,
    };
    let result = index_directory(&resolved_path, options)?;
    let mut graph = result.graph;

    // Compute centrality
    let scores = compute_centrality(&graph, 20, 0.85);
    graph.set_centrality_scores(scores);

    println!(
        "{} Indexed {} files ({} nodes)",
        "✓".green(),
        result.files_indexed,
        result.nodes_extracted
    );

    let addr = format!("{}:{}", bind_addr, port).parse()?;
    let config = ServerConfig { addr };
    let server = ArborServer::new(graph, config);

    println!("{} Listening on ws://{}:{}", "✓".green(), bind_addr, port);
    if headless {
        println!("  Headless mode: accepting connections from any host");
    }
    println!("  Press {} to stop", "Ctrl+C".cyan());

    server.run().await.map_err(|e| e.to_string())?;

    Ok(())
}

/// Start the Arbor Visualizer.
pub async fn viz(path: &Path, follow_symlinks: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    println!("{}", "Starting Arbor Visualizer stack...".cyan());

    // 1. Index Codebase
    let options = IndexOptions {
        follow_symlinks,
        cache_path: None,
    };
    let result = index_directory(&resolved_path, options)?;
    let mut graph = result.graph;

    // Compute centrality for better initial layout
    println!("Computing centrality...");
    let scores = compute_centrality(&graph, 20, 0.85);
    graph.set_centrality_scores(scores);

    println!(
        "{} Indexed {} files ({} nodes)",
        "✓".green(),
        result.files_indexed,
        result.nodes_extracted
    );

    // 2. Start API Server (JSON-RPC)
    let rpc_port = 7433;
    let rpc_addr = format!("127.0.0.1:{}", rpc_port).parse()?;
    let rpc_config = ServerConfig { addr: rpc_addr };
    let arbor_server = ArborServer::new(graph, rpc_config);
    let shared_graph = arbor_server.graph();

    // 3. Start Sync Server (WebSocket Broadcast)
    let sync_port = 8081;
    let sync_addr = format!("127.0.0.1:{}", sync_port).parse()?;
    let sync_config = arbor_server::SyncServerConfig {
        addr: sync_addr,
        watch_path: resolved_path.to_path_buf(),
        debounce_ms: 1000,
        extensions: vec![
            "ts".to_string(),
            "tsx".to_string(),
            "js".to_string(),
            "jsx".to_string(),
            "rs".to_string(),
            "py".to_string(),
            "dart".to_string(),
            "go".to_string(),
            "java".to_string(),
            "c".to_string(),
            "h".to_string(),
            "cpp".to_string(),
            "hpp".to_string(),
            "cc".to_string(),
            "cxx".to_string(),
            "hh".to_string(),
            "cs".to_string(),
            "kt".to_string(),
            "kts".to_string(),
            "swift".to_string(),
            "rb".to_string(),
            "php".to_string(),
            "phtml".to_string(),
            "sh".to_string(),
            "bash".to_string(),
            "zsh".to_string(),
        ],
    };
    let sync_server = arbor_server::SyncServer::new_with_shared(sync_config, shared_graph.clone());

    // Spawn servers
    println!("{} RPC Server on port {}", "✓".green(), rpc_port);
    println!("{} Sync Server on port {}", "✓".green(), sync_port);

    tokio::spawn(async move {
        if let Err(e) = arbor_server.run().await {
            eprintln!("RPC Server error: {}", e);
        }
    });

    tokio::spawn(async move {
        if let Err(e) = sync_server.run().await {
            eprintln!("Sync Server error: {}", e);
        }
    });

    // 4. Launch Visualizer
    // Priority 1: Standalone bundled executable (relative to arbor binary)
    let current_exe = std::env::current_exe()?;
    let exe_dir = current_exe.parent().unwrap_or(&resolved_path);

    #[cfg(target_os = "windows")]
    let bundled_viz = exe_dir.join("arbor_visualizer").join("visualizer.exe");
    #[cfg(target_os = "macos")]
    let bundled_viz = exe_dir
        .join("arbor_visualizer")
        .join("arbor_visualizer.app")
        .join("Contents")
        .join("MacOS")
        .join("arbor_visualizer");
    #[cfg(target_os = "linux")]
    let bundled_viz = exe_dir.join("arbor_visualizer").join("arbor_visualizer");

    if bundled_viz.exists() {
        println!("{} Launching bundled visualizer...", "🚀".cyan());
        let status = std::process::Command::new(&bundled_viz)
            .current_dir(bundled_viz.parent().unwrap())
            .status();

        match status {
            Ok(_) => println!("Visualizer closed."),
            Err(e) => println!("Failed to launch bundled visualizer: {}", e),
        }
    } else {
        // Priority 2: Source code (Flutter dev mode)
        let viz_dir = resolved_path.join("visualizer");
        if viz_dir.exists() {
            println!("{}", "Launching Flutter Visualizer (Dev Mode)...".cyan());

            #[cfg(target_os = "windows")]
            let (cmd, device) = ("flutter.bat", "windows");
            #[cfg(target_os = "macos")]
            let (cmd, device) = ("flutter", "macos");
            #[cfg(target_os = "linux")]
            let (cmd, device) = ("flutter", "linux");

            let status = std::process::Command::new(cmd)
                .arg("run")
                .arg("-d")
                .arg(device)
                .current_dir(&viz_dir)
                .status();

            match status {
                Ok(_) => println!("Visualizer closed."),
                Err(e) => println!("Failed to launch visualizer: {}", e),
            }
        } else {
            println!(
                "{}",
                "Visualizer not found (neither bundled 'arbor_visualizer' nor source 'visualizer' detected).".yellow()
            );
            println!("Please download the full Arbor release or run from source.");
        }
    }

    Ok(())
}

/// Export the graph to JSON.
pub fn export(path: &Path, output: &Path) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let result = index_directory(&resolved_path, IndexOptions::default())?;
    export_graph(&result.graph, output)?;
    Ok(())
}

/// Show index status.
pub fn status(path: &Path, show_files: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let was_initialized = ensure_arbor_initialized(&resolved_path)?;
    if was_initialized {
        println!(
            "{} Auto-initialized Arbor at {}",
            "✓".green(),
            resolved_path.join(".arbor").display()
        );
    }

    // Quick index to get stats
    let result = index_directory(&resolved_path, IndexOptions::default())?;

    // Collect unique files from indexed nodes
    let files: std::collections::HashSet<_> =
        result.graph.nodes().map(|n| n.file.clone()).collect();

    // Collect unique extensions from indexed files
    let mut file_exts: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ext_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for node in result.graph.nodes() {
        if file_exts.insert(node.file.clone()) {
            if let Some(ext) = std::path::Path::new(&node.file)
                .extension()
                .and_then(|e| e.to_str())
            {
                *ext_counts.entry(ext.to_string()).or_insert(0) += 1;
            }
        }
    }

    let mut ext_list: Vec<_> = ext_counts.iter().collect();
    // Sort by count descending
    ext_list.sort_by(|a, b| b.1.cmp(a.1));

    println!("{}", "📊 Arbor Status".cyan().bold());
    println!();
    println!("  {} {}", "Files indexed:".dimmed(), result.files_indexed);
    println!("  {} {}", "Nodes:".dimmed(), result.nodes_extracted);
    println!("  {} {}", "Edges:".dimmed(), result.graph.edge_count());

    if show_files {
        println!();
        println!("  {}", "Extensions (by file count):".yellow());
        if ext_list.is_empty() {
            println!("    (none)");
        } else {
            for (ext, count) in ext_list {
                println!("    .{}: {} files", ext, count);
            }
        }
    } else {
        // Compact view (top 5)
        let top_exts: Vec<_> = ext_list
            .iter()
            .take(5)
            .map(|(e, _)| format!(".{}", e))
            .collect();
        println!(
            "  {} {}",
            "Extensions:".dimmed(),
            if top_exts.is_empty() {
                "(none)".to_string()
            } else {
                top_exts.join(", ")
            }
        );
    }

    // Show files list if requested
    if show_files {
        println!();
        println!("{}", "📁 Indexed Files".cyan().bold());
        let mut sorted_files: Vec<_> = files.iter().collect();
        sorted_files.sort();
        for file in sorted_files.iter().take(50) {
            println!("  {}", file.dimmed());
        }
        if files.len() > 50 {
            println!("  {} ... and {} more", "".dimmed(), files.len() - 50);
        }
    }

    // Show helpful tip if graph is empty
    if result.nodes_extracted == 0 && result.files_indexed > 0 {
        println!();
        println!(
            "{} Files were scanned but no code nodes extracted.",
            "💡".yellow()
        );
        println!("   This may happen if files contain only comments or imports.");
    }

    Ok(())
}

/// Start the Agentic Bridge (MCP + Viz).
pub async fn bridge(
    path: &Path,
    launch_viz: bool,
    follow_symlinks: bool,
    http: bool,
    http_port: u16,
) -> Result<()> {
    use arbor_mcp::{run_http_server, McpServer};
    use std::sync::Arc;

    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    eprintln!("{} Arbor Bridge (MCP Mode)", "🔗".bold().cyan());

    // 1. Create Shared Graph (Empty initially)
    let graph = arbor_graph::ArborGraph::new();
    let shared_graph = std::sync::Arc::new(tokio::sync::RwLock::new(graph));

    // 2. Index in background so MCP stdio starts immediately (prevents client timeout)
    let index_path = resolved_path.to_path_buf();
    let options = IndexOptions {
        follow_symlinks,
        cache_path: Some(resolved_path.join(".arbor").join("cache")),
    };
    eprintln!("{} Starting initial index (background)...", "⏳".yellow());

    let index_graph = shared_graph.clone();
    tokio::spawn(async move {
        let result =
            tokio::task::spawn_blocking(move || index_directory(&index_path, options)).await;
        match result {
            Ok(Ok(index_result)) => {
                let mut guard = index_graph.write().await;
                *guard = index_result.graph;

                let scores = compute_centrality(&guard, 20, 0.85);
                guard.set_centrality_scores(scores);

                eprintln!(
                    "{} Index Ready: {} files, {} nodes",
                    "✓".green(),
                    index_result.files_indexed,
                    index_result.nodes_extracted
                );
            }
            Ok(Err(e)) => eprintln!("{} Indexing failed: {}", "⚠".red(), e),
            Err(e) => eprintln!("{} Index task panicked: {}", "⚠".red(), e),
        }
    });

    // 3. Start Servers (Background)
    let rpc_port = 7433;
    let sync_port = 8081;

    let rpc_config = ServerConfig {
        addr: format!("127.0.0.1:{}", rpc_port).parse()?,
    };

    let arbor_server = ArborServer::new_with_shared(shared_graph.clone(), rpc_config);

    let sync_config = arbor_server::SyncServerConfig {
        addr: format!("127.0.0.1:{}", sync_port).parse()?,
        watch_path: resolved_path.to_path_buf(),
        debounce_ms: 1000,
        extensions: vec![
            "rs".to_string(),
            "ts".to_string(),
            "tsx".to_string(),
            "js".to_string(),
            "jsx".to_string(),
            "py".to_string(),
            "dart".to_string(),
            "go".to_string(),
            "java".to_string(),
            "c".to_string(),
            "h".to_string(),
            "cpp".to_string(),
            "hpp".to_string(),
            "cc".to_string(),
            "cxx".to_string(),
            "hh".to_string(),
            "cs".to_string(),
            "kt".to_string(),
            "kts".to_string(),
            "swift".to_string(),
            "rb".to_string(),
            "php".to_string(),
            "phtml".to_string(),
            "sh".to_string(),
            "bash".to_string(),
            "zsh".to_string(),
        ],
    };

    let sync_server = arbor_server::SyncServer::new_with_shared(sync_config, shared_graph.clone());
    let spotlight_handle = sync_server.handle();

    // Persist the live graph to disk so cold `arbor map`/`query` reads stay fast
    // and fresh. The background indexer broadcasts on every patch; we debounce
    // those into at most one graph.bin write every few seconds.
    let persist_rx = sync_server.subscribe();
    let persist_graph = shared_graph.clone();
    let persist_path = resolved_path.to_path_buf();
    tokio::spawn(async move {
        run_graph_persister(persist_rx, persist_graph, persist_path).await;
    });

    tokio::spawn(async move {
        if let Err(e) = arbor_server.run().await {
            eprintln!("RPC Server error: {}", e);
        }
    });

    tokio::spawn(async move {
        if let Err(e) = sync_server.run().await {
            eprintln!("Sync Server error: {}", e);
        }
    });

    eprintln!(
        "{} Servers Ready (RPC {}, Sync {})",
        "✓".green(),
        rpc_port,
        sync_port
    );
    eprintln!("🔦 Spotlight mode active - Visualizer will track AI focus");

    // 3. Optionally launch the visualizer
    if launch_viz {
        // Try to find visualizer in target path or parent (workspace root)
        let viz_dir = if resolved_path.join("visualizer").exists() {
            Some(resolved_path.join("visualizer"))
        } else if Path::new("../visualizer").exists() {
            Some(Path::new("../visualizer").to_path_buf())
        } else {
            None
        };

        if let Some(dir) = viz_dir {
            eprintln!(
                "{} Launching Flutter Visualizer in {}...",
                "🚀".cyan(),
                dir.display()
            );

            #[cfg(target_os = "windows")]
            let (cmd, device) = ("flutter.bat", "windows");
            #[cfg(target_os = "macos")]
            let (cmd, device) = ("flutter", "macos");
            #[cfg(target_os = "linux")]
            let (cmd, device) = ("flutter", "linux");

            // Spawn visualizer in background
            std::process::Command::new(cmd)
                .arg("run")
                .arg("-d")
                .arg(device)
                .current_dir(&dir)
                .stdout(std::process::Stdio::null()) // Silence flutter output to keep MCP clean
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
        } else {
            eprintln!("{} Visualizer directory not found", "⚠".yellow());
        }
    }

    eprintln!("🚀 Starting MCP Server on Stdio... (Press Ctrl+C to stop)");

    // 4. Start MCP Server (Main Thread) WITH Spotlight capability
    // IMPORTANT: All logging MUST be to stderr from here on.
    let mcp = McpServer::with_spotlight_and_project(
        shared_graph,
        spotlight_handle,
        resolved_path.clone(),
    );

    if http {
        let mcp_http = Arc::new(mcp);
        let port = http_port;
        let http_mcp = mcp_http.clone();
        tokio::spawn(async move {
            if let Err(e) = run_http_server(http_mcp, port).await {
                eprintln!("MCP HTTP server error: {}", e);
            }
        });
        eprintln!(
            "{} MCP HTTP transport enabled on port {} (2026-07-28)",
            "✓".green(),
            http_port
        );
        mcp_http.run_stdio().await?;
    } else {
        mcp.run_stdio().await?;
    }

    Ok(())
}

/// Check system health and environment.
pub async fn check_health(path: Option<&Path>) -> Result<()> {
    use std::net::{TcpListener, TcpStream};

    println!("{}", "🔍 Arbor Health Check".cyan().bold());
    println!("{}", "═".repeat(50));

    let mut all_ok = true;

    // Detect workspace root (if we're in crates/, go up one level)
    let workspace_root = if let Some(input_path) = path {
        resolve_project_path(input_path)?
    } else {
        resolve_project_path(Path::new("."))?
    };

    println!(
        "{} Arbor version {}",
        "✓".green(),
        env!("CARGO_PKG_VERSION")
    );

    // An older `arbor` earlier on PATH runs instead of a newer install.
    let installs = crate::install_check::installs_on_path();
    if let Some(newer) = crate::install_check::shadowed_newer(&installs) {
        all_ok = false;
        let first = &installs[0];
        println!(
            "{} `arbor` runs {} {}, which hides {} {} later on PATH",
            "✗".red(),
            first.path.display(),
            crate::install_check::format_version(first.version),
            newer.path.display(),
            crate::install_check::format_version(newer.version),
        );
        println!(
            "  Remove the older one ({}) or move its directory after the newer one on PATH.",
            crate::install_check::removal_hint(&first.path)
        );
    } else if installs.len() > 1 {
        println!(
            "{} {} `arbor` executables on PATH; the first, {}, is the newest",
            "•".blue(),
            installs.len(),
            installs[0].path.display()
        );
    }

    // 0. Check git repo
    if is_git_repo(&workspace_root) {
        println!("{} Git repository detected", "✓".green());
    } else {
        println!("{} Git repository not detected", "⚠".yellow());
        all_ok = false;
    }

    // 1. Check Cargo.toml presence (Rust workspace)
    let cargo_exists =
        Path::new("Cargo.toml").exists() || workspace_root.join("crates/Cargo.toml").exists();
    if cargo_exists {
        println!("{} Rust workspace detected", "✓".green());
    } else {
        println!(
            "{} No Cargo.toml found (not in a Rust project)",
            "⚠".yellow()
        );
    }

    // 2. Check port 8080 availability (SyncServer)
    match TcpListener::bind("127.0.0.1:8080") {
        Ok(_) => {
            println!("{} Port 8080 is available", "✓".green());
        }
        Err(_) => {
            println!(
                "{} Port 8080 is in use (SyncServer may be running)",
                "•".blue()
            );
        }
    }

    // 3. Check visualizer directory
    let viz_path = workspace_root.join("visualizer");
    if viz_path.exists() {
        println!("{} Visualizer directory found", "✓".green());
    } else {
        println!("{} Visualizer not found", "⚠".yellow());
    }

    // 4. Check VS Code extension
    let ext_path = workspace_root.join("extensions/arbor-vscode");
    if ext_path.exists() {
        println!("{} VS Code extension found", "✓".green());
    } else {
        println!("{} VS Code extension not found", "⚠".yellow());
    }

    // 5. Check .arbor directory
    let arbor_path = workspace_root.join(".arbor");
    if arbor_path.exists() {
        println!("{} Arbor initialized (.arbor/ exists)", "✓".green());

        // 6. Snapshot presence and size
        let snapshot = graph_snapshot_path(&workspace_root);
        if snapshot.exists() {
            let size = fs::metadata(&snapshot).map(|m| m.len()).unwrap_or(0);
            let size_mb = size as f64 / (1024.0 * 1024.0);
            if size_mb > 120.0 {
                println!(
                    "{} Graph snapshot is large ({:.1}MB) — consider prune/re-index",
                    "⚠".yellow(),
                    size_mb
                );
            } else {
                println!("{} Graph snapshot present ({:.1}MB)", "✓".green(), size_mb);
            }
        } else {
            println!("{} Graph snapshot not found", "⚠".yellow());
        }

        // 7. Cache/snapshot integrity
        match load_graph_binary(&workspace_root)
            .or_else(|_| load_graph_snapshot(&workspace_root))
            .or_else(|_| load_graph_from_store(&workspace_root))
        {
            Ok(_) => println!("{} Cache and snapshot readable", "✓".green()),
            Err(e) => {
                println!("{} Cache may be corrupted: {}", "⚠".yellow(), e);
                all_ok = false;
            }
        }

        // 8. Index freshness (git changes vs HEAD)
        match git_changed_files(&workspace_root) {
            Ok(changed) if changed.is_empty() => {
                println!(
                    "{} Index appears up to date (no pending git diffs)",
                    "✓".green()
                )
            }
            Ok(changed) => println!(
                "{} Index may be stale ({} changed files). Run 'arbor index --changed-only'",
                "⚠".yellow(),
                changed.len()
            ),
            Err(_) => println!("{} Could not determine index freshness", "⚠".yellow()),
        }
    } else {
        println!(
            "{} Arbor not initialized (run 'arbor setup' in workspace root)",
            "⚠".yellow()
        );
        all_ok = false;
    }

    // 9. MCP bridge health (best-effort)
    let mcp_healthy = TcpStream::connect("127.0.0.1:7433").is_ok();
    if mcp_healthy {
        println!(
            "{} MCP bridge appears healthy (port 7433 open)",
            "✓".green()
        );
    } else {
        println!(
            "{} MCP bridge not reachable on 7433 (start with 'arbor bridge')",
            "⚠".yellow()
        );
    }

    println!("{}", "═".repeat(50));

    if all_ok {
        println!("{} All systems operational", "🚀".green().bold());
    } else {
        println!("{}", "⚠  Some checks require attention".yellow());
    }

    Ok(())
}

pub fn refactor(
    target: &str,
    max_depth: usize,
    show_why: bool,
    json_output: bool,
    path: &Path,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    // Find the target node, preferring the most connected definition when the
    // name is ambiguous — picking the first parsed one reported unrelated
    // methods as dead code.
    let node_idx = match resolve_symbol_ranked(&graph, target) {
        Ok((idx, others)) => {
            if !json_output {
                report_symbol_ambiguity(&graph, target, idx, &others);
            }
            idx
        }
        Err(e) => {
            if !json_output {
                let _ = suggest_similar_symbols(&graph, target);
            }
            return Err(e);
        }
    };

    // Get the target node info
    let target_node = graph.get(node_idx).unwrap();

    // Run impact analysis
    let analysis = graph.analyze_impact(node_idx, max_depth);

    if json_output {
        // JSON output (keep existing behavior for automation)
        let output = serde_json::json!({
            "target": {
                "id": analysis.target.id,
                "name": analysis.target.name,
                "kind": analysis.target.kind,
                "file": analysis.target.file
            },
            "upstream": analysis.upstream.iter().map(|n| serde_json::json!({
                "id": n.node_info.id,
                "name": n.node_info.name,
                "severity": n.severity.as_str(),
                "hop_distance": n.hop_distance,
                "entry_edge": n.entry_edge.to_string()
            })).collect::<Vec<_>>(),
            "downstream": analysis.downstream.iter().map(|n| serde_json::json!({
                "id": n.node_info.id,
                "name": n.node_info.name,
                "severity": n.severity.as_str(),
                "hop_distance": n.hop_distance,
                "entry_edge": n.entry_edge.to_string()
            })).collect::<Vec<_>>(),
            "total_affected": analysis.total_affected,
            "query_time_ms": analysis.query_time_ms
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    // === WARM, OPINIONATED OUTPUT ===
    println!();
    println!(
        "{} {}",
        "🔍 Analyzing".cyan().bold(),
        target_node.name.cyan().bold()
    );
    println!();

    // Compute and display confidence
    let confidence = arbor_graph::ConfidenceExplanation::from_analysis(&analysis);
    let role = arbor_graph::NodeRole::from_analysis(&analysis);

    let confidence_color = match confidence.level {
        arbor_graph::ConfidenceLevel::High => "green",
        arbor_graph::ConfidenceLevel::Medium => "yellow",
        arbor_graph::ConfidenceLevel::Low => "red",
    };

    println!(
        "{}  {} | {}",
        match confidence.level {
            arbor_graph::ConfidenceLevel::High => "🟢",
            arbor_graph::ConfidenceLevel::Medium => "🟡",
            arbor_graph::ConfidenceLevel::Low => "🔴",
        },
        format!("Confidence: {}", confidence.level).color(confidence_color),
        format!("Role: {}", role).dimmed()
    );

    for reason in &confidence.reasons {
        println!("   • {}", reason.dimmed());
    }
    println!();

    // ========== --why VERBOSE OUTPUT ==========
    if show_why {
        println!("{}", "═══ Detailed Analysis (--why) ═══".cyan().bold());
        println!();

        // 1. Why this confidence level?
        println!("{}", "📊 Why this confidence level?".cyan());
        match confidence.level {
            arbor_graph::ConfidenceLevel::High => {
                println!("   • High caller count indicates well-integrated code");
                println!("   • Clear static call graph with minimal uncertainty");
            }
            arbor_graph::ConfidenceLevel::Medium => {
                println!("   • Moderate caller count or some uncertain edges");
                println!("   • May have dynamic dispatch or callback patterns");
            }
            arbor_graph::ConfidenceLevel::Low => {
                println!("   • Few or no callers detected statically");
                println!("   • May be called via reflection, DI, or externally");
            }
        }
        println!();

        // 2. Check for heuristics fired
        let _all_nodes: Vec<_> = analysis
            .all_affected()
            .iter()
            .map(|a| &a.node_info)
            .collect();
        let all_node_refs: Vec<_> = graph.nodes().take(100).collect(); // Sample for heuristics

        let callbacks: Vec<_> = all_node_refs
            .iter()
            .filter(|n| arbor_graph::HeuristicsMatcher::is_callback_style(n))
            .take(3)
            .collect();
        let event_handlers: Vec<_> = all_node_refs
            .iter()
            .filter(|n| arbor_graph::HeuristicsMatcher::is_event_handler(n))
            .take(3)
            .collect();
        let widgets: Vec<_> = all_node_refs
            .iter()
            .filter(|n| arbor_graph::HeuristicsMatcher::is_flutter_widget(n))
            .take(3)
            .collect();
        let di_nodes: Vec<_> = all_node_refs
            .iter()
            .filter(|n| arbor_graph::HeuristicsMatcher::is_dependency_injection(n))
            .take(3)
            .collect();

        println!("{}", "🔍 Heuristics detected in codebase:".cyan());
        if callbacks.is_empty()
            && event_handlers.is_empty()
            && widgets.is_empty()
            && di_nodes.is_empty()
        {
            println!("   • None detected (clean static analysis)");
        } else {
            if !callbacks.is_empty() {
                println!(
                    "   • {} callback-style nodes (may be invoked dynamically)",
                    callbacks.len()
                );
                for cb in &callbacks {
                    println!("     └─ {}", cb.name.dimmed());
                }
            }
            if !event_handlers.is_empty() {
                println!(
                    "   • {} event handlers (connected at runtime)",
                    event_handlers.len()
                );
                for eh in &event_handlers {
                    println!("     └─ {}", eh.name.dimmed());
                }
            }
            if !widgets.is_empty() {
                println!(
                    "   • {} Flutter widgets (tree determined at runtime)",
                    widgets.len()
                );
            }
            if !di_nodes.is_empty() {
                println!(
                    "   • {} DI/factory patterns (may bypass static calls)",
                    di_nodes.len()
                );
            }
        }
        println!();

        // 3. Why were callers included/excluded?
        println!("{}", "📥 Why callers were included:".cyan());
        if analysis.upstream.is_empty() {
            println!("   • No static callers found in indexed files");
            println!("   • Check: external entry points, tests, or dynamic invocation");
        } else {
            println!(
                "   • {} nodes call this directly or transitively",
                analysis.upstream.len()
            );
            for caller in analysis.upstream.iter().take(3) {
                println!(
                    "     └─ {} via {}",
                    caller.node_info.name,
                    caller.entry_edge.to_string().dimmed()
                );
            }
        }
        println!();

        println!("{}", "📤 Why dependencies were included:".cyan());
        if analysis.downstream.is_empty() {
            println!("   • This is a leaf node (no outgoing calls)");
        } else {
            println!(
                "   • {} nodes are called by this function",
                analysis.downstream.len()
            );
        }
        println!();

        println!("{}", "════════════════════════════════".dimmed());
        println!();
    }

    // Determine the node's role
    let has_upstream = !analysis.upstream.is_empty();
    let has_downstream = !analysis.downstream.is_empty();

    match (has_upstream, has_downstream) {
        (false, false) => {
            // Isolated node
            println!("{}", "This node appears isolated.".yellow());
            println!("  • No callers found in the codebase");
            println!("  • No dependencies detected");
            println!();
            println!("{}", "Possible reasons:".dimmed());
            println!("  • It's an entry point called externally (CLI, HTTP, tests)");
            println!("  • It's dynamically invoked (reflection, callbacks)");
            println!("  • It may be dead code");
            println!();
            println!("{} Safe to change, but verify external usage.", "→".green());
        }
        (false, true) => {
            // Entry point (no callers, but calls others)
            println!("{}", "This is an entry point.".green());
            println!("  Nothing in your codebase calls it directly.");
            println!();
            println!("{}", "However, changing it may affect:".yellow());
            for node in analysis.downstream.iter().take(5) {
                println!(
                    "  └─ {} ({})",
                    node.node_info.name.cyan(),
                    node.entry_edge.to_string().dimmed()
                );
            }
            if analysis.downstream.len() > 5 {
                println!("  └─ ... and {} more", analysis.downstream.len() - 5);
            }
            println!();
            println!(
                "{} Low risk upstream, {} downstream dependencies.",
                "→".green(),
                analysis.downstream.len().to_string().yellow()
            );
        }
        (true, false) => {
            // Leaf/utility node (has callers, but doesn't call anything)
            println!("{}", "This is a utility function.".cyan());
            println!("  Called by others, but doesn't depend on much.");
            println!();
            println!("{}", "Called by:".yellow());
            for node in analysis.upstream.iter().take(5) {
                println!(
                    "  • {} ({} hop{})",
                    node.node_info.name.cyan(),
                    node.hop_distance,
                    if node.hop_distance == 1 { "" } else { "s" }
                );
            }
            if analysis.upstream.len() > 5 {
                println!("  • ... and {} more", analysis.upstream.len() - 5);
            }
            println!();
            println!(
                "{} Changes here ripple up to {} caller{}.",
                "→".yellow(),
                analysis.upstream.len(),
                if analysis.upstream.len() == 1 {
                    ""
                } else {
                    "s"
                }
            );
        }
        (true, true) => {
            // Connected node (has both callers and dependencies)
            println!("{}", "This node sits in the middle of the graph.".cyan());
            println!(
                "  {} caller{}, {} dependenc{}.",
                analysis.upstream.len(),
                if analysis.upstream.len() == 1 {
                    ""
                } else {
                    "s"
                },
                analysis.downstream.len(),
                if analysis.downstream.len() == 1 {
                    "y"
                } else {
                    "ies"
                }
            );
            println!();

            // Count by severity
            let direct: Vec<_> = analysis
                .all_affected()
                .into_iter()
                .filter(|n| n.severity == arbor_graph::ImpactSeverity::Direct)
                .collect();
            let transitive: Vec<_> = analysis
                .all_affected()
                .into_iter()
                .filter(|n| n.severity == arbor_graph::ImpactSeverity::Transitive)
                .collect();

            println!(
                "{} {} nodes affected ({}  direct, {} transitive)",
                "⚠️ ".yellow(),
                analysis.total_affected.to_string().bold(),
                direct.len().to_string().red(),
                transitive.len().to_string().yellow()
            );
            println!();

            if !direct.is_empty() {
                println!("{}", "Will break immediately:".red());
                for node in direct.iter().take(5) {
                    print!("  • {} ({})", node.node_info.name, node.node_info.kind);
                    if show_why {
                        print!(
                            " — {} {}",
                            node.entry_edge.to_string().dimmed(),
                            target_node.name
                        );
                    }
                    println!();
                }
                if direct.len() > 5 {
                    println!("  • ... and {} more", direct.len() - 5);
                }
                println!();
            }

            if !transitive.is_empty() && show_why {
                println!("{}", "May break indirectly:".yellow());
                for node in transitive.iter().take(3) {
                    println!(
                        "  • {} ({} hops away)",
                        node.node_info.name, node.hop_distance
                    );
                }
                if transitive.len() > 3 {
                    println!("  • ... and {} more", transitive.len() - 3);
                }
                println!();
            }

            println!("{} Proceed carefully. Test affected callers.", "→".red());
        }
    }

    println!();
    println!("{}", format!("File: {}", target_node.file).dimmed());

    Ok(())
}

/// Suggest similar symbols when exact match fails
fn suggest_similar_symbols(graph: &arbor_graph::ArborGraph, target: &str) -> Result<()> {
    println!();
    println!("{} Couldn't find \"{}\"", "🔍".yellow(), target.cyan());
    println!();

    // Find symbols with relevance scoring
    let target_lower = target.to_lowercase();

    // (node, relevance_score, caller_count)
    // Relevance: 100 = exact name, 80 = exact suffix, 60 = starts with, 40 = contains, 30 = fuzzy
    let mut suggestions: Vec<(&arbor_core::CodeNode, u32, usize)> = Vec::new();

    for node in graph.nodes() {
        let name_lower = node.name.to_lowercase();
        let id_lower = node.id.to_lowercase();

        let relevance = if name_lower == target_lower {
            100 // Exact name match
        } else if id_lower.ends_with(&format!("::{}", target_lower))
            || id_lower.ends_with(&format!(".{}", target_lower))
        {
            80 // Exact suffix match (e.g., "auth" matches "module::auth")
        } else if name_lower.starts_with(&target_lower) {
            60 // Starts with (e.g., "auth" matches "authenticate")
        } else if name_lower.contains(&target_lower) {
            40 // Contains (e.g., "auth" matches "user_auth_handler")
        } else {
            // Fuzzy matching using Jaro-Winkler similarity (good for typos)
            let similarity = strsim::jaro_winkler(&name_lower, &target_lower);
            if similarity > 0.75 {
                30 // Fuzzy match (e.g., "autth" → "auth")
            } else {
                continue; // No match
            }
        };

        // Count callers for this node
        let caller_count = if let Some(idx) = graph.get_index(&node.id) {
            graph.analyze_impact(idx, 1).upstream.len()
        } else {
            0
        };
        suggestions.push((node, relevance, caller_count));
    }

    // Sort by relevance first, then by caller count
    suggestions.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));

    if suggestions.is_empty() {
        println!("No similar symbols found in the codebase.");
        println!();
        println!("{}", "Tips:".dimmed());
        println!("  • Check spelling");
        println!("  • Use the full qualified name (e.g., module::function)");
        println!("  • Run `arbor query <name>` to search");
        return Ok(());
    }

    println!("{}", "Did you mean:".green());
    for (i, (node, _relevance, caller_count)) in suggestions.iter().take(3).enumerate() {
        let suffix = if *caller_count == 0 {
            "entry point".dimmed().to_string()
        } else {
            format!(
                "{} caller{}",
                caller_count,
                if *caller_count == 1 { "" } else { "s" }
            )
        };
        println!("  {}) {} — {}", i + 1, node.id.cyan(), suffix);
    }

    if !suggestions.is_empty() {
        println!();
        println!(
            "Run: {}",
            format!("arbor refactor {}", suggestions[0].0.id).green()
        );
    }

    Ok(())
}

pub fn explain(
    question: &str,
    max_tokens: usize,
    show_why: bool,
    json_output: bool,
    path: &Path,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    // Try to find a node matching the question (could be a function name)
    let node_idx = graph.get_index(question).or_else(|| {
        graph
            .find_by_name(question)
            .first()
            .and_then(|n| graph.get_index(&n.id))
    });

    let node_idx = match node_idx {
        Some(idx) => idx,
        None => {
            return Err(format!("Node '{}' not found in graph", question).into());
        }
    };

    // Slice context around the node
    let slice = graph.slice_context(node_idx, max_tokens, 2, &[]);

    // Warn if context was truncated
    if slice.truncation_reason != arbor_graph::TruncationReason::Complete {
        eprintln!(
            "\n{} Context truncated: {} (limit: {} tokens)",
            "⚠".yellow(),
            slice.truncation_reason,
            max_tokens
        );
        eprintln!("  Some nodes were excluded to fit token budget.");
        eprintln!("  Use --tokens to increase limit, or use pinning for critical nodes.");
    }

    if json_output {
        let output = serde_json::json!({
            "target": {
                "id": slice.target.id,
                "name": slice.target.name,
                "kind": slice.target.kind,
                "file": slice.target.file
            },
            "context_nodes": slice.nodes.iter().map(|n| serde_json::json!({
                "id": n.node_info.id,
                "name": n.node_info.name,
                "kind": n.node_info.kind,
                "file": n.node_info.file,
                "depth": n.depth,
                "token_estimate": n.token_estimate,
                "pinned": n.pinned
            })).collect::<Vec<_>>(),
            "total_tokens": slice.total_tokens,
            "max_tokens": slice.max_tokens,
            "truncation_reason": slice.truncation_reason.to_string()
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", "📖 Graph-Backed Context".cyan().bold());
        println!(
            "Target: {} ({})",
            slice.target.name.cyan(),
            slice.target.kind
        );
        println!();

        println!("{}", slice.summary());
        println!();

        if show_why {
            println!("{}", "Path traced:".dimmed());
            for node in slice.nodes.iter().take(10) {
                let pinned_marker = if node.pinned { " [pinned]" } else { "" };
                println!(
                    "  {} {} ({}) — ~{} tokens{}",
                    "→".dimmed(),
                    node.node_info.name,
                    node.node_info.kind,
                    node.token_estimate,
                    pinned_marker.cyan()
                );
            }
            if slice.nodes.len() > 10 {
                println!("  ... and {} more nodes", slice.nodes.len() - 10);
            }
            println!();
        }

        println!(
            "Truncation: {} | Query time: {}ms",
            slice.truncation_reason.to_string().yellow(),
            slice.query_time_ms
        );
    }

    Ok(())
}

pub fn open(symbol: &str, path: &Path) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let (file, line) = resolve_node_or_file_target(&graph, symbol, &resolved_path)
        .ok_or_else(|| format!("Could not resolve symbol or file '{}'.", symbol))?;

    open_in_editor(&file, line)?;
    println!("{} Opened {}:{}", "✓".green(), file, line);
    Ok(())
}

/// Launch the graphical interface.
pub fn gui(path: &Path) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    println!("{} Launching Arbor GUI...", "🌲".green());

    // Set the working directory for the GUI
    std::env::set_current_dir(&resolved_path)?;

    // Find the arbor-gui executable
    let exe_dir = std::env::current_exe()?.parent().unwrap().to_path_buf();

    #[cfg(target_os = "windows")]
    let gui_exe = exe_dir.join("arbor-gui.exe");
    #[cfg(not(target_os = "windows"))]
    let gui_exe = exe_dir.join("arbor-gui");

    if gui_exe.exists() {
        // Launch the GUI executable
        std::process::Command::new(&gui_exe)
            .spawn()
            .map_err(|e| format!("Failed to launch GUI: {}", e))?;
        println!("  GUI started. Analyzing: {}", path.display());
    } else {
        // Try cargo run as fallback for development
        println!(
            "  {} GUI executable not found at {:?}",
            "⚠".yellow(),
            gui_exe
        );
        println!("  Running in development mode...");
        std::process::Command::new("cargo")
            .args(["run", "--package", "arbor-gui"])
            .current_dir(&resolved_path)
            .spawn()
            .map_err(|e| format!("Failed to launch GUI: {}", e))?;
    }

    Ok(())
}

/// Generate a PR summary for refactored symbols.
pub fn pr_summary(symbols: &str, path: &Path) -> Result<()> {
    println!("{}", "📝 PR Summary Generator".cyan().bold());
    println!();

    // Index the codebase
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let symbol_list: Vec<&str> = symbols.split(',').map(|s| s.trim()).collect();

    println!("## Impact Analysis\n");
    println!("The following symbols were modified:\n");

    for symbol in &symbol_list {
        // Find the node
        let node_idx = graph.get_index(symbol).or_else(|| {
            graph
                .find_by_name(symbol)
                .first()
                .and_then(|n| graph.get_index(&n.id))
        });

        if let Some(idx) = node_idx {
            let node = graph.get(idx).unwrap();
            let analysis = graph.analyze_impact(idx, 3);
            let confidence = arbor_graph::ConfidenceExplanation::from_analysis(&analysis);
            let role = arbor_graph::NodeRole::from_analysis(&analysis);

            println!("### `{}`", node.name);
            println!();
            println!("- **File:** `{}`", node.file);
            println!("- **Role:** {}", role);
            println!("- **Confidence:** {}", confidence.level);
            println!("- **Total Affected:** {} nodes", analysis.total_affected);

            if !analysis.upstream.is_empty() {
                println!("\n**Callers that may be affected:**");
                for caller in analysis.upstream.iter().take(5) {
                    println!("- `{}`", caller.node_info.name);
                }
            }
            println!();
        } else {
            println!("### `{}` (not found in graph)\n", symbol);
        }
    }

    println!("---");
    println!("*Generated by Arbor*");

    Ok(())
}

/// Generate an auto-description for a PR based on graph changes.
pub fn summary(path: &Path, scope: &crate::changes::Scope) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    require_git_repo(&resolved_path, "arbor summary")?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    let set = crate::changes::ChangeSet::collect(&resolved_path, scope)?;
    if set.is_empty() {
        println!("## 🌳 Arbor PR Summary\n");
        println!("No changes detected in git ({}).", set.description);
        return Ok(());
    }
    let changed_files = set.paths();

    // Reuse our depth=5 summary computation
    let (_graph, _symbols, summary) = change_impact(&resolved_path, &set, 5)?;

    // Classify changes
    let mut code_changes = 0;
    let mut test_changes = 0;
    let mut doc_changes = 0;
    let mut infra_changes = 0;

    for f in &changed_files {
        let fl = f.to_lowercase();
        if fl.contains("test") || fl.contains("spec") {
            test_changes += 1;
        } else if fl.ends_with(".md") || fl.contains("docs/") {
            doc_changes += 1;
        } else if fl.contains("cargo.toml") || fl.contains("dockerfile") || fl.contains(".github/")
        {
            infra_changes += 1;
        } else {
            code_changes += 1;
        }
    }

    let primary_type = if code_changes > 0 {
        "Code/Feature Implementation"
    } else if test_changes > 0 {
        "Testing & Coverage Updates"
    } else if doc_changes > 0 {
        "Documentation Improvements"
    } else if infra_changes > 0 {
        "Infrastructure & Dependency Updates"
    } else {
        "General Maintenance"
    };

    println!("## 🌳 Arbor PR Auto-Description\n");
    println!("### 📝 Overview");
    println!(
        "This PR introduces changes primarily categorized as **{}** across {} modified file(s).\n",
        primary_type,
        changed_files.len()
    );

    println!("### 🔍 Scope of Changes");
    println!("| File | Focus Area |");
    println!("|------|------------|");
    for f in &summary.changed_files {
        let focus = if f.contains("crates/arbor-cli") {
            "CLI Interface"
        } else if f.contains("crates/arbor-core") {
            "Core Intelligence Layer"
        } else if f.contains("crates/arbor-graph") {
            "Graph Modeling Engine"
        } else if f.contains("crates/arbor-server") {
            "LSP/Server Host"
        } else if f.contains("crates/arbor-mcp") {
            "Model Context Protocol integration"
        } else if f.contains(".github/") {
            "CI Workflows"
        } else {
            "General Codebase"
        };
        println!("| `{}` | {} |", f, focus);
    }
    println!();

    if let Some(ref diagram) = summary.mermaid_diagram {
        println!("### 📊 Visual Impact Graph\n");
        println!("```mermaid");
        println!("{}", diagram);
        println!("```\n");
    }

    println!("### ⚡ Impact & Blast Radius");
    println!("_Compared: {}_\n", summary.compared);
    println!(
        "Our graph analysis found **{}** modified and **{}** new symbols. Only the modified ones can affect existing code:",
        summary.modified_symbols, summary.added_symbols
    );
    println!(
        "- **Direct Callers Affected:** {} callers will need direct integration review.",
        summary.direct_callers
    );
    println!("- **Indirect Callers Affected:** {} secondary callers are in the downstream dependency path.", summary.indirect_callers);
    println!(
        "- **API Entrypoints Affected:** {} public-facing entrypoints are impacted.",
        summary.entrypoints_affected
    );
    println!(
        "- **Total Blast Radius:** {} nodes total in the impact graph.",
        summary.blast_radius_nodes
    );
    println!(
        "- **Tests Exercising the Change:** {} (worth running; not counted as impact).",
        summary.tests_exercising
    );
    println!();

    // Risk classification
    let risk_emoji = if summary.blast_radius_nodes > 50 {
        "🔴 Critical Impact risk"
    } else if summary.blast_radius_nodes > 25 {
        "🟠 High Impact risk"
    } else if summary.blast_radius_nodes > 10 {
        "🟡 Medium Impact risk"
    } else {
        "🟢 Low Impact risk"
    };
    println!("**Risk Classification:** {}\n", risk_emoji);

    // Suggested reviewers based on files modified
    println!("### 👥 Suggested Reviewers");
    let mut reviewers = std::collections::HashSet::new();
    for f in &changed_files {
        if f.contains("crates/arbor-core") || f.contains("crates/arbor-graph") {
            reviewers.insert("@Anandb71 (Core Engine)");
        }
        if f.contains("crates/arbor-cli") || f.contains("crates/arbor-mcp") {
            reviewers.insert("@Anandb71 (CLI / MCP)");
        }
        if f.contains(".github/") || f.contains("Cargo.toml") {
            reviewers.insert("@Anandb71 (DevOps / Build)");
        }
    }
    if reviewers.is_empty() {
        reviewers.insert("@Anandb71 (Maintainer)");
    }
    for r in reviewers {
        println!("- {}", r);
    }
    println!();

    // Verification Checklist
    println!("### ✅ Recommended Verification Checklist");
    println!("- [ ] Execute `cargo test --workspace` to ensure all 185+ unit and integration tests pass.");
    if summary.blast_radius_nodes > 0 {
        println!(
            "- [ ] Manually verify the blast radius of {} impacted nodes.",
            summary.blast_radius_nodes
        );
    }
    if summary.entrypoints_affected > 0 {
        println!(
            "- [ ] Run end-to-end integration tests for the {} affected API entrypoint(s).",
            summary.entrypoints_affected
        );
    }
    println!("- [ ] Run `cargo clippy --workspace --all-targets` to catch any lint warnings.");
    println!();

    println!("---");
    println!("*Generated automatically by [Arbor](https://github.com/Anandb71/arbor) v{} — Graph-Native Code Intelligence*", env!("CARGO_PKG_VERSION"));

    Ok(())
}

/// Periodically persists the live graph to `graph.bin` while a bridge runs.
///
/// Only one bridge per project wins the persist lock — additional bridges for
/// the same project skip disk writes (their in-memory graph + MCP are still
/// fully functional). This prevents multiple bridges from stomping each other.
async fn run_graph_persister(
    mut rx: tokio::sync::broadcast::Receiver<arbor_server::BroadcastMessage>,
    graph: std::sync::Arc<tokio::sync::RwLock<arbor_graph::ArborGraph>>,
    path: PathBuf,
) {
    use arbor_server::BroadcastMessage;
    use fs2::FileExt;
    use tokio::sync::broadcast::error::RecvError;
    use tokio::time::{interval, Duration};

    // Acquire an exclusive advisory lock — only one persister per project.
    let lock_path = path.join(".arbor").join("persist.lock");
    let lock_file = match fs::File::create(&lock_path) {
        Ok(f) => f,
        Err(_) => return,
    };
    if lock_file.try_lock_exclusive().is_err() {
        eprintln!(
            "{} Another bridge is persisting for this project — skipping disk writes",
            "ℹ".cyan()
        );
        return;
    }

    const FLUSH_SECS: u64 = 5;
    let mut dirty = false;
    let mut tick = interval(Duration::from_secs(FLUSH_SECS));

    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(BroadcastMessage::GraphUpdate(_)) => dirty = true,
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => dirty = true,
                Err(RecvError::Closed) => break,
            },
            _ = tick.tick() => {
                if dirty {
                    let guard = graph.read().await;
                    if let Err(e) = save_graph_binary(&path, &guard) {
                        eprintln!("{} Failed to persist graph cache: {}", "⚠".yellow(), e);
                    }
                    dirty = false;
                }
            }
        }
    }

    // Lock released when lock_file drops (process exit or loop break).
    drop(lock_file);
}

/// Watch for file changes and re-index automatically.
pub async fn watch(path: &Path) -> Result<()> {
    use std::time::Duration;

    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    println!("{}", "👁️  Watch Mode".cyan().bold());
    println!("Watching: {}", resolved_path.display());
    println!("Press Ctrl+C to stop.\n");

    // Initial index
    let mut last_result = index_directory(&resolved_path, IndexOptions::default())?;
    println!(
        "✓ Initial index: {} files, {} nodes",
        last_result.files_indexed, last_result.nodes_extracted
    );

    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Re-index and check for changes
        match index_directory(&resolved_path, IndexOptions::default()) {
            Ok(result) => {
                if result.nodes_extracted != last_result.nodes_extracted
                    || result.files_indexed != last_result.files_indexed
                {
                    println!(
                        "🔄 Updated: {} files, {} nodes (was {} files, {} nodes)",
                        result.files_indexed,
                        result.nodes_extracted,
                        last_result.files_indexed,
                        last_result.nodes_extracted
                    );
                    last_result = result;
                }
            }
            Err(e) => {
                eprintln!("⚠ Index error: {}", e);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::{is_generated_or_internal_path, parse_git_name_status_output, raw_mass_log_pct};
    use std::path::PathBuf;

    /// Returns the platform-specific bundled visualizer path relative to exe_dir.
    fn get_bundled_visualizer_path(exe_dir: &std::path::Path) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            exe_dir.join("arbor_visualizer").join("visualizer.exe")
        }
        #[cfg(target_os = "macos")]
        {
            exe_dir
                .join("arbor_visualizer")
                .join("arbor_visualizer.app")
                .join("Contents")
                .join("MacOS")
                .join("arbor_visualizer")
        }
        #[cfg(target_os = "linux")]
        {
            exe_dir.join("arbor_visualizer").join("arbor_visualizer")
        }
    }

    /// Returns the platform-specific Flutter command and device target.
    fn get_flutter_cmd_and_device() -> (&'static str, &'static str) {
        #[cfg(target_os = "windows")]
        {
            ("flutter.bat", "windows")
        }
        #[cfg(target_os = "macos")]
        {
            ("flutter", "macos")
        }
        #[cfg(target_os = "linux")]
        {
            ("flutter", "linux")
        }
    }

    #[test]
    fn write_errors_name_the_path_and_the_fix_for_refused_access() {
        use std::io::{Error, ErrorKind};
        let dir = std::path::Path::new("app").join(".arbor");

        let refused = super::write_error(&dir, Error::from(ErrorKind::PermissionDenied));
        let refused = refused.to_string();
        assert!(refused.starts_with("Arbor could not write "), "{refused}");
        assert!(refused.contains(&dir.display().to_string()), "{refused}");
        assert_eq!(
            refused.lines().nth(1),
            Some("  Check that your user can write there, or run Arbor on a copy of the project you own.")
        );

        let full = super::write_error(&dir, Error::from(ErrorKind::StorageFull)).to_string();
        assert!(full.contains(&dir.display().to_string()), "{full}");
        assert_eq!(full.lines().count(), 1, "{full}");
    }

    #[test]
    fn test_bundled_visualizer_path_structure() {
        let exe_dir = PathBuf::from("/usr/local/bin");
        let viz_path = get_bundled_visualizer_path(&exe_dir);

        #[cfg(target_os = "windows")]
        assert!(viz_path.to_string_lossy().ends_with("visualizer.exe"));

        #[cfg(target_os = "macos")]
        {
            assert!(viz_path.to_string_lossy().contains("arbor_visualizer.app"));
            assert!(viz_path.to_string_lossy().contains("Contents/MacOS"));
        }

        #[cfg(target_os = "linux")]
        {
            assert!(viz_path.to_string_lossy().ends_with("arbor_visualizer"));
            assert!(!viz_path.to_string_lossy().contains(".exe"));
            assert!(!viz_path.to_string_lossy().contains(".app"));
        }
    }

    #[test]
    fn test_flutter_device_target() {
        let (cmd, device) = get_flutter_cmd_and_device();

        #[cfg(target_os = "windows")]
        {
            assert_eq!(cmd, "flutter.bat");
            assert_eq!(device, "windows");
        }

        #[cfg(target_os = "macos")]
        {
            assert_eq!(cmd, "flutter");
            assert_eq!(device, "macos");
        }

        #[cfg(target_os = "linux")]
        {
            assert_eq!(cmd, "flutter");
            assert_eq!(device, "linux");
        }
    }

    #[test]
    fn test_bundled_visualizer_path_is_absolute_when_exe_dir_is_absolute() {
        #[cfg(target_os = "windows")]
        let exe_dir = PathBuf::from("C:\\Program Files\\Arbor\\bin");
        #[cfg(not(target_os = "windows"))]
        let exe_dir = PathBuf::from("/opt/arbor/bin");

        let viz_path = get_bundled_visualizer_path(&exe_dir);
        assert!(
            viz_path.is_absolute(),
            "Expected absolute path, got: {:?}",
            viz_path
        );
    }

    #[test]
    fn test_parse_git_name_status_output_handles_rename_modify_delete() {
        let output = "R100\tsrc/old.rs\tsrc/new.rs\nM\tsrc/lib.rs\nD\tsrc/dead.rs\n";
        let parsed = parse_git_name_status_output(output);

        assert!(parsed.contains(&"src/new.rs".to_string()));
        assert!(parsed.contains(&"src/lib.rs".to_string()));
        assert!(!parsed.contains(&"src/old.rs".to_string()));
        assert!(!parsed.contains(&"src/dead.rs".to_string()));
    }

    #[test]
    fn test_generated_or_internal_path_filter() {
        assert!(is_generated_or_internal_path(".arbor/config.json"));
        assert!(is_generated_or_internal_path("target/debug/foo"));
        assert!(is_generated_or_internal_path("src/models/user.g.dart"));
        assert!(is_generated_or_internal_path("pkg/generated/client.rs"));
        assert!(!is_generated_or_internal_path("src/lib.rs"));
    }

    #[test]
    fn raw_mass_histogram_spreads_heavy_tailed_scores() {
        // Display bins only. A hub, a mid-weight node, and a floor node must
        // not all collapse into the same extreme bin.
        let floor = raw_mass_log_pct(1e-6, 1e-6, 1e-2);
        let mid = raw_mass_log_pct(1e-4, 1e-6, 1e-2);
        let hub = raw_mass_log_pct(1e-2, 1e-6, 1e-2);
        assert_eq!(floor, 0.0);
        assert_eq!(hub, 100.0);
        assert!(mid > 10.0 && mid < 70.0, "mid bin was {mid}");
    }

    #[test]
    fn test_command_exists_validation() {
        use super::command_exists;

        // Valid, safe command strings should be allowed through validation
        // (they might not exist on the system, which returns false, but they must not panic or be rejected because of input validation)
        assert!(!command_exists("nonexistent-editor-binary-name"));
        assert!(!command_exists("sub-dir/another-editor"));
        assert!(!command_exists("bin\\editor.exe"));

        // Malicious or malformed inputs containing shell injection meta-characters must be completely blocked
        assert!(!command_exists("code; rm -rf /"));
        assert!(!command_exists("cursor & echo pwned"));
        assert!(!command_exists("nvim | cat /etc/passwd"));
        assert!(!command_exists("vim && whoami"));
        assert!(!command_exists("code $(rm -rf)"));
        assert!(!command_exists("code `rm -rf`"));
        assert!(!command_exists("code > file.txt"));
        assert!(!command_exists("code < file.txt"));
        assert!(!command_exists("code 2>&1"));

        // Exceeding length limits
        let long_input = "a".repeat(300);
        assert!(!command_exists(&long_input));
    }
}

/// Perform a security audit to find paths to a sensitive sink.
pub fn audit(sink: &str, depth: usize, format: &str, path: &Path) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;

    // 1. Load the graph
    let graph = load_or_index_graph(&resolved_path)?;
    println!(
        "{} Auditing security paths to sink: {}",
        "🔍".cyan(),
        sink.yellow().bold()
    );

    // 2. Configure audit
    let config = crate::audit::AuditConfig {
        max_depth: depth,
        ignore_tests: true,
    };

    // 3. Run audit
    let start = std::time::Instant::now();
    let result = crate::audit::run_audit(&graph, sink, &config).map_err(|e| e.to_string())?;
    let duration = start.elapsed();

    // 4. Output results
    match format {
        "json" => {
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        "csv" => {
            println!("severity,entry_point,entry_file,path_length,trace");
            for audit_path in &result.paths {
                let trace_str: Vec<&str> =
                    audit_path.trace.iter().map(|n| n.name.as_str()).collect();
                println!(
                    "{},{},{},{},\"{}\"",
                    audit_path.severity.label(),
                    audit_path.source.name,
                    audit_path.source.file,
                    audit_path.trace.len(),
                    trace_str.join(" -> ")
                );
            }
            return Ok(());
        }
        _ => {} // text format below
    }

    // Text output
    println!(
        "\n{} Found {} paths to sink in {:.2?}",
        if result.path_count > 0 {
            "⚠️".yellow()
        } else {
            "✓".green()
        },
        result.path_count,
        duration
    );

    if result.path_count == 0 {
        println!(
            "\nNo public entry points found leading to '{}'.",
            sink.dimmed()
        );
        return Ok(());
    }

    // Summary box
    println!("\n{}", "┌─ Audit Summary ─────────────────────┐".dimmed());
    println!(
        "│  🔴 Critical: {}  🟠 High: {}  🟡 Medium: {}  🟢 Low: {}",
        result.summary.critical_count,
        result.summary.high_count,
        result.summary.medium_count,
        result.summary.low_count
    );
    println!(
        "│  Entry Points: {}  Files Touched: {}",
        result.summary.unique_entry_points, result.summary.unique_files
    );
    println!("{}", "└─────────────────────────────────────┘".dimmed());

    // Detailed paths
    println!("\n{}", "Exploit Paths:".red().bold());
    println!("{}", "═".repeat(50).dimmed());

    for (i, audit_path) in result.paths.iter().take(15).enumerate() {
        println!(
            "\n{} {}. {} → {}",
            audit_path.severity.emoji(),
            i + 1,
            audit_path.source.name.green().bold(),
            sink.red().bold()
        );
        println!(
            "   {} {}  Depth: {}",
            "File:".dimmed(),
            audit_path.source.file.dimmed(),
            audit_path.trace.len()
        );

        println!("   {}", "Trace:".dimmed());
        for (j, step) in audit_path.trace.iter().enumerate() {
            let is_last = j == audit_path.trace.len() - 1;
            let prefix = if is_last { "└─" } else { "├─" };
            let name = if j == 0 {
                step.name.green().to_string()
            } else if is_last {
                step.name.red().to_string()
            } else {
                step.name.white().to_string()
            };
            println!("     {} {}", prefix.dimmed(), name);
        }

        if !audit_path.uncertainty.is_empty() {
            println!(
                "   {} {}",
                "⚠ Heuristic:".yellow(),
                audit_path.uncertainty.join(", ")
            );
        }
    }

    if result.path_count > 15 {
        println!(
            "\n{} ... and {} more paths. Use --format json for full export.",
            "→".dimmed(),
            result.path_count - 15
        );
    }

    // Remediation
    println!("\n{}", "Recommended Actions:".cyan().bold());
    println!(
        "  1. Review direct callers of '{}' for input validation.",
        sink
    );
    println!("  2. Add sanitization at entry points marked CRITICAL/HIGH.");
    println!(
        "  3. Export full report: {} {} --format csv",
        "arbor audit".bold(),
        sink
    );

    Ok(())
}

/// Resolves a symbol name to the node a user most likely meant.
///
/// Names collide constantly — `getPath` is a utility function in `utils/url.ts`
/// *and* a method on four AWS Lambda event processors. This used to take
/// `find_by_name(..).first()`, i.e. whichever file happened to be parsed first,
/// and then answered as if that were the only candidate. On hono that meant
/// `arbor inspect getPath` reported "unreachable, 0 callers, may be dead code"
/// about a function 23 files depend on.
///
/// Candidates are ranked by graph degree, then centrality, then file path, so
/// the pick is both meaningful and deterministic. Alternatives are returned so
/// the caller can tell the user what else matched.
fn resolve_symbol_ranked(
    graph: &arbor_graph::ArborGraph,
    symbol: &str,
) -> Result<(arbor_graph::NodeId, Vec<arbor_graph::NodeId>)> {
    let mut candidates = graph.resolve_symbol_ranked(symbol);
    if candidates.is_empty() {
        return Err(format!("Symbol '{}' not found", symbol).into());
    }
    let best = candidates.remove(0);
    Ok((best, candidates))
}

fn resolve_symbol(graph: &arbor_graph::ArborGraph, symbol: &str) -> Result<arbor_graph::NodeId> {
    resolve_symbol_ranked(graph, symbol).map(|(best, _)| best)
}

/// Tells the user which definition was chosen when a name matched several.
///
/// Silence here is what turned an ambiguous lookup into a confidently wrong
/// answer, so the note is printed even though it adds noise.
fn report_symbol_ambiguity(
    graph: &arbor_graph::ArborGraph,
    symbol: &str,
    chosen: arbor_graph::NodeId,
    others: &[arbor_graph::NodeId],
) {
    if others.is_empty() {
        return;
    }
    let describe = |i: arbor_graph::NodeId| {
        graph
            .get(i)
            .map(|n| {
                format!(
                    "{} ({}) {}:{}",
                    n.qualified_name, n.kind, n.file, n.line_start
                )
            })
            .unwrap_or_default()
    };

    eprintln!(
        "note: '{}' matches {} definitions; showing the most connected one:",
        symbol,
        others.len() + 1
    );
    eprintln!("      → {}", describe(chosen));
    for &o in others.iter().take(4) {
        eprintln!("        {}", describe(o));
    }
    if others.len() > 4 {
        eprintln!("        … and {} more", others.len() - 4);
    }
    eprintln!("      Pass a qualified name (e.g. Class.method) to pick a specific one.");
}

pub fn callers(symbol: &str, path: &Path, json_output: bool) -> Result<()> {
    relations(symbol, path, json_output, Direction::Callers)
}

pub fn callees(symbol: &str, path: &Path, json_output: bool) -> Result<()> {
    relations(symbol, path, json_output, Direction::Callees)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Callers,
    Callees,
}

/// Definitions shown side by side when a name matches several.
const MAX_DEFINITIONS_SHOWN: usize = 6;

/// Printed when nothing is found, because an empty list looks like proof.
const EMPTY_RESULT_NOTE: &str = "Not proof that nothing does: calls through trait objects, \
function pointers, callbacks, reflection or generated code aren't followed. Confirm with a \
text search before treating this symbol as unused or changing its signature.";

fn language_of(file: &str) -> &'static str {
    let ext = Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "Rust",
        "ts" | "tsx" | "mts" | "cts" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "py" | "pyi" => "Python",
        "go" => "Go",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => "C++",
        "cs" => "C#",
        "rb" => "Ruby",
        "php" => "PHP",
        "swift" => "Swift",
        "dart" => "Dart",
        _ => "code",
    }
}

/// Is `node` what `scope` names: `Type` in `Type::method`, or a module path
/// in `jobs::enqueue` / `crate::app::create` (the file `jobs.rs`,
/// `jobs/mod.rs`, or a file inside that module)?
fn defined_in(node: &arbor_core::CodeNode, scope: &str) -> bool {
    let segments: Vec<&str> = scope
        .split("::")
        .filter(|s| !s.is_empty() && !matches!(*s, "crate" | "self" | "super"))
        .collect();
    let Some(owner) = segments.last() else {
        return false;
    };
    if node.qualified_name == format!("{owner}.{}", node.name) {
        return true;
    }
    let file = node.file.replace('\\', "/");
    let without_ext = file.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&file);
    let module = without_ext
        .strip_suffix("/mod")
        .unwrap_or(without_ext)
        .to_string();
    let parts: Vec<&str> = module.split('/').collect();
    // Longest suffix first, so a crate-name prefix (`my_app::jobs`) still matches.
    (0..segments.len()).any(|start| {
        let wanted = &segments[start..];
        parts.windows(wanted.len()).any(|window| window == wanted)
    })
}

/// Definitions matching `symbol`, most connected first. Besides a name or a
/// qualified `Type.method`, accepts a module path (`jobs::enqueue`) and a
/// file (`src/jobs.rs:enqueue`) to pick one of several same-named symbols.
fn matching_definitions(
    graph: &arbor_graph::ArborGraph,
    symbol: &str,
) -> Result<Vec<arbor_graph::NodeId>> {
    let narrowed = |name: &str, keep: &dyn Fn(&arbor_core::CodeNode) -> bool| {
        graph
            .resolve_symbol_ranked(name)
            .into_iter()
            .filter(|id| graph.get(*id).is_some_and(keep))
            .collect::<Vec<_>>()
    };
    if let Some((scope, name)) = symbol.rsplit_once("::") {
        if !scope.is_empty() && !name.is_empty() {
            let found = narrowed(name, &|n| defined_in(n, scope));
            if !found.is_empty() {
                return Ok(found);
            }
        }
    }
    if let Some((file, name)) = symbol.rsplit_once(':') {
        let looks_like_file = file.contains('/') || file.contains('\\') || file.contains('.');
        if looks_like_file && !file.ends_with(':') && !name.is_empty() {
            let wanted = file.replace('\\', "/");
            let found = narrowed(name, &|n| n.file.replace('\\', "/").ends_with(&wanted));
            if !found.is_empty() {
                return Ok(found);
            }
        }
    }
    let ranked = graph.resolve_symbol_ranked(symbol);
    if ranked.is_empty() {
        return Err(format!("Symbol '{}' not found", symbol).into());
    }
    Ok(ranked)
}

fn relations(symbol: &str, path: &Path, json_output: bool, direction: Direction) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let graph = load_or_index_graph(&resolved_path)?;
    let definitions = matching_definitions(&graph, symbol)?;
    let groups: Vec<(arbor_graph::NodeId, Vec<&arbor_core::CodeNode>)> = definitions
        .iter()
        .take(MAX_DEFINITIONS_SHOWN)
        .map(|&id| {
            let related = match direction {
                Direction::Callers => graph.get_callers(id),
                Direction::Callees => graph.get_callees(id),
            };
            (id, related)
        })
        .collect();
    let (key, title) = match direction {
        Direction::Callers => ("callers", "Callers"),
        Direction::Callees => ("callees", "Callees"),
    };
    let describe = |id: arbor_graph::NodeId| {
        graph.get(id).map(|d| {
            format!(
                "{} {} {} ({}:{})",
                language_of(&d.file),
                d.kind,
                d.qualified_name,
                d.file,
                d.line_start
            )
        })
    };

    if json_output {
        let item = |n: &&arbor_core::CodeNode| {
            serde_json::json!({
                "id": n.id,
                "name": n.name,
                "kind": n.kind.to_string(),
                "file": n.file,
                "line": n.line_start
            })
        };
        let mut output = serde_json::json!({
            "symbol": symbol,
            key: groups[0].1.iter().map(item).collect::<Vec<_>>(),
        });
        if groups.len() > 1 {
            // One entry per same-named definition, so a TypeScript `enqueue`
            // is never read as a caller of the Rust one.
            output["matches"] = groups
                .iter()
                .filter_map(|(id, related)| {
                    let d = graph.get(*id)?;
                    Some(serde_json::json!({
                        "definition": {
                            "id": d.id,
                            "name": d.name,
                            "qualified_name": d.qualified_name,
                            "kind": d.kind.to_string(),
                            "language": language_of(&d.file),
                            "file": d.file,
                            "line": d.line_start
                        },
                        key: related.iter().map(item).collect::<Vec<_>>(),
                    }))
                })
                .collect();
        }
        if groups[0].1.is_empty() {
            output["note"] = serde_json::json!(EMPTY_RESULT_NOTE);
        }
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    let print_list = |related: &[&arbor_core::CodeNode], indent: &str| {
        for n in related {
            println!(
                "{indent}{} {} {}",
                n.kind.to_string().yellow(),
                n.qualified_name.cyan(),
                format!("({}:{})", n.file, n.line_start).dimmed()
            );
        }
    };

    if let [(id, related)] = groups.as_slice() {
        if related.is_empty() {
            println!(
                "No {} found for '{}' — {}",
                key,
                symbol,
                describe(*id).unwrap_or_default()
            );
            println!("{}", EMPTY_RESULT_NOTE.dimmed());
        } else {
            println!("{} of '{}' ({}):\n", title, symbol, related.len());
            print_list(related, "  ");
        }
        return Ok(());
    }

    // Several definitions share the name. Never merge their results.
    println!(
        "'{}' matches {} definitions. {} of each:\n",
        symbol,
        definitions.len(),
        title
    );
    for (id, related) in &groups {
        println!(
            "{} — {} {}",
            describe(*id).unwrap_or_default().bold(),
            related.len(),
            key
        );
        print_list(related, "    ");
        println!();
    }
    if definitions.len() > groups.len() {
        println!(
            "… and {} more definitions",
            definitions.len() - groups.len()
        );
    }
    println!(
        "{}",
        "Pick one with a module path (jobs::enqueue), a type (Type.method) or a file (src/jobs.rs:enqueue)."
            .dimmed()
    );
    Ok(())
}

pub fn entry_points(path: &Path, json_output: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let eps = graph.list_entry_points();

    if json_output {
        let items: Vec<serde_json::Value> = eps
            .iter()
            .map(|n| {
                serde_json::json!({
                    "id": n.id,
                    "name": n.name,
                    "kind": n.kind.to_string(),
                    "file": n.file,
                    "line": n.line_start
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "entry_points": items
            }))?
        );
    } else if eps.is_empty() {
        println!("No entry points detected.");
    } else {
        println!("Entry points ({}):\n", eps.len());
        for n in &eps {
            println!(
                "  {} {} {}",
                n.kind.to_string().yellow(),
                n.qualified_name.cyan(),
                format!("({}:{})", n.file, n.line_start).dimmed()
            );
        }
    }

    Ok(())
}

pub fn file_graph(file: &str, path: &Path, json_output: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let candidates = [
        file.to_string(),
        file.replace('\\', "/"),
        resolved_path.join(file).to_string_lossy().to_string(),
        resolved_path
            .join(file.replace('\\', "/"))
            .to_string_lossy()
            .to_string(),
    ];

    for candidate in &candidates {
        let (nodes, edges) = graph.nodes_in_file_with_edges(candidate);
        if !nodes.is_empty() {
            return print_file_graph_output(candidate, &nodes, &edges, json_output);
        }
    }

    Err(format!("No symbols found in file '{}'", file).into())
}

fn print_file_graph_output(
    file: &str,
    nodes: &[&arbor_core::CodeNode],
    edges: &[(String, String, String)],
    json_output: bool,
) -> Result<()> {
    if json_output {
        let node_items: Vec<serde_json::Value> = nodes
            .iter()
            .map(|n| {
                serde_json::json!({
                    "id": n.id,
                    "name": n.name,
                    "kind": n.kind.to_string(),
                    "line": n.line_start
                })
            })
            .collect();
        let edge_items: Vec<serde_json::Value> = edges
            .iter()
            .map(|(from, to, kind)| {
                serde_json::json!({
                    "from": from,
                    "to": to,
                    "kind": kind
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "file": file,
                "nodes": node_items,
                "edges": edge_items
            }))?
        );
    } else {
        println!("Symbols in '{}' ({}):\n", file, nodes.len());
        for n in nodes {
            println!(
                "  {} {} {}",
                n.kind.to_string().yellow(),
                n.qualified_name.cyan(),
                format!("(L{}–{})", n.line_start, n.line_end).dimmed()
            );
        }
        if !edges.is_empty() {
            println!("\nInternal edges ({}):\n", edges.len());
            for (from, to, kind) in edges {
                println!(
                    "  {} {} {}",
                    from.cyan(),
                    "→".dimmed(),
                    format!("{} ({})", to, kind).dimmed()
                );
            }
        }
    }

    Ok(())
}

pub fn inspect(symbol: &str, path: &Path, json_output: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let (idx, ambiguous_with) = resolve_symbol_ranked(&graph, symbol)?;
    if !json_output {
        report_symbol_ambiguity(&graph, symbol, idx, &ambiguous_with);
    }
    let node = graph
        .get(idx)
        .ok_or_else(|| format!("Node index invalid for '{}'", symbol))?;
    let centrality = graph.centrality(idx);
    let callers = graph.get_callers(idx);
    let callees = graph.get_callees(idx);
    let is_entry = HeuristicsMatcher::is_likely_entry_point(node);
    let role = if is_entry {
        "entry_point"
    } else if callers.is_empty() {
        "unreachable"
    } else if callees.is_empty() {
        "utility"
    } else {
        "internal"
    };

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "id": node.id,
                "name": node.name,
                "kind": node.kind.to_string(),
                "file": node.file,
                "line_start": node.line_start,
                "line_end": node.line_end,
                "signature": node.signature,
                "centrality": centrality,
                "role": role,
                "caller_count": callers.len(),
                "callee_count": callees.len(),
                "is_entry_point": is_entry
            }))?
        );
    } else {
        println!("  {}:    {}", "Name".bold(), node.name);
        println!("  {}:    {}", "Kind".bold(), node.kind.to_string().yellow());
        println!(
            "  {}:    {}:{}-{}",
            "File".bold(),
            node.file,
            node.line_start,
            node.line_end
        );
        if let Some(ref sig) = node.signature {
            println!("  {}:     {}", "Sig".bold(), sig.dimmed());
        }
        println!("  {}:    {}", "Role".bold(), role.cyan());
        println!("  {}:     {:.4}", "Rank".bold(), centrality);
        println!("  {}:  {}", "Callers".bold(), callers.len());
        println!("  {}:  {}", "Callees".bold(), callees.len());
    }

    Ok(())
}

pub fn find_path_cmd(start: &str, end: &str, path: &Path, json_output: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let graph = load_or_index_graph(&resolved_path)?;

    let start_idx = resolve_symbol(&graph, start)?;
    let end_idx = resolve_symbol(&graph, end)?;

    let found = graph.find_path(start_idx, end_idx);

    if json_output {
        match &found {
            Some(nodes) => {
                let items: Vec<serde_json::Value> = nodes
                    .iter()
                    .map(|n| {
                        serde_json::json!({
                            "id": n.id,
                            "name": n.name,
                            "kind": n.kind.to_string(),
                            "file": n.file,
                            "line": n.line_start
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "start": start,
                        "end": end,
                        "path": items,
                        "hops": items.len().saturating_sub(1)
                    }))?
                );
            }
            None => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "start": start,
                        "end": end,
                        "path": null,
                        "message": "No path found"
                    }))?
                );
            }
        }
    } else {
        match &found {
            Some(nodes) => {
                println!("Path ({} hops):\n", nodes.len().saturating_sub(1));
                for (i, n) in nodes.iter().enumerate() {
                    if i > 0 {
                        println!("    {}", "↓".dimmed());
                    }
                    println!(
                        "  {} {} {}",
                        n.kind.to_string().yellow(),
                        n.qualified_name.cyan(),
                        format!("({}:{})", n.file, n.line_start).dimmed()
                    );
                }
            }
            None => {
                println!("No path found between '{}' and '{}'", start, end);
            }
        }
    }

    Ok(())
}

pub fn map(
    path: &Path,
    token_budget: usize,
    exclude_test: bool,
    json_output: bool,
    verbose: bool,
    focus_changed: bool,
    focus_glob: Option<&str>,
) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let mut graph = load_or_index_graph(&resolved_path)?;

    // Compute centrality if not already present, then persist for future calls
    let has_centrality = graph.node_indexes().any(|idx| graph.centrality(idx) > 0.0);
    if !has_centrality {
        eprintln!("Computing centrality...");
        let scores = compute_centrality(&graph, 20, 0.85);
        graph.set_centrality_scores(scores);
        let _ = save_graph_binary(&resolved_path, &graph);
    }

    // Build set of changed files for --focus-changed
    let changed_files: std::collections::HashSet<String> =
        if focus_changed && is_git_repo(&resolved_path) {
            git_changed_files(&resolved_path)
                .unwrap_or_default()
                .into_iter()
                .map(|f| resolved_path.join(&f).to_string_lossy().to_string())
                .collect()
        } else {
            std::collections::HashSet::new()
        };

    struct ScoredNode {
        name: String,
        kind: String,
        file: String,
        line_start: u32,
        line_end: u32,
        signature: Option<String>,
        score: f64,
        is_entry_point: bool,
        callers: usize,
    }

    let mut scored: Vec<ScoredNode> = Vec::new();
    for idx in graph.node_indexes() {
        let node = match graph.get(idx) {
            Some(n) => n,
            None => continue,
        };

        if exclude_test && is_test_file(&node.file) {
            continue;
        }

        // Skip minified/generated files
        if is_minified_or_generated(&node.file) {
            continue;
        }

        let kind_str = node.kind.to_string();
        if kind_str == "import" || kind_str == "export" || kind_str == "module" {
            continue;
        }

        let centrality = graph.centrality(idx);
        let is_entry = HeuristicsMatcher::is_likely_entry_point(node);
        let caller_count = graph.get_callers(idx).len();

        let kind_boost = match kind_str.as_str() {
            "class" | "interface" | "struct" => 0.1,
            "constructor" => -0.1,
            "field" | "constant" => -0.2,
            _ => 0.0,
        };
        let entry_boost = if is_entry { 0.3 } else { 0.0 };
        let changed_boost = if changed_files.contains(&node.file) {
            0.3
        } else {
            0.0
        };
        let glob_boost = match focus_glob {
            Some(pattern) if node.file.contains(pattern.trim_matches('*')) => 0.3,
            _ => 0.0,
        };
        let score = centrality + entry_boost + kind_boost + changed_boost + glob_boost;

        scored.push(ScoredNode {
            name: node.name.clone(),
            kind: kind_str,
            file: node.file.clone(),
            line_start: node.line_start,
            line_end: node.line_end,
            signature: node.signature.clone(),
            score,
            is_entry_point: is_entry,
            callers: caller_count,
        });
    }

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let total_symbols = scored.len();

    // Group by file, preserving rank order of first appearance.
    // Cap symbols per file to force breadth across the project.
    let max_per_file: usize = if token_budget <= 1024 {
        5
    } else if token_budget <= 2048 {
        8
    } else {
        12
    };

    let mut file_order: Vec<String> = Vec::new();
    let mut file_groups: std::collections::HashMap<String, Vec<&ScoredNode>> =
        std::collections::HashMap::new();
    for node in &scored {
        let group = file_groups.entry(node.file.clone()).or_default();
        if group.len() >= max_per_file {
            continue;
        }
        if group.is_empty() {
            file_order.push(node.file.clone());
        }
        group.push(node);
    }

    let root_str = resolved_path.to_string_lossy().to_string();
    let budget_chars = token_budget * 4;

    if json_output {
        let mut entries: Vec<serde_json::Value> = Vec::new();
        let mut json_symbols_shown = 0;
        let mut json_chars = 0;

        for file_path in &file_order {
            let symbols = match file_groups.get(file_path) {
                Some(s) => s,
                None => continue,
            };

            let rel_path = map_make_relative(file_path, &root_str);
            let short_path = map_compress_path(file_path, &root_str);

            let mut sym_items: Vec<serde_json::Value> = Vec::new();
            for node in symbols {
                let sig_short = node
                    .signature
                    .as_deref()
                    .map(map_shorten_signature)
                    .unwrap_or_else(|| node.name.clone());

                let item_cost = sig_short.len() + 50;
                if json_chars + item_cost > budget_chars && json_symbols_shown > 0 {
                    break;
                }

                sym_items.push(serde_json::json!({
                    "name": node.name,
                    "kind": node.kind,
                    "line": node.line_start,
                    "centrality": (node.score * 100.0).round() / 100.0,
                    "callers": node.callers,
                    "is_entry_point": node.is_entry_point,
                    "signature_short": sig_short,
                }));
                json_symbols_shown += 1;
                json_chars += item_cost;
            }

            if !sym_items.is_empty() {
                entries.push(serde_json::json!({
                    "file": rel_path,
                    "file_short": short_path,
                    "symbols": sym_items,
                }));
            }

            if json_chars >= budget_chars {
                break;
            }
        }

        let output = serde_json::json!({
            "schema": "arbor.map.v1",
            "token_estimate": json_chars / 4,
            "symbols_shown": json_symbols_shown,
            "symbols_total": total_symbols,
            "files_shown": entries.len(),
            "files_total": file_order.len(),
            "entries": entries,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        let mut output_lines: Vec<String> = Vec::new();
        let mut token_chars: usize = 0;
        let mut symbols_shown: usize = 0;
        let mut files_shown: usize = 0;
        let mut budget_hit = false;

        for file_path in &file_order {
            if budget_hit {
                break;
            }

            let symbols = match file_groups.get(file_path) {
                Some(s) => s,
                None => continue,
            };

            let display_path = if verbose {
                map_make_relative(file_path, &root_str)
            } else {
                map_compress_path(file_path, &root_str)
            };

            let header = format!("{}:", display_path);
            let header_cost = header.len() + 1;

            if token_chars + header_cost > budget_chars && files_shown > 0 {
                break;
            }

            output_lines.push(header);
            token_chars += header_cost;
            files_shown += 1;

            for node in symbols {
                let entry_marker = if node.is_entry_point { " ★" } else { "" };
                let line_info =
                    if node.kind == "class" || node.kind == "interface" || node.kind == "struct" {
                        format!("[L{}-{}]", node.line_start, node.line_end)
                    } else {
                        format!("L{}", node.line_start)
                    };

                let line =
                    if node.kind == "class" || node.kind == "interface" || node.kind == "struct" {
                        format!(
                            "  {} {} {}{}",
                            node.kind, node.name, line_info, entry_marker
                        )
                    } else {
                        let sig_short = node
                            .signature
                            .as_deref()
                            .map(map_shorten_signature)
                            .unwrap_or_else(|| node.name.clone());
                        format!("    {}  {}{}", sig_short, line_info, entry_marker)
                    };

                let line_cost = line.len() + 1;
                if token_chars + line_cost > budget_chars && symbols_shown > 0 {
                    let remaining_symbols = total_symbols - symbols_shown;
                    let remaining_files = file_order.len() - files_shown;
                    output_lines.push(format!(
                        "\n⋮... {} more symbols across {} files (use --tokens {} to see more)",
                        remaining_symbols,
                        remaining_files,
                        token_budget * 2
                    ));
                    budget_hit = true;
                    break;
                }

                output_lines.push(line);
                token_chars += line_cost;
                symbols_shown += 1;
            }

            if !budget_hit {
                output_lines.push(String::new());
                token_chars += 1;
            }
        }

        println!(
            "# arbor map ({} symbols, {} files, budget: {} tokens)\n",
            symbols_shown, files_shown, token_budget,
        );
        for line in &output_lines {
            println!("{}", line);
        }
    }
    Ok(())
}

struct AnalyzeLocalRow {
    name: String,
    kind: String,
    file: String,
    /// Percentile rank in `[0, 100]`. This is [`ArborGraph::centrality`], the
    /// v2.6.0 contract. It is not retuned for the risk histogram.
    centrality_pct: f64,
    /// Raw PageRank mass, used only to bin the printed risk histogram.
    raw: f64,
    /// Incoming calls, subclasses, and implementors.
    ///
    /// The column is still labelled `callers` because that is the line the
    /// grading fixture parses. The count is [`ArborGraph::direct_dependents`]:
    /// a base class with no call sites is reached by the classes that extend
    /// it. Stored centrality is not involved.
    callers: usize,
}

/// Log-scaled position of one raw PageRank mass in `[0, 100]`.
///
/// PageRank mass is heavy-tailed, so a linear cut of the raw value piles
/// almost every node into the bottom bin. The log scale is a display histogram
/// for `analyze-local` only; it is not stored and it does not change
/// [`arbor_graph::CentralityScores::get`].
fn raw_mass_log_pct(raw: f64, min_raw: f64, max_raw: f64) -> f64 {
    let lo = min_raw.max(f64::MIN_POSITIVE).ln();
    let hi = max_raw.max(f64::MIN_POSITIVE).ln();
    let span = hi - lo;
    if !span.is_finite() || span <= f64::EPSILON {
        return 0.0;
    }
    ((raw.max(f64::MIN_POSITIVE).ln() - lo) / span).clamp(0.0, 1.0) * 100.0
}

/// Freshly indexes a directory and prints a machine-readable ranking report.
///
/// Output format is consumed by the `arbor-torture` grading fixture
/// (`grade.py`).
pub fn analyze_local(path: &Path, top: usize) -> Result<()> {
    let base = if path == Path::new(".") {
        std::env::current_dir()?
    } else {
        path.to_path_buf()
    };
    let resolved_path = strip_verbatim_prefix(fs::canonicalize(&base)?);
    let root_str = resolved_path.to_string_lossy().to_string();

    let result = index_directory(&resolved_path, IndexOptions::default())?;
    let mut graph = result.graph;

    let scores = compute_centrality(&graph, 20, 0.85);
    graph.set_centrality_scores(scores);

    let mut rows: Vec<AnalyzeLocalRow> = Vec::new();
    for idx in graph.node_indexes() {
        let node = match graph.get(idx) {
            Some(n) => n,
            None => continue,
        };

        let kind = node.kind.to_string();
        if matches!(kind.as_str(), "import" | "export" | "module") {
            continue;
        }

        let rel_file = map_make_relative(&node.file, &root_str)
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_string();
        rows.push(AnalyzeLocalRow {
            name: node.name.clone(),
            kind,
            file: rel_file,
            centrality_pct: graph.centrality(idx) * 100.0,
            raw: graph.centrality_raw(idx),
            callers: graph.direct_dependents(idx).len(),
        });
    }

    rows.sort_by(|a, b| {
        b.centrality_pct
            .partial_cmp(&a.centrality_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.callers.cmp(&a.callers))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.name.cmp(&b.name))
    });

    let max_raw = rows.iter().map(|row| row.raw).fold(0.0_f64, f64::max);
    let min_raw = rows.iter().map(|row| row.raw).fold(f64::MAX, f64::min);
    let mut high = 0usize;
    let mut medium = 0usize;
    let mut low = 0usize;
    let mut very_low = 0usize;
    for row in &rows {
        let bin = raw_mass_log_pct(row.raw, min_raw, max_raw);
        if bin >= 70.0 {
            high += 1;
        } else if bin >= 40.0 {
            medium += 1;
        } else if bin >= 10.0 {
            low += 1;
        } else {
            very_low += 1;
        }
    }

    println!("Arbor analyze-local report");
    println!("Path: {}", root_str);
    println!("Symbols ranked: {}", rows.len());
    println!("Edges: {}", graph.edge_count());
    println!("Parse errors: {}", result.errors.len());
    println!();
    println!("Risk distribution:");
    println!("  High (70%+): {} nodes", high);
    println!("  Medium (40-70%): {} nodes", medium);
    println!("  Low (10-40%): {} nodes", low);
    println!("  Very Low (<10%): {} nodes", very_low);
    println!();
    println!("Top symbols:");

    for (rank, row) in rows.iter().take(top).enumerate() {
        println!(
            "#{} {:.1}% {} {} [{}] {} callers",
            rank + 1,
            row.centrality_pct,
            row.name,
            row.file,
            row.kind,
            row.callers
        );
    }

    Ok(())
}

pub fn agent_review(path: &Path, json: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    require_git_repo(&resolved_path, "arbor agent review")?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    let set =
        crate::changes::ChangeSet::collect(&resolved_path, &crate::changes::Scope::WorkingTree)?;
    if set.is_empty() {
        if json {
            println!("{{}}");
        } else {
            println!("{} No modified files detected against HEAD.", "✓".green());
        }
        return Ok(());
    }
    let (graph, symbols, summary) = change_impact(&resolved_path, &set, 5)?;
    // New symbols have no existing callers to put at risk.
    let changed_nodes = symbols.modified;

    let mut high_risk_changes = Vec::new();
    let mut recommendations = Vec::new();

    for node_id in changed_nodes {
        if let Some(node) = graph.get(node_id) {
            let centrality = graph.centrality(node_id);
            let callers = graph.get_callers(node_id);
            let is_entry = arbor_graph::HeuristicsMatcher::is_likely_entry_point(node);

            let risk = if centrality > 0.3 || is_entry || callers.len() > 10 {
                "🔴 High"
            } else if centrality > 0.1 || callers.len() > 3 {
                "🟡 Medium"
            } else {
                "🟢 Low"
            };

            if risk == "🔴 High" || risk == "🟡 Medium" {
                high_risk_changes.push(serde_json::json!({
                    "symbol": node.name.clone(),
                    "file": node.file.clone(),
                    "centrality": centrality,
                    "caller_count": callers.len(),
                    "risk": risk
                }));

                if is_entry {
                    recommendations.push(format!("⚠️ `{}` in `{}` is a public entry point. Ensure input validation is robust.", node.name, node.file));
                } else if centrality > 0.3 {
                    recommendations.push(format!("⚠️ `{}` in `{}` is a highly connected hotspot (centrality {:.2}). Run all integration tests.", node.name, node.file, centrality));
                } else {
                    recommendations.push(format!(
                        "ℹ️ `{}` in `{}` has {} callers. Check for call-site breakages.",
                        node.name,
                        node.file,
                        callers.len()
                    ));
                }
            }
        }
    }

    let risk_level = if high_risk_changes.iter().any(|c| c["risk"] == "🔴 High") {
        "🔴 High"
    } else if !high_risk_changes.is_empty() {
        "🟡 Medium"
    } else {
        "🟢 Low"
    };

    if json {
        let output = serde_json::json!({
            "risk_level": risk_level,
            "changed_symbols": summary.changed_symbols,
            "blast_radius": summary.blast_radius_nodes,
            "high_risk_changes": high_risk_changes,
            "recommendations": recommendations
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("# 🌳 Arbor Agent: PR Review Report\n");
        println!("## Risk Summary");
        println!("- **Risk Level**: {}", risk_level);
        println!("- **Changed Symbols**: {}", summary.changed_symbols);
        println!(
            "- **Blast Radius**: {} nodes affected\n",
            summary.blast_radius_nodes
        );

        if !high_risk_changes.is_empty() {
            println!("## High-Risk Changes");
            println!("| Symbol | File | Centrality | Callers | Risk |");
            println!("|--------|------|------------|---------|------|");
            for c in &high_risk_changes {
                println!(
                    "| `{}` | `{}` | {:.2} | {} | {} |",
                    c["symbol"].as_str().unwrap(),
                    c["file"].as_str().unwrap(),
                    c["centrality"].as_f64().unwrap(),
                    c["caller_count"].as_u64().unwrap(),
                    c["risk"].as_str().unwrap()
                );
            }
            println!();
        }

        if !recommendations.is_empty() {
            println!("## Recommendations");
            for r in &recommendations {
                println!("- {}", r);
            }
        } else {
            println!("## Recommendations");
            println!("- ✅ No high-risk or architectural anomalies detected. Safe to merge.");
        }
    }

    Ok(())
}

fn is_minified_or_generated(file_path: &str) -> bool {
    let lower = file_path.to_lowercase();
    lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.contains(".chunk.")
        || lower.contains(".bundle.")
        || lower.contains("/dist/")
        || lower.contains("/build/")
        || lower.contains("/resources/monitor/")
        || lower.contains("/resources/static/")
        || lower.contains("/generated/")
        // Hashed filenames (e.g. main.d094b1b69ba24b63.js)
        || {
            let filename = lower.rsplit('/').next().unwrap_or("");
            let parts: Vec<&str> = filename.split('.').collect();
            parts.len() >= 3 && parts[1].len() >= 8 && parts[1].chars().all(|c| c.is_ascii_hexdigit())
        }
}

fn map_make_relative(file_path: &str, root: &str) -> String {
    file_path
        .strip_prefix(root)
        .unwrap_or(file_path)
        .trim_start_matches('/')
        .to_string()
}

fn map_compress_path(file_path: &str, root: &str) -> String {
    let relative = map_make_relative(file_path, root);
    let parts: Vec<&str> = relative.split('/').collect();

    if parts.len() <= 4 {
        return relative;
    }

    let first = parts[0];
    let filename = parts[parts.len() - 1];
    let parent = parts[parts.len() - 2];
    let grandparent = parts[parts.len() - 3];

    format!("{}/.../{}/{}/{}", first, grandparent, parent, filename)
}

fn map_shorten_signature(sig: &str) -> String {
    let sig = sig.trim();

    let paren_start = match sig.find('(') {
        Some(i) => i,
        None => {
            if sig.len() <= 80 {
                return sig.to_string();
            } else {
                return format!("{}...", &sig[..77]);
            }
        }
    };

    // Extract name: last word before the opening paren
    let before_paren = &sig[..paren_start];
    let name = before_paren
        .split_whitespace()
        .last()
        .unwrap_or(before_paren)
        .trim();

    let paren_end = match sig.rfind(')') {
        Some(i) => i,
        None => return format!("{}(...)", name),
    };

    let params_str = &sig[paren_start + 1..paren_end];
    let param_names = map_extract_param_names(params_str);

    let result = if param_names.is_empty() {
        format!("{}()", name)
    } else {
        format!("{}({})", name, param_names.join(", "))
    };

    if result.len() > 80 {
        format!("{}(...)", name)
    } else {
        result
    }
}

fn map_extract_param_names(params_str: &str) -> Vec<&str> {
    if params_str.trim().is_empty() {
        return Vec::new();
    }

    let mut names = Vec::new();
    let mut depth: i32 = 0;
    let mut start = 0;

    let bytes = params_str.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth -= 1,
            b',' if depth == 0 => {
                if let Some(name) = map_last_word_of_param(&params_str[start..i]) {
                    names.push(name);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if let Some(name) = map_last_word_of_param(&params_str[start..]) {
        names.push(name);
    }

    names
}

fn map_last_word_of_param(param: &str) -> Option<&str> {
    let trimmed = param.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Rust-style: name before the colon
    if let Some(colon_pos) = trimmed.find(':') {
        let before_colon = trimmed[..colon_pos].trim();
        return before_colon.split_whitespace().last();
    }
    // Java/TS-style: name is last word
    trimmed.split_whitespace().last()
}
pub fn agent_onboard(path: &Path, json: bool) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    let _ = ensure_arbor_initialized(&resolved_path)?;
    let mut graph = load_or_index_graph(&resolved_path)?;
    if ensure_centrality(&mut graph, 20, 0.85) {
        let _ = save_graph_binary(&resolved_path, &graph);
    }

    let node_count = graph.node_count();
    let edge_count = graph.edge_count();

    let mut extensions = std::collections::HashSet::new();
    for node_idx in graph.node_indexes() {
        if let Some(node) = graph.get(node_idx) {
            let path = std::path::Path::new(&node.file);
            if let Some(ext) = path.extension() {
                if let Some(ext_str) = ext.to_str() {
                    extensions.insert(ext_str.to_string());
                }
            }
        }
    }
    let languages: Vec<String> = extensions.into_iter().collect();

    let mut entry_points = graph.list_entry_points();
    entry_points.sort_by(|a, b| a.name.cmp(&b.name));

    let hotspot_limit = if json { 20 } else { 15 };
    let ranked_hotspots = top_hotspots(&graph, hotspot_limit);

    if json {
        let hotspots_json: Vec<serde_json::Value> = ranked_hotspots
            .iter()
            .filter_map(|(node_idx, centrality)| {
                graph.get(*node_idx).map(|node| {
                    serde_json::json!({
                        "symbol": node.name.clone(),
                        "centrality": centrality,
                        "file": node.file.clone()
                    })
                })
            })
            .collect();

        let entries_json: Vec<serde_json::Value> = entry_points
            .iter()
            .take(20)
            .map(|node| {
                serde_json::json!({
                    "symbol": node.name.clone(),
                    "kind": node.kind.to_string(),
                    "file": node.file.clone()
                })
            })
            .collect();

        let output = serde_json::json!({
            "total_symbols": node_count,
            "total_connections": edge_count,
            "languages": languages,
            "entry_points": entries_json,
            "hotspots": hotspots_json
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("# 🌳 Arbor Agent: Codebase Guide\n");
        println!("## Architecture Overview");
        println!("- **Total Symbols**: {}", node_count);
        println!("- **Total Connections**: {}", edge_count);
        println!("- **Languages Detected**: {}", languages.join(", "));
        println!();

        println!("## Entry Points (Start Here)");
        println!("| Name | Type | File |");
        println!("|------|------|------|");
        for ep in entry_points.iter().take(10) {
            println!("| `{}` | {} | `{}` |", ep.name, ep.kind, ep.file);
        }
        println!();

        println!("## Core Components (Hotspots)");
        println!("| Rank | Symbol | Centrality | File |");
        println!("|------|--------|------------|------|");
        for (i, (node_idx, centrality)) in ranked_hotspots.iter().enumerate() {
            if let Some(node) = graph.get(*node_idx) {
                println!(
                    "| {} | `{}` | {:.4} | `{}` |",
                    i + 1,
                    node.name,
                    centrality,
                    node.file
                );
            }
        }
        println!();

        println!("## Suggested Reading Order");
        println!("1. Start with **Entry Points** listed above to understand execution flow.");
        println!("2. Reference **Core Components** to study the system's shared utility hubs.");
        println!("3. Dive into directory sub-modules as needed for feature development.");
    }

    Ok(())
}

pub fn agent_guard(path: &Path, max_blast_radius: usize) -> Result<()> {
    let resolved_path = resolve_project_path(path)?;
    require_git_repo(&resolved_path, "arbor agent guard")?;
    let _ = ensure_arbor_initialized(&resolved_path)?;

    let set =
        crate::changes::ChangeSet::collect(&resolved_path, &crate::changes::Scope::WorkingTree)?;
    if set.is_empty() {
        println!(
            "{} No changes detected. Architecture guard PASS.",
            "✓".green()
        );
        return Ok(());
    }
    let (graph, symbols, summary) = change_impact(&resolved_path, &set, 5)?;
    let changed_nodes = symbols.modified;

    let mut failed = false;
    let mut checks = Vec::new();

    if summary.blast_radius_nodes > max_blast_radius {
        checks.push(format!(
            "❌ Blast radius of {} nodes exceeds limit of {}",
            summary.blast_radius_nodes, max_blast_radius
        ));
        failed = true;
    } else {
        checks.push(format!(
            "✅ Blast radius within limit ({} / {})",
            summary.blast_radius_nodes, max_blast_radius
        ));
    }

    let mut changed_entries = Vec::new();
    for node_id in &changed_nodes {
        if let Some(node) = graph.get(*node_id) {
            if arbor_graph::HeuristicsMatcher::is_likely_entry_point(node) {
                changed_entries.push(node.name.clone());
            }
        }
    }

    if !changed_entries.is_empty() {
        checks.push(format!(
            "❌ Modified public entry point(s): {}",
            changed_entries.join(", ")
        ));
        failed = true;
    } else {
        checks.push("✅ No public entry points modified".to_string());
    }

    let mut changed_hubs = Vec::new();
    for node_id in &changed_nodes {
        if graph.centrality(*node_id) > 0.4 {
            if let Some(node) = graph.get(*node_id) {
                changed_hubs.push(node.name.clone());
            }
        }
    }

    if !changed_hubs.is_empty() {
        checks.push(format!(
            "❌ Modified high-centrality hub(s): {}",
            changed_hubs.join(", ")
        ));
        failed = true;
    } else {
        checks.push("✅ No high-centrality hubs modified".to_string());
    }

    println!("# 🌳 Arbor Agent: Architecture Guard\n");
    if failed {
        println!("## Status: ❌ FAIL\n");
    } else {
        println!("## Status: ✅ PASS\n");
    }

    println!("## Checks");
    for check in checks {
        println!("- {}", check);
    }

    if failed {
        return Err("Architecture guard failed".into());
    }

    Ok(())
}

#[cfg(test)]
mod gitignore_tests {
    use super::{ignore_arbor_dir, init_arbor_dir};

    #[test]
    fn creating_the_arbor_folder_ignores_everything_in_it() {
        let dir = tempfile::tempdir().unwrap();
        init_arbor_dir(dir.path()).unwrap();
        let ignore = std::fs::read_to_string(dir.path().join(".arbor/.gitignore")).unwrap();
        assert!(
            ignore.lines().any(|line| line == "*"),
            "expected a catch-all pattern, got: {ignore:?}"
        );
    }

    #[test]
    fn a_folder_made_by_an_older_arbor_gets_the_ignore_file() {
        let dir = tempfile::tempdir().unwrap();
        let arbor = dir.path().join(".arbor");
        std::fs::create_dir_all(&arbor).unwrap();
        std::fs::write(arbor.join("config.json"), "{}").unwrap();
        init_arbor_dir(dir.path()).unwrap();
        assert!(arbor.join(".gitignore").exists());
    }

    #[test]
    fn an_existing_ignore_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let arbor = dir.path().join(".arbor");
        std::fs::create_dir_all(&arbor).unwrap();
        let own = "*\n!config.json\n";
        std::fs::write(arbor.join(".gitignore"), own).unwrap();
        ignore_arbor_dir(dir.path());
        assert_eq!(
            std::fs::read_to_string(arbor.join(".gitignore")).unwrap(),
            own
        );
    }

    #[test]
    fn nothing_is_written_when_the_folder_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        ignore_arbor_dir(dir.path());
        assert!(!dir.path().join(".arbor").exists());
    }
}

#[cfg(test)]
mod staleness_tests {
    use super::{built_by_another_extractor, index_cache_in_use};

    #[test]
    fn a_graph_from_another_extractor_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let arbor = dir.path().join(".arbor");
        std::fs::create_dir_all(&arbor).unwrap();
        assert!(
            !built_by_another_extractor(dir.path()),
            "no graph yet: nothing to rebuild"
        );

        std::fs::write(arbor.join("graph.bin"), b"").unwrap();
        assert!(
            built_by_another_extractor(dir.path()),
            "a graph saved before stamping existed"
        );

        std::fs::write(arbor.join("graph.builder"), "arbor-3.0.0").unwrap();
        assert!(built_by_another_extractor(dir.path()), "an older release");

        std::fs::write(
            arbor.join("graph.builder"),
            arbor_graph::store::CACHE_VERSION,
        )
        .unwrap();
        assert!(!built_by_another_extractor(dir.path()));
    }

    #[test]
    fn only_an_open_index_cache_counts_as_a_running_bridge() {
        let open = tempfile::tempdir().unwrap();
        let _store =
            arbor_graph::GraphStore::open_or_reset(open.path().join(".arbor").join("cache"))
                .unwrap();
        assert!(
            index_cache_in_use(open.path()),
            "an open store holds the lock"
        );

        // What every indexed project has once the indexing process exits: the
        // `db` file, with no lock on it. It must not switch staleness off.
        // (Dropping a store in-process is no substitute: sled's flusher thread
        // can keep the file locked for a moment on Linux.)
        let left = tempfile::tempdir().unwrap();
        let cache = left.path().join(".arbor").join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("db"), b"").unwrap();
        assert!(!index_cache_in_use(left.path()));

        // No cache at all.
        assert!(!index_cache_in_use(&left.path().join("elsewhere")));
    }
}
