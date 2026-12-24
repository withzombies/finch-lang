//! Open-document overlay manager, package discovery (`finch.toml` / directory-as-module),
//! `finch-bindgen` external summary loader, and cached semantic analysis snapshots.

mod discovery;
mod loader;
mod references;
mod rust_index;
mod snapshot;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use finch_abi::SupportedTarget;
use finch_sema::{ModuleId, SemaConfig};

use crate::position::{apply_range_edit, file_uri_to_path};
use crate::protocol::TextDocumentContentChangeEvent;

#[cfg(any(kani, feature = "kani-check"))]
pub(crate) use discovery::{
    ManifestFileScope, ManifestlessDirClass, classify_manifest_file_scope,
    classify_manifestless_dir, imports_reference_child_dir, is_ignored_module_subdir_name,
};
pub use loader::{LoaderCacheStats, PackageLoadExtras};
use loader::{
    LoaderCaches, OverlayView, apply_overlays_to_package, build_preferred_uri_map,
    find_enclosing_workspace, load_bounded_directory_input, read_single_file_source,
    resolve_dep_dir, standalone_target_uri_for_key,
};
use snapshot::run_full_analysis_with_extras_and_scope;
pub use snapshot::{AnalysisSnapshot, run_full_analysis, run_full_analysis_with_extras};

/// An open text document managed via `didOpen` / `didChange` / `didClose`.
#[derive(Debug, Clone)]
pub struct OpenDocument {
    pub uri: String,
    pub path: Option<PathBuf>,
    pub canonical_path: Option<PathBuf>,
    pub version: i32,
    pub text: String,
}

/// Cached latest and last-good snapshots for a package root.
struct PackageCache {
    latest: Arc<AnalysisSnapshot>,
    last_good: Option<Arc<AnalysisSnapshot>>,
    published_uris: HashSet<String>,
    dirty: bool,
}

/// Discovered package root for a document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PackageRootKey {
    Manifest {
        manifest_dir: PathBuf,
        manifest_path: PathBuf,
        source_root: PathBuf,
        has_src_dir: bool,
    },
    ManifestStandalone {
        manifest_dir: PathBuf,
        manifest_path: PathBuf,
        source_root: PathBuf,
        canonical_file: PathBuf,
    },
    Directory {
        root_dir: PathBuf,
    },
    // One analysis and overlay set per logical module, including under stdlib/core.
    Toolchain {
        owner: ModuleId,
    },
    SingleFile {
        canonical_file: PathBuf,
    },
    SingleDocument {
        uri: String,
    },
}

/// Manages open documents, workspace roots, and cached Finch package analyses.
pub struct Workspace {
    workspace_roots: Vec<PathBuf>,
    open_docs: HashMap<String, OpenDocument>,
    package_caches: HashMap<PackageRootKey, PackageCache>,
    uri_to_package: HashMap<String, PackageRootKey>,
    target: SupportedTarget,
    pub(crate) lint_config: finch_lint::LintConfig,
    loader_caches: Mutex<LoaderCaches>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

impl Workspace {
    /// Creates an empty workspace targeting the host platform (defaulting to macOS arm64).
    pub fn new() -> Self {
        Self {
            workspace_roots: Vec::new(),
            open_docs: HashMap::new(),
            package_caches: HashMap::new(),
            uri_to_package: HashMap::new(),
            target: host_supported_target(),
            lint_config: finch_lint::LintConfig::default(),
            loader_caches: Mutex::new(LoaderCaches::default()),
        }
    }

    /// Returns observable hit/miss statistics for the workspace's bindgen and
    /// local dependency loader caches.
    pub fn loader_cache_stats(&self) -> LoaderCacheStats {
        self.loader_caches
            .lock()
            .map(|c| c.stats)
            .unwrap_or_default()
    }

    /// Registers workspace root folders received during `initialize`.
    pub fn set_workspace_roots(&mut self, roots: Vec<PathBuf>) {
        self.workspace_roots = roots
            .into_iter()
            .map(|p| canonical_or_normalized(&p))
            .collect();
    }

    /// Returns the open document for `uri`, if any.
    pub fn open_doc(&self, uri: &str) -> Option<&OpenDocument> {
        self.open_docs.get(uri)
    }

    /// Returns the latest text of `uri` (from open buffer overlay or disk).
    pub fn document_text(&self, uri: &str) -> Option<String> {
        if let Some(doc) = self.open_docs.get(uri) {
            return Some(doc.text.clone());
        }
        let path = file_uri_to_path(uri)?;
        let canon = canonical_or_normalized(&path);
        for doc in self.open_docs.values() {
            if doc.canonical_path.as_ref() == Some(&canon) {
                return Some(doc.text.clone());
            }
        }
        fs::read_to_string(path).ok()
    }

    /// Opens a document and immediately analyzes its enclosing package.
    pub fn did_open(
        &mut self,
        uri: String,
        version: i32,
        text: String,
    ) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let path = file_uri_to_path(&uri);
        let canonical_path = path.as_deref().map(canonical_or_normalized);
        self.open_docs.insert(
            uri.clone(),
            OpenDocument {
                uri: uri.clone(),
                path,
                canonical_path,
                version,
                text,
            },
        );
        self.reanalyze_for_uri(&uri)
    }

    /// Applies full or incremental changes to an open document and re-analyzes.
    pub fn did_change(
        &mut self,
        uri: &str,
        version: i32,
        changes: &[TextDocumentContentChangeEvent],
    ) -> Option<(Arc<AnalysisSnapshot>, HashSet<String>)> {
        if let Some(doc) = self.open_docs.get_mut(uri) {
            doc.version = version;
            for change in changes {
                match change.range {
                    Some(range) => apply_range_edit(&mut doc.text, range, &change.text),
                    None => doc.text = change.text.clone(),
                }
            }
        } else {
            // Tolerate didChange on an unopened URI gracefully by opening it with the last full text.
            let full_text = changes.last().map(|c| c.text.clone()).unwrap_or_default();
            return Some(self.did_open(uri.to_string(), version, full_text));
        }
        Some(self.reanalyze_for_uri(uri))
    }

    /// Handles `didSave` (updating buffer text if provided) and re-analyzes.
    pub fn did_save(
        &mut self,
        uri: &str,
        text: Option<String>,
    ) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        if let Some(new_text) = text
            && let Some(doc) = self.open_docs.get_mut(uri)
        {
            doc.text = new_text;
        }
        self.reanalyze_for_uri(uri)
    }

    /// Handles `didClose`, removing the in-memory overlay and returning URIs whose
    /// diagnostics should be cleared or refreshed.
    pub fn did_close(&mut self, uri: &str) -> (Option<Arc<AnalysisSnapshot>>, HashSet<String>) {
        let closed_canon = self
            .open_docs
            .remove(uri)
            .and_then(|d| d.canonical_path)
            .or_else(|| file_uri_to_path(uri).map(|p| canonical_or_normalized(&p)));
        let Some(pkg_key) = self.uri_to_package.get(uri).cloned() else {
            if let Some(canon) = &closed_canon {
                self.mark_dependents_dirty(canon, None);
            }
            let mut cleared = HashSet::new();
            cleared.insert(uri.to_string());
            return (None, cleared);
        };
        if let Some(canon) = &closed_canon {
            self.mark_dependents_dirty(canon, Some(&pkg_key));
        }

        // If the closed file was an isolated standalone document/script/target, clear its
        // diagnostics and drop its cache without affecting sibling scripts or library targets.
        if matches!(
            pkg_key,
            PackageRootKey::SingleDocument { .. }
                | PackageRootKey::SingleFile { .. }
                | PackageRootKey::ManifestStandalone { .. }
        ) {
            let mut prev = self.retire(&pkg_key);
            prev.insert(uri.to_string());
            return (None, prev);
        }

        // Re-analyze the package from disk (with remaining open overlays).
        let (snap, prev_uris) = self.analyze_package_key(&pkg_key, Some(uri));
        (Some(snap), prev_uris)
    }

    /// Records the set of URIs that currently have published diagnostics for `uri`'s package.
    pub fn record_published_uris(&mut self, uri: &str, uris: HashSet<String>) {
        if let Some(pkg_key) = self.uri_to_package.get(uri)
            && let Some(cache) = self.package_caches.get_mut(pkg_key)
        {
            cache.published_uris = uris;
        }
    }

    /// Returns the latest cached [`AnalysisSnapshot`] for `uri` (analyzing on demand if needed).
    pub fn snapshot_for_uri(&mut self, uri: &str) -> Option<Arc<AnalysisSnapshot>> {
        if let Some(pkg_key) = self.uri_to_package.get(uri)
            && let Some(cache) = self.package_caches.get(pkg_key)
            && !cache.dirty
        {
            return Some(Arc::clone(&cache.latest));
        }
        // Do not crawl disk directories for non-existent URIs that were never opened.
        if !self.open_docs.contains_key(uri)
            && file_uri_to_path(uri).is_none_or(|path| !path.is_file())
        {
            return None;
        }
        let (snap, _) = self.reanalyze_for_uri(uri);
        Some(snap)
    }

    /// Returns the last-good [`AnalysisSnapshot`] for `uri`, if one has been cached.
    pub fn last_good_for_uri(&self, uri: &str) -> Option<Arc<AnalysisSnapshot>> {
        let pkg_key = self.uri_to_package.get(uri)?;
        let cache = self.package_caches.get(pkg_key)?;
        cache.last_good.as_ref().map(Arc::clone)
    }

    /// Returns all currently cached latest snapshots across open packages (for `workspace/symbol`).
    pub fn all_snapshots(&self) -> Vec<Arc<AnalysisSnapshot>> {
        self.package_caches
            .values()
            .map(|c| Arc::clone(&c.latest))
            .collect()
    }

    /// Runs a transient analysis with `uri`'s content temporarily replaced by `patched_text`
    /// (without mutating cached diagnostics or open buffers, and without cloning `open_docs`
    /// or re-loading cached Rust bindings / local dependencies). Used for incomplete-code
    /// dot completion and signature help.
    pub fn probe_with_patched_text(
        &self,
        uri: &str,
        patched_text: String,
    ) -> Option<AnalysisSnapshot> {
        let pkg_key = self
            .uri_to_package
            .get(uri)
            .cloned()
            .unwrap_or_else(|| self.discover_package_root(uri));

        let overlays = OverlayView::with_patched(&self.open_docs, uri, patched_text);

        // A temporary completion query never publishes diagnostics.
        Some(self.analyze(&pkg_key, &overlays, Some(uri), None))
    }

    fn analyze(
        &self,
        pkg_key: &PackageRootKey,
        overlays: &OverlayView<'_>,
        trigger_uri: Option<&str>,
        lint: Option<&finch_lint::LintConfig>,
    ) -> AnalysisSnapshot {
        let (input, extras) = self.build_package_input(pkg_key, overlays, trigger_uri);
        let preferred_uris = build_preferred_uri_map(overlays);
        let standalone_target_uri =
            standalone_target_uri_for_key(pkg_key, &preferred_uris, trigger_uri);
        run_full_analysis_with_extras_and_scope(
            &input,
            SemaConfig {
                target: self.target,
            },
            &preferred_uris,
            &extras,
            standalone_target_uri,
            lint,
        )
    }

    /// Remove a cached package and return the files whose diagnostics it published.
    fn retire(&mut self, key: &PackageRootKey) -> HashSet<String> {
        self.uri_to_package.retain(|_, k| k != key);
        let cache = self.package_caches.remove(key);
        cache.map(|c| c.published_uris).unwrap_or_default()
    }

    fn mark_dependents_dirty(&mut self, canon_path: &Path, skip_key: Option<&PackageRootKey>) {
        for (key, cache) in &mut self.package_caches {
            if skip_key == Some(key) {
                continue;
            }
            if cache.latest.canonical_to_file.contains_key(canon_path) {
                cache.dirty = true;
            }
        }
    }

    fn reanalyze_for_uri(&mut self, uri: &str) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let old_key = self.uri_to_package.get(uri).cloned();
        let new_key = self.discover_package_root(uri);
        if let Some(canon) = self
            .open_docs
            .get(uri)
            .and_then(|d| d.canonical_path.clone())
            .or_else(|| file_uri_to_path(uri).map(|p| canonical_or_normalized(&p)))
        {
            self.mark_dependents_dirty(&canon, Some(&new_key));
        }

        let mut stale_published: HashSet<String> = HashSet::new();
        if let Some(prev_key) = &old_key
            && prev_key != &new_key
        {
            stale_published.extend(self.retire(prev_key));
        }

        // If transitioning INTO a Directory, also retire any obsolete SingleFile caches
        // inside `root_dir` so stale diagnostics from isolated scripts are cleared cleanly.
        if let PackageRootKey::Directory { root_dir } = &new_key {
            let obsolete_single_keys: Vec<PackageRootKey> = self
                .package_caches
                .keys()
                .filter(|k| match k {
                    PackageRootKey::SingleFile { canonical_file } => {
                        canonical_file.starts_with(root_dir)
                    }
                    _ => false,
                })
                .cloned()
                .collect();
            for obsolete in obsolete_single_keys {
                stale_published.extend(self.retire(&obsolete));
            }
        }

        self.uri_to_package.insert(uri.to_string(), new_key.clone());
        let (snap, mut prev_published) = self.analyze_package_key(&new_key, Some(uri));
        prev_published.extend(stale_published);
        (snap, prev_published)
    }

    /// Read the current sources and editor buffers without registering a new
    /// diagnostic owner. Reference searches also use this for unopened targets.
    fn read_snapshot(
        &self,
        pkg_key: &PackageRootKey,
        trigger_uri: Option<&str>,
    ) -> Arc<AnalysisSnapshot> {
        let overlays = OverlayView::from_open_docs(&self.open_docs);
        Arc::new(self.analyze(pkg_key, &overlays, trigger_uri, Some(&self.lint_config)))
    }

    fn analyze_package_key(
        &mut self,
        pkg_key: &PackageRootKey,
        trigger_uri: Option<&str>,
    ) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let snapshot = self.read_snapshot(pkg_key, trigger_uri);

        // Map ONLY URIs genuinely owned by `pkg_key` (never hijacking local dependencies,
        // embedded stdlib files, or `src/lib.finch` from a `ManifestStandalone` target).
        match pkg_key {
            PackageRootKey::SingleDocument { uri } => {
                self.uri_to_package.insert(uri.clone(), pkg_key.clone());
            }
            PackageRootKey::SingleFile { canonical_file }
            | PackageRootKey::ManifestStandalone { canonical_file, .. } => {
                if let Some(uri) = trigger_uri {
                    self.uri_to_package.insert(uri.to_string(), pkg_key.clone());
                }
                if let Some(&fid) = snapshot.canonical_to_file.get(canonical_file)
                    && let Some(file_uri) = snapshot.uri_for_file(fid)
                {
                    self.uri_to_package
                        .insert(file_uri.to_string(), pkg_key.clone());
                }
            }
            PackageRootKey::Manifest {
                source_root,
                has_src_dir,
                ..
            } => {
                let src_bin_dir = source_root.join("bin");
                for (&fid, file_uri) in &snapshot.file_to_uri {
                    if snapshot.embedded_stdlib_files.contains(&fid) {
                        continue;
                    }
                    if let Some(path) = file_uri_to_path(file_uri) {
                        let canon = canonical_or_normalized(&path);
                        let in_src = canon.starts_with(source_root);
                        let in_bin = *has_src_dir && canon.starts_with(&src_bin_dir);
                        if in_src && !in_bin {
                            self.uri_to_package
                                .insert(file_uri.clone(), pkg_key.clone());
                        }
                    }
                }
            }
            PackageRootKey::Toolchain { .. } => {
                // Every non-embedded source in this input came from the owner's manifest.
                for (&fid, file_uri) in &snapshot.file_to_uri {
                    if !snapshot.embedded_stdlib_files.contains(&fid) {
                        self.uri_to_package
                            .insert(file_uri.clone(), pkg_key.clone());
                    }
                }
            }
            PackageRootKey::Directory { root_dir } => {
                for (&fid, file_uri) in &snapshot.file_to_uri {
                    if snapshot.embedded_stdlib_files.contains(&fid) {
                        continue;
                    }
                    if let Some(path) = file_uri_to_path(file_uri) {
                        let canon = canonical_or_normalized(&path);
                        if canon.starts_with(root_dir) {
                            self.uri_to_package
                                .insert(file_uri.clone(), pkg_key.clone());
                        }
                    }
                }
            }
        }

        let is_good = !snapshot.diagnostics.has_errors();
        let prev_published = self
            .package_caches
            .get(pkg_key)
            .map(|c| c.published_uris.clone())
            .unwrap_or_default();

        if let Some(cache) = self.package_caches.get_mut(pkg_key) {
            cache.latest = Arc::clone(&snapshot);
            cache.dirty = false;
            if is_good {
                cache.last_good = Some(Arc::clone(&snapshot));
            }
        } else {
            let last_good = if is_good {
                Some(Arc::clone(&snapshot))
            } else {
                None
            };
            self.package_caches.insert(
                pkg_key.clone(),
                PackageCache {
                    latest: Arc::clone(&snapshot),
                    last_good,
                    published_uris: HashSet::new(),
                    dirty: false,
                },
            );
        }

        (snapshot, prev_published)
    }
}

/// Canonicalizes `path` if it exists on disk, or walks up ancestors until the
/// deepest existing ancestor can be canonicalized and re-appends the non-existent
/// tail components (so unsaved overlays in not-yet-created subdirectories still
/// normalize symlinks such as macOS `/var` -> `/private/var`).
pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn host_supported_target() -> SupportedTarget {
    SupportedTarget::host().unwrap_or(SupportedTarget::MacOsArm64)
}
