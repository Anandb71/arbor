//! Directory indexing.
//!
//! Walks directories to find and parse source files, building
//! the initial code graph.

use arbor_core::{parse_file, CodeNode, ParseError};
use arbor_graph::{ArborGraph, GraphBuilder, GraphStore};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tracing::{debug, info, warn};

/// Result of indexing a directory.
pub struct IndexResult {
    /// The built graph.
    pub graph: ArborGraph,

    /// Number of files processed (parsed fresh).
    pub files_indexed: usize,

    /// Number of files loaded from cache.
    pub cache_hits: usize,

    /// Number of nodes extracted.
    pub nodes_extracted: usize,

    /// Time taken in milliseconds.
    pub duration_ms: u64,

    /// Files that failed to parse.
    pub errors: Vec<(String, String)>,
}

/// Options for directory indexing.
#[derive(Debug, Clone, Default)]
pub struct IndexOptions {
    /// Follow symbolic links when walking directories.
    pub follow_symlinks: bool,

    /// Path to cache directory (e.g., `.arbor/cache`).
    /// If None, caching is disabled.
    pub cache_path: Option<PathBuf>,
}

const DEFAULT_EXCLUDE_PATTERNS: &[&str] = &[
    ".git/",
    ".arbor/",
    "node_modules/",
    "venv/",
    ".venv/",
    "site-packages/",
    "__pycache__/",
    "target/",
    "dist/",
    "build/",
    "out/",
    // Bundled third-party trees and minified assets. `vendor/` matches that
    // directory at any depth, including Android `assets/**/vendor`.
    "vendor/",
    "*.min.js",
    "*.min.css",
];

#[derive(Debug, Deserialize)]
struct ArborConfig {
    #[serde(default)]
    ignore: Vec<String>,
}

/// Shared ignore matcher used by both the directory walker and the file watcher.
///
/// Combines Arbor's built-in excludes (`.git/`, `target/`, `node_modules/`, ...),
/// the root `.gitignore` and `.arborignore` files, and any custom patterns from
/// `.arbor/config.json`.
pub struct IgnoreMatcher {
    inner: Option<Gitignore>,
}

impl IgnoreMatcher {
    /// Build a matcher rooted at `root`.
    pub fn new(root: &Path) -> Self {
        let mut builder = GitignoreBuilder::new(root);

        for pattern in DEFAULT_EXCLUDE_PATTERNS {
            if let Err(e) = builder.add_line(None, pattern) {
                warn!("Invalid built-in ignore pattern '{}': {}", pattern, e);
            }
        }

        // Root-level ignore files. (Nested `.gitignore` files are honored by
        // `WalkBuilder` during the initial walk; this matcher is enough for the
        // watcher and for root-level rules in the indexer.)
        for ignore_file in [".gitignore", ".arborignore"] {
            let path = root.join(ignore_file);
            if path.exists() {
                if let Some(e) = builder.add(&path) {
                    warn!("Failed to add {}: {}", path.display(), e);
                }
            }
        }

        // Custom ignore patterns from `.arbor/config.json`
        let config_path = root.join(".arbor").join("config.json");
        if config_path.exists() {
            match std::fs::read_to_string(&config_path) {
                Ok(text) => match serde_json::from_str::<ArborConfig>(&text) {
                    Ok(config) => {
                        for pattern in config.ignore {
                            let trimmed = pattern.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            if let Err(e) = builder.add_line(None, trimmed) {
                                warn!(
                                    "Invalid ignore pattern '{}' in {}: {}",
                                    trimmed,
                                    config_path.display(),
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => warn!("Failed to parse {}: {}", config_path.display(), e),
                },
                Err(e) => warn!("Failed to read {}: {}", config_path.display(), e),
            }
        }

        match builder.build() {
            Ok(matcher) => Self {
                inner: Some(matcher),
            },
            Err(e) => {
                warn!("Failed to build ignore matcher: {}", e);
                Self { inner: None }
            }
        }
    }

    /// Returns `true` if `path` should be ignored.
    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .as_ref()
            .map(|m| m.matched_path_or_any_parents(path, is_dir).is_ignore())
            .unwrap_or(false)
    }
}

/// Indexes a directory and returns the code graph.
///
/// This walks all source files, parses them, and builds the
/// relationship graph. It respects .gitignore patterns.
///
/// If `options.cache_path` is set, files are cached with their mtimes.
/// Only files with changed mtimes are re-parsed.
///
/// # Example
///
/// ```no_run
/// use arbor_watcher::{index_directory, IndexOptions};
/// use std::path::Path;
///
/// let result = index_directory(Path::new("./src"), IndexOptions::default()).unwrap();
/// println!("Indexed {} files, {} nodes", result.files_indexed, result.nodes_extracted);
/// ```
pub fn index_directory(root: &Path, options: IndexOptions) -> Result<IndexResult, std::io::Error> {
    let start = Instant::now();
    let mut builder = GraphBuilder::new();
    let mut files_indexed = 0;
    let mut cache_hits = 0;
    let mut nodes_extracted = 0;
    let mut errors = Vec::new();

    info!("Starting index of {}", root.display());

    // Open cache if configured
    let store =
        options
            .cache_path
            .as_ref()
            .and_then(|path| match GraphStore::open_or_reset(path) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!("Failed to open cache: {}, proceeding without cache", e);
                    None
                }
            });

    // Walk the directory, respecting ignore files and collecting supported files.
    let ignore_matcher = IgnoreMatcher::new(root);
    let walker = WalkBuilder::new(root)
        .hidden(true) // Skip hidden files
        .git_ignore(true) // Respect .gitignore
        .ignore(true) // Respect .ignore and custom ignore files
        .require_git(false) // Respect .gitignore even outside a git repository
        .git_global(true)
        .git_exclude(true)
        .add_custom_ignore_filename(".arborignore")
        .follow_links(options.follow_symlinks)
        .build();

    let candidates: Vec<PathBuf> = walker
        .filter_map(Result::ok)
        .filter(|entry| {
            let path = entry.path();
            if ignore_matcher.is_ignored(
                path,
                entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false),
            ) {
                return false;
            }
            if path.is_dir() {
                return false;
            }
            match path.extension().and_then(|e| e.to_str()) {
                Some(ext) => arbor_core::languages::is_supported(ext),
                None => false,
            }
        })
        .map(|entry| entry.into_path())
        .collect();

    // Track files we've seen (for detecting deleted files)
    let seen_files: HashSet<String> = candidates.iter().map(|p| p.display().to_string()).collect();

    // Parse files in parallel. parse_file creates its own tree-sitter parser
    // per call and sled handles concurrent reads/writes, so both the cache
    // check and the parse can fan out. Results collect in walk order, keeping
    // graph construction deterministic.
    enum Outcome {
        CacheHit(Vec<CodeNode>),
        Parsed(Vec<CodeNode>),
        Failed(String),
    }

    let store_ref = store.as_ref();
    let outcomes: Vec<(String, Outcome)> = candidates
        .par_iter()
        .map(|path| {
            let path_str = path.display().to_string();

            let current_mtime = mtime_nanos(path).unwrap_or(0);

            if let Some(store) = store_ref {
                if let Ok(Some(cached_mtime)) = store.get_mtime(&path_str) {
                    if cached_mtime == current_mtime {
                        // File unchanged, load from cache
                        if let Ok(Some(cached_nodes)) = store.get_file_nodes(&path_str) {
                            debug!("Cache hit: {}", path.display());
                            return (path_str, Outcome::CacheHit(cached_nodes));
                        }
                    }
                }
            }

            debug!("Parsing: {}", path.display());
            match parse_file_for_index(path) {
                Ok(nodes) => {
                    if let Some(store) = store_ref {
                        if let Err(e) = store.update_file(&path_str, &nodes, current_mtime) {
                            warn!("Failed to update cache for {}: {}", path_str, e);
                        }
                    }
                    (path_str, Outcome::Parsed(nodes))
                }
                Err(e) => {
                    warn!("Failed to parse {}: {}", path.display(), e);
                    (path_str, Outcome::Failed(e.to_string()))
                }
            }
        })
        .collect();

    for (path_str, outcome) in outcomes {
        match outcome {
            Outcome::CacheHit(nodes) => {
                nodes_extracted += nodes.len();
                cache_hits += 1;
                builder.add_nodes(nodes);
            }
            Outcome::Parsed(nodes) => {
                nodes_extracted += nodes.len();
                files_indexed += 1;
                builder.add_nodes(nodes);
            }
            Outcome::Failed(error) => {
                errors.push((path_str, error));
            }
        }
    }

    // Handle deleted files: remove from cache any files that no longer exist
    if let Some(ref store) = store {
        if let Ok(cached_files) = store.list_cached_files() {
            for cached_file in cached_files {
                if !seen_files.contains(&cached_file) {
                    debug!("Removing deleted file from cache: {}", cached_file);
                    if let Err(e) = store.remove_file(&cached_file) {
                        warn!("Failed to remove {} from cache: {}", cached_file, e);
                    }
                }
            }
        }
    }

    let graph = builder.build();
    let duration = start.elapsed();

    info!(
        "Indexed {} files, {} cache hits ({} nodes) in {:?}",
        files_indexed, cache_hits, nodes_extracted, duration
    );

    Ok(IndexResult {
        graph,
        files_indexed,
        cache_hits,
        nodes_extracted,
        duration_ms: duration.as_millis() as u64,
        errors,
    })
}

/// Parses a file for indexing. Empty files contribute no nodes, so truncating
/// a file can replace its previously cached symbols with an empty list.
pub fn parse_file_for_index(path: &Path) -> Result<Vec<CodeNode>, ParseError> {
    match parse_file(path) {
        Err(ParseError::EmptyFile(_)) => Ok(Vec::new()),
        result => result,
    }
}

/// Returns true if any supported source file under `root` is newer than `cache_mtime`.
///
/// Used by read commands to detect a stale `graph.bin` before trusting it.
/// Walks the same gitignore-respecting tree as [`index_directory`] but only
/// stats files — no parsing — and early-exits on the first newer file.
///
/// `cache_mtime` is the modified time of the cache file, in seconds since the
/// UNIX epoch. Catches edits and additions; a lone deletion leaves no newer
/// file, so it is picked up on the next edit instead.
/// A file's modification time in nanoseconds since the Unix epoch.
///
/// Whole seconds were not enough: an edit in the same second as the last
/// index (easy for a coding agent) looked unchanged to both the per-file
/// cache and the staleness check, so the graph silently missed it. Caches
/// written with second precision simply miss once and are rebuilt.
pub fn mtime_nanos(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since_epoch.as_nanos()).ok()
}

/// True when any supported source file under `root` was modified after
/// `cache_mtime` (nanoseconds since the Unix epoch, see [`mtime_nanos`]).
pub fn sources_newer_than(root: &Path, cache_mtime: u64, follow_symlinks: bool) -> bool {
    let ignore_matcher = IgnoreMatcher::new(root);
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .ignore(true)
        .require_git(false)
        .git_global(true)
        .git_exclude(true)
        .add_custom_ignore_filename(".arborignore")
        .follow_links(follow_symlinks)
        .build();

    for entry in walker.filter_map(Result::ok) {
        let path = entry.path();
        if ignore_matcher.is_ignored(
            path,
            entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false),
        ) {
            continue;
        }
        if path.is_dir() {
            continue;
        }
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if arbor_core::languages::is_supported(ext) => {}
            _ => continue,
        }
        let Some(mtime) = mtime_nanos(path) else {
            continue;
        };
        if mtime > cache_mtime {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_index_empty_directory() {
        let dir = tempdir().unwrap();
        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 0);
        assert_eq!(result.nodes_extracted, 0);
    }

    #[test]
    fn test_index_empty_source_is_successful_and_invalid_source_is_an_error() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("empty.py"), "").unwrap();
        fs::write(dir.path().join("__init__.py"), "").unwrap();
        fs::write(dir.path().join("good.py"), "def present():\n    pass\n").unwrap();
        let invalid = dir.path().join("bad.py");
        fs::write(&invalid, [0xff]).unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();

        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert_eq!(Path::new(&result.errors[0].0), invalid);
        assert!(result.errors[0].1.contains("UTF-8"));
        assert_eq!(result.files_indexed, 3);
        assert_eq!(result.nodes_extracted, 1);
        assert!(result.graph.nodes().any(|node| node.name == "present"));
    }

    #[test]
    fn test_index_empty_source_replaces_cached_symbols() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("module.py");
        fs::write(&file, "def previous():\n    pass\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let options = IndexOptions {
            cache_path: Some(dir.path().join(".arbor/cache")),
            ..IndexOptions::default()
        };
        let initial = index_directory(dir.path(), options.clone()).unwrap();
        assert!(initial.graph.nodes().any(|node| node.name == "previous"));

        fs::write(&file, "").unwrap();
        let refreshed = index_directory(dir.path(), options.clone()).unwrap();
        assert!(refreshed.errors.is_empty(), "{:?}", refreshed.errors);
        assert_eq!(refreshed.files_indexed, 1);
        assert_eq!(refreshed.graph.nodes().count(), 0);

        let cached = index_directory(dir.path(), options).unwrap();
        assert!(cached.errors.is_empty(), "{:?}", cached.errors);
        assert_eq!(cached.files_indexed, 0);
        assert_eq!(cached.cache_hits, 1);
        assert_eq!(cached.graph.nodes().count(), 0);
    }

    #[test]
    fn test_sources_newer_than_detects_fresh_edit() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "pub fn a() {}").unwrap();

        // Cache mtime far in the past → the source file is newer → stale.
        assert!(sources_newer_than(dir.path(), 0, false));

        // Cache mtime far in the future → nothing newer → fresh.
        let far_future = u64::MAX;
        assert!(!sources_newer_than(dir.path(), far_future, false));
    }

    #[test]
    fn an_edit_within_the_same_second_is_still_newer() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.rs");
        fs::write(&file, "pub fn a() {}").unwrap();
        let before = mtime_nanos(&file).unwrap();
        // Well under a second later: whole-second precision would call this equal.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&file, "pub fn a() { let _ = 1; }").unwrap();
        let after = mtime_nanos(&file).unwrap();
        assert!(after > before, "{after} should be newer than {before}");
        assert!(sources_newer_than(dir.path(), before, false));
    }

    #[test]
    fn test_sources_newer_than_ignores_unsupported_files() {
        let dir = tempdir().unwrap();
        // Only an unsupported file exists; it must not mark the cache stale.
        fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        assert!(!sources_newer_than(dir.path(), 0, false));
    }

    #[test]
    fn test_index_with_rust_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.rs");

        fs::write(
            &file_path,
            r#"
            pub fn hello() {
                println!("Hello!");
            }
        "#,
        )
        .unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.nodes_extracted > 0);
    }

    /// Helper to create a directory symlink cross-platform.
    /// Returns None if symlink creation fails (e.g., no privileges on Windows).
    fn create_dir_symlink(original: &std::path::Path, link: &std::path::Path) -> Option<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(original, link).ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(original, link).ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }

    #[test]
    fn test_index_does_not_follow_symlinks_by_default() {
        let dir = tempdir().unwrap();
        let linked_dir = tempdir().unwrap();

        // Create a file in the linked directory
        let linked_file = linked_dir.path().join("linked.rs");
        fs::write(&linked_file, "pub fn linked_func() {}").unwrap();

        // Create a symlink to the linked directory
        let symlink_path = dir.path().join("linked");
        if create_dir_symlink(linked_dir.path(), &symlink_path).is_none() {
            // Skip test if symlinks not supported (e.g., Windows without privileges)
            return;
        }

        // Index without following symlinks (default)
        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 0);
    }

    #[test]
    fn test_index_follows_symlinks_when_enabled() {
        let dir = tempdir().unwrap();
        let linked_dir = tempdir().unwrap();

        // Create a file in the linked directory
        let linked_file = linked_dir.path().join("linked.rs");
        fs::write(&linked_file, "pub fn linked_func() {}").unwrap();

        // Create a symlink to the linked directory
        let symlink_path = dir.path().join("linked");
        if create_dir_symlink(linked_dir.path(), &symlink_path).is_none() {
            // Skip test if symlinks not supported (e.g., Windows without privileges)
            return;
        }

        // Index with follow_symlinks enabled
        let options = IndexOptions {
            follow_symlinks: true,
            cache_path: None,
        };
        let result = index_directory(dir.path(), options).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.nodes_extracted > 0);
    }

    #[test]
    fn test_index_honors_gitignore_outside_git_repo() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("venv")).unwrap();
        fs::write(dir.path().join(".gitignore"), "venv/\n").unwrap();
        fs::write(
            dir.path().join("venv").join("ignored.rs"),
            "pub fn ignored() {}",
        )
        .unwrap();
        fs::write(dir.path().join("kept.rs"), "pub fn kept() {}").unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.graph.find_by_name("kept").len() == 1);
        assert!(result.graph.find_by_name("ignored").is_empty());
    }

    #[test]
    fn test_index_honors_arborignore() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("vendor")).unwrap();
        fs::write(dir.path().join(".arborignore"), "vendor/\n").unwrap();
        fs::write(
            dir.path().join("vendor").join("ignored.rs"),
            "pub fn ignored() {}",
        )
        .unwrap();
        fs::write(dir.path().join("kept.rs"), "pub fn kept() {}").unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.graph.find_by_name("kept").len() == 1);
        assert!(result.graph.find_by_name("ignored").is_empty());
    }

    #[test]
    fn test_index_ignores_vendor_and_minified_assets_by_default() {
        let dir = tempdir().unwrap();
        let vendor_path = dir
            .path()
            .join("android")
            .join("app")
            .join("src")
            .join("main")
            .join("assets")
            .join("instrument")
            .join("vendor");
        fs::create_dir_all(&vendor_path).unwrap();
        fs::write(vendor_path.join("maplibre-gl.js"), "function el() {}").unwrap();
        fs::write(dir.path().join("app.min.js"), "function boot() {}").unwrap();
        fs::write(dir.path().join("kept.rs"), "pub fn kept() {}").unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.graph.find_by_name("kept").len() == 1);
        assert!(result.graph.find_by_name("el").is_empty());
        assert!(result.graph.find_by_name("boot").is_empty());
    }

    #[test]
    fn test_index_honors_arbor_config_ignore_patterns() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".arbor")).unwrap();
        fs::create_dir_all(dir.path().join("third_party")).unwrap();
        fs::write(
            dir.path().join(".arbor").join("config.json"),
            r#"{"version":"1.0","ignore":["third_party/"]}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("third_party").join("ignored.rs"),
            "pub fn ignored() {}",
        )
        .unwrap();
        fs::write(dir.path().join("kept.rs"), "pub fn kept() {}").unwrap();

        let result = index_directory(dir.path(), IndexOptions::default()).unwrap();
        assert_eq!(result.files_indexed, 1);
        assert!(result.graph.find_by_name("kept").len() == 1);
        assert!(result.graph.find_by_name("ignored").is_empty());
    }
}
