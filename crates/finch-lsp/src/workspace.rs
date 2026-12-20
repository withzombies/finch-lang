//! Open-document overlay manager, package discovery (`finch.toml` / directory-as-module),
//! `finch-bindgen` external summary loader, and cached semantic analysis snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use finch_abi::SupportedTarget;
use finch_bindgen::{
    BindingPackageSummary, DependencySpec, FinchManifest, RustPackageConfig, WorkspaceSection,
    generate_rust_external_module, is_workspace_only_manifest, read_workspace_section_from_path,
};
use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_sema::collect::SemaContext;
use finch_sema::{
    DefId, ExternalModuleSummary, HirModule, ModuleId, ModuleInput, PackageAnalysis, PackageInput,
    SemaConfig, analyze_loaded_package, module_loader, target_env_for,
};
use finch_syntax::TargetEnv;
use finch_syntax::ast::{self, DeclKind, ImplItem};

use crate::position::{apply_range_edit, file_uri_to_path, path_to_file_uri};
use crate::protocol::{Location, Position, Range, TextDocumentContentChangeEvent};

mod references;

/// An open text document managed via `didOpen` / `didChange` / `didClose`.
#[derive(Debug, Clone)]
pub struct OpenDocument {
    pub uri: String,
    pub path: Option<PathBuf>,
    pub canonical_path: Option<PathBuf>,
    pub version: i32,
    pub text: String,
}

/// Complete semantic + syntactic snapshot for one Finch package.
pub struct AnalysisSnapshot {
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
    /// Suggestions for exactly the source revision in this snapshot.
    pub lints: finch_lint::LintAnalysis,
    pub hir_modules: BTreeMap<ModuleId, HirModule>,
    pub ctx: SemaContext,
    pub ast_files: HashMap<FileId, ast::SourceFile>,
    /// Map from declaration/member span to its attached `///` doc comment.
    pub doc_comments: HashMap<Span, String>,
    pub uri_to_file: HashMap<String, FileId>,
    pub file_to_uri: HashMap<FileId, String>,
    pub file_to_module: HashMap<FileId, ModuleId>,
    pub canonical_to_file: HashMap<PathBuf, FileId>,
    /// External Rust FFI module locations (pointing to `[rust.<pkg>]` in `finch.toml`).
    pub external_module_locations: HashMap<ModuleId, Location>,
    /// External Rust FFI type/function/method declaration locations in Rust `.rs` sources.
    pub external_def_locations: HashMap<DefId, Location>,
    /// Optional Rust `///` doc comments extracted for external Rust FFI items.
    pub external_def_docs: HashMap<DefId, String>,
    /// When set, `publishDiagnostics` scopes notifications strictly to this target URI
    /// (used for isolated `SingleFile`, `SingleDocument`, and `ManifestStandalone` targets
    /// so they never clobber diagnostics owned by other packages or library files).
    pub standalone_target_uri: Option<String>,
    /// File IDs that belong to embedded stdlib sources loaded on demand (never published
    /// as bogus workspace file diagnostics).
    pub embedded_stdlib_files: HashSet<FileId>,
}

impl AnalysisSnapshot {
    /// Looks up the [`FileId`] corresponding to a document `uri`.
    pub fn file_id_for_uri(&self, uri: &str) -> Option<FileId> {
        if let Some(&fid) = self.uri_to_file.get(uri) {
            return Some(fid);
        }
        if let Some(path) = file_uri_to_path(uri) {
            let canon = canonical_or_normalized(&path);
            if let Some(&fid) = self.canonical_to_file.get(&canon) {
                return Some(fid);
            }
        }
        None
    }

    /// Looks up the canonical URI for a [`FileId`].
    pub fn uri_for_file(&self, fid: FileId) -> Option<&str> {
        self.file_to_uri.get(&fid).map(String::as_str)
    }

    /// Looks up the [`ModuleId`] owning `fid`.
    pub fn module_for_file(&self, fid: FileId) -> Option<ModuleId> {
        self.file_to_module.get(&fid).copied()
    }

    /// Looks up a doc comment by declaration span.
    pub fn doc_for_span(&self, span: Span) -> Option<&str> {
        self.doc_comments.get(&span).map(String::as_str)
    }
}

/// Cached latest and last-good snapshots for a package root.
struct PackageCache {
    latest: Arc<AnalysisSnapshot>,
    last_good: Option<Arc<AnalysisSnapshot>>,
    published_uris: HashSet<String>,
}

/// Result of classifying a `.finch` file governed by an enclosing `[package]` `finch.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestFileScope {
    /// Normal source file inside the package's `source_root` (not a `src/bin/*.finch` binary).
    PackageSource,
    /// Standalone file outside `src/` (e.g. `examples/demo.finch`, `tests/api.finch`)
    /// or a secondary binary target inside `src/bin/*.finch`.
    StandaloneTarget,
}

/// Pure, OS-independent classification for a file under a `[package]` `finch.toml`.
pub(crate) const fn classify_manifest_file_scope(
    has_src_dir: bool,
    within_src_dir: bool,
    within_src_bin_dir: bool,
) -> ManifestFileScope {
    if !has_src_dir {
        ManifestFileScope::PackageSource
    } else if !within_src_dir || within_src_bin_dir {
        ManifestFileScope::StandaloneTarget
    } else {
        ManifestFileScope::PackageSource
    }
}

/// Result of classifying a manifestless directory containing `.finch` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestlessDirClass {
    /// Multi-entrypoint script directory (e.g. `examples/`): isolate each file as `SingleFile`.
    StandaloneSingleFile,
    /// Cohesive directory-as-module package (`main.finch` + `helpers.finch` + imported subdirs).
    SharedDirectory,
}

/// Pure, OS-independent classification for a manifestless directory.
///
/// - If `climbed_to_parent` is `true` (an ancestor directory explicitly imports this
///   subdirectory), keep it as `SharedDirectory` rooted at that ancestor.
/// - Otherwise, if 2 or more direct `.finch` files define top-level `func main`,
///   the directory is a multi-entrypoint script folder and every file MUST be isolated
///   as `StandaloneSingleFile`.
/// - Otherwise (`main_count <= 1`), preserve Finch's directory-as-module grouping.
pub(crate) const fn classify_manifestless_dir(
    climbed_to_parent: bool,
    main_count: usize,
) -> ManifestlessDirClass {
    if climbed_to_parent {
        ManifestlessDirClass::SharedDirectory
    } else if main_count >= 2 {
        ManifestlessDirClass::StandaloneSingleFile
    } else {
        ManifestlessDirClass::SharedDirectory
    }
}

/// Returns `true` if a subdirectory name should never be entered when scanning Finch modules.
pub(crate) fn is_ignored_module_subdir_name(name: &str) -> bool {
    name.is_empty() || name.starts_with('.') || name == "target" || name == "node_modules"
}

/// Pure predicate checking whether any `import` declaration in a parent directory references
/// a direct subdirectory named `child_dir_name` (e.g. `import sub`, `import sub.nested`,
/// `import main.sub`, or `import pkg.sub.nested`).
pub(crate) fn imports_reference_child_dir(imports: &[Vec<String>], child_dir_name: &str) -> bool {
    if child_dir_name.is_empty() {
        return false;
    }
    imports.iter().any(|segments| {
        segments.first().is_some_and(|s| s == child_dir_name)
            || segments.get(1).is_some_and(|s| s == child_dir_name)
    })
}

/// Discovered package root for a document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PackageRootKey {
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
        }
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
        self.open_docs.remove(uri);
        let Some(pkg_key) = self.uri_to_package.get(uri).cloned() else {
            let mut cleared = HashSet::new();
            cleared.insert(uri.to_string());
            return (None, cleared);
        };

        // If the closed file was an isolated standalone document/script/target, clear its
        // diagnostics and drop its cache without affecting sibling scripts or library targets.
        if matches!(
            pkg_key,
            PackageRootKey::SingleDocument { .. }
                | PackageRootKey::SingleFile { .. }
                | PackageRootKey::ManifestStandalone { .. }
        ) {
            self.uri_to_package.remove(uri);
            let mut prev = self
                .package_caches
                .remove(&pkg_key)
                .map(|c| c.published_uris)
                .unwrap_or_default();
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
    /// (without mutating cached diagnostics or open buffers). Used for incomplete-code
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

        let mut overlay_docs = self.open_docs.clone();
        if let Some(doc) = overlay_docs.get_mut(uri) {
            doc.text = patched_text;
        } else {
            let path = file_uri_to_path(uri);
            let canonical_path = path.as_deref().map(canonical_or_normalized);
            overlay_docs.insert(
                uri.to_string(),
                OpenDocument {
                    uri: uri.to_string(),
                    path,
                    canonical_path,
                    version: 0,
                    text: patched_text,
                },
            );
        }

        let (input, extras) = self.build_package_input(&pkg_key, &overlay_docs, Some(uri));
        let preferred_uris = build_preferred_uri_map(&overlay_docs);
        let standalone_target_uri =
            standalone_target_uri_for_key(&pkg_key, &preferred_uris, Some(uri));
        Some(run_full_analysis_with_extras_and_scope(
            &input,
            SemaConfig {
                target: self.target,
            },
            &preferred_uris,
            &extras,
            standalone_target_uri,
            None, // A temporary completion query never publishes diagnostics.
        ))
    }

    fn reanalyze_for_uri(&mut self, uri: &str) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let old_key = self.uri_to_package.get(uri).cloned();
        let new_key = self.discover_package_root(uri);

        let mut stale_published: HashSet<String> = HashSet::new();
        if let Some(prev_key) = &old_key
            && prev_key != &new_key
        {
            if let Some(old_cache) = self.package_caches.remove(prev_key) {
                stale_published.extend(old_cache.published_uris);
            }
            self.uri_to_package.retain(|_, k| k != prev_key);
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
                if let Some(old_cache) = self.package_caches.remove(&obsolete) {
                    stale_published.extend(old_cache.published_uris);
                }
                self.uri_to_package.retain(|_, k| k != &obsolete);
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
        let (input, extras) = self.build_package_input(pkg_key, &self.open_docs, trigger_uri);
        let preferred_uris = build_preferred_uri_map(&self.open_docs);
        let standalone_target_uri =
            standalone_target_uri_for_key(pkg_key, &preferred_uris, trigger_uri);
        Arc::new(run_full_analysis_with_extras_and_scope(
            &input,
            SemaConfig {
                target: self.target,
            },
            &preferred_uris,
            &extras,
            standalone_target_uri,
            Some(&self.lint_config),
        ))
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
                },
            );
        }

        (snapshot, prev_published)
    }

    fn discover_package_root(&self, uri: &str) -> PackageRootKey {
        let Some(path) = file_uri_to_path(uri) else {
            return PackageRootKey::SingleDocument {
                uri: uri.to_string(),
            };
        };

        let Some(parent_dir) = path.parent() else {
            return PackageRootKey::SingleDocument {
                uri: uri.to_string(),
            };
        };

        let canon_doc_path = canonical_or_normalized(&path);
        if let Some((owner, _)) = module_loader::toolchain_manifest_member(&canon_doc_path) {
            return PackageRootKey::Toolchain { owner };
        }

        // 1. Walk ALL ancestors looking for a `[package]` `finch.toml`.
        //    Never stop early at `workspace_roots` (the user may have opened `src/`
        //    or a sibling Rust crate folder inside a Finch package), and skip
        //    virtual `[workspace]`-only manifests that do not declare `[package]`.
        let mut cursor = Some(parent_dir);
        while let Some(dir) = cursor {
            let manifest_path = dir.join("finch.toml");
            if manifest_path.is_file() && !is_workspace_only_manifest(&manifest_path) {
                let canon_dir = canonical_or_normalized(dir);
                let canon_manifest = canon_dir.join("finch.toml");
                let has_src_dir = canon_dir.join("src").is_dir();
                let source_root = if has_src_dir {
                    canon_dir.join("src")
                } else {
                    canon_dir.clone()
                };
                let within_src = canon_doc_path.starts_with(&source_root);
                let within_src_bin =
                    has_src_dir && canon_doc_path.starts_with(source_root.join("bin"));

                return match classify_manifest_file_scope(has_src_dir, within_src, within_src_bin) {
                    ManifestFileScope::PackageSource => PackageRootKey::Manifest {
                        manifest_dir: canon_dir,
                        manifest_path: canon_manifest,
                        source_root,
                        has_src_dir,
                    },
                    ManifestFileScope::StandaloneTarget => PackageRootKey::ManifestStandalone {
                        manifest_dir: canon_dir,
                        manifest_path: canon_manifest,
                        source_root,
                        canonical_file: canon_doc_path,
                    },
                };
            }
            cursor = dir.parent();
        }

        // 2. Manifestless directory classification:
        //    - Climb to an ancestor `up` ONLY if `up` is within workspace roots, has no
        //      `finch.toml`/`Cargo.toml`, is NOT a multi-entrypoint folder, AND a direct
        //      `.finch` file in `up` explicitly `import`s the child directory name.
        //    - If we did not climb, classify `parent_dir` using AST inspection of all direct
        //      `.finch` files (disk + open overlays): 2+ top-level `func main` files ->
        //      isolated `SingleFile` per script; <= 1 `func main` -> shared `Directory`.
        if parent_dir.is_dir() {
            let target_env = target_env_for(self.target);
            let canon_parent = canonical_or_normalized(parent_dir);

            // Never classify a filesystem root (`/` or drive root) as a multi-file package
            // directory — scanning `/` recursively would walk the entire machine.
            if canon_parent.parent().is_none() {
                return PackageRootKey::SingleFile {
                    canonical_file: canon_doc_path,
                };
            }

            let mut root = canon_parent.clone();

            while let Some(up) = root.parent() {
                // Never climb all the way into a filesystem root (`/`).
                if up.parent().is_none() {
                    break;
                }
                let up_buf = canonical_or_normalized(up);
                let within_ws = self.workspace_roots.is_empty()
                    || self.workspace_roots.iter().any(|r| up_buf.starts_with(r));
                if !within_ws {
                    break;
                }
                if dir_has_package_boundary_manifest(&up_buf) {
                    break;
                }
                let Some(child_name) = root.file_name().and_then(|s| s.to_str()) else {
                    break;
                };
                let up_summary = inspect_direct_finch_dir(&up_buf, &self.open_docs, target_env);
                if up_summary.file_count == 0 || up_summary.main_count >= 2 {
                    break;
                }
                if imports_reference_child_dir(&up_summary.imports, child_name) {
                    root = up_buf;
                } else {
                    break;
                }
            }

            let climbed_to_parent = root != canon_parent;
            let main_count = if climbed_to_parent {
                0
            } else {
                let summary = inspect_direct_finch_dir(&canon_parent, &self.open_docs, target_env);
                if summary.file_count == 0 {
                    return PackageRootKey::SingleDocument {
                        uri: uri.to_string(),
                    };
                }
                summary.main_count
            };

            return match classify_manifestless_dir(climbed_to_parent, main_count) {
                ManifestlessDirClass::StandaloneSingleFile => PackageRootKey::SingleFile {
                    canonical_file: canon_doc_path,
                },
                ManifestlessDirClass::SharedDirectory => {
                    PackageRootKey::Directory { root_dir: root }
                }
            };
        }

        PackageRootKey::SingleDocument {
            uri: uri.to_string(),
        }
    }

    fn build_package_input(
        &self,
        pkg_key: &PackageRootKey,
        overlays: &HashMap<String, OpenDocument>,
        trigger_uri: Option<&str>,
    ) -> (PackageInput, PackageLoadExtras) {
        match pkg_key {
            PackageRootKey::Manifest {
                manifest_dir,
                manifest_path,
                source_root,
                has_src_dir,
            } => self.build_manifest_package_input(
                manifest_dir,
                manifest_path,
                source_root,
                *has_src_dir,
                overlays,
                trigger_uri,
            ),
            PackageRootKey::ManifestStandalone {
                manifest_dir,
                manifest_path,
                source_root,
                canonical_file,
            } => self.build_manifest_standalone_input(
                manifest_dir,
                manifest_path,
                source_root,
                canonical_file,
                overlays,
                trigger_uri,
            ),
            PackageRootKey::Directory { root_dir } => {
                let pkg_name = "main".to_string();
                let mut input = load_bounded_directory_input(root_dir, &pkg_name, false);
                apply_overlays_to_package(root_dir, &pkg_name, false, &mut input, overlays);
                ensure_non_empty_package(&mut input, overlays, trigger_uri);
                (input, PackageLoadExtras::default())
            }
            PackageRootKey::Toolchain { owner } => {
                // Read overlays for each member, even when a different file
                // triggered this analysis. Never scan other logical modules.
                let files = module_loader::embedded_stdlib_sources(*owner)
                    .into_iter()
                    .flat_map(|(_, files)| files)
                    .map(|&(name, _)| {
                        read_single_file_source(&toolchain_path(name), overlays, None)
                    })
                    .collect();
                let input = PackageInput {
                    package_name: "main".into(),
                    root_module_name: "main".into(),
                    modules: vec![ModuleInput {
                        name: "main".into(),
                        package_name: None,
                        files,
                    }],
                    external_modules: vec![],
                };
                (input, PackageLoadExtras::default())
            }
            PackageRootKey::SingleFile { canonical_file } => {
                let (file_name, text) =
                    read_single_file_source(canonical_file, overlays, trigger_uri);
                (
                    PackageInput::single_file(file_name, text),
                    PackageLoadExtras::default(),
                )
            }
            PackageRootKey::SingleDocument { uri } => {
                let text = overlays
                    .get(uri)
                    .map(|d| d.text.clone())
                    .or_else(|| file_uri_to_path(uri).and_then(|p| fs::read_to_string(p).ok()))
                    .unwrap_or_default();
                let file_name = file_uri_to_path(uri)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| uri.clone());
                (
                    PackageInput::single_file(file_name, text),
                    PackageLoadExtras::default(),
                )
            }
        }
    }

    fn build_manifest_package_input(
        &self,
        manifest_dir: &Path,
        manifest_path: &Path,
        source_root: &Path,
        has_src_dir: bool,
        overlays: &HashMap<String, OpenDocument>,
        trigger_uri: Option<&str>,
    ) -> (PackageInput, PackageLoadExtras) {
        let mut extras = PackageLoadExtras::default();
        let parsed = FinchManifest::from_path(manifest_path, Some(self.target.canonical_triple()));
        let Ok((manifest, target)) = parsed else {
            let pkg_name = "main".to_string();
            let mut input = load_bounded_directory_input(source_root, &pkg_name, has_src_dir);
            apply_overlays_to_package(source_root, &pkg_name, has_src_dir, &mut input, overlays);
            ensure_non_empty_package(&mut input, overlays, trigger_uri);
            return (input, extras);
        };

        let pkg_name = manifest.package.name.clone();
        let mut input = load_bounded_directory_input(source_root, &pkg_name, has_src_dir);
        apply_overlays_to_package(source_root, &pkg_name, has_src_dir, &mut input, overlays);
        split_dual_bin_lib_package(source_root, &pkg_name, &mut input);

        // Load `[rust.*]` bindings via `finch-bindgen`, recording any errors and Rust source locations.
        load_rust_bindings(
            manifest_dir,
            manifest_path,
            &manifest,
            target,
            &mut input.external_modules,
            &mut extras,
        );

        // Load local path `[dependencies]` and `[dev-dependencies]` (including `{ workspace = true }`),
        // overlaying any open buffers in dependency packages too.
        let mut visited_deps = BTreeSet::new();
        visited_deps.insert(canonical_or_normalized(manifest_dir));
        let mut dep_ctx = DepLoadContext {
            target,
            overlays,
            visited: &mut visited_deps,
            modules_out: &mut input.modules,
            external_modules: &mut input.external_modules,
            extras: &mut extras,
        };
        load_local_dependencies(manifest_dir, &manifest, &mut dep_ctx, true);

        ensure_non_empty_package(&mut input, overlays, trigger_uri);
        (input, extras)
    }

    fn build_manifest_standalone_input(
        &self,
        manifest_dir: &Path,
        manifest_path: &Path,
        source_root: &Path,
        canonical_file: &Path,
        overlays: &HashMap<String, OpenDocument>,
        trigger_uri: Option<&str>,
    ) -> (PackageInput, PackageLoadExtras) {
        let mut extras = PackageLoadExtras::default();
        let (standalone_name, standalone_text) =
            read_single_file_source(canonical_file, overlays, trigger_uri);

        let parsed = FinchManifest::from_path(manifest_path, Some(self.target.canonical_triple()));
        let Ok((manifest, target)) = parsed else {
            return (
                PackageInput::single_file(standalone_name, standalone_text),
                extras,
            );
        };

        let pkg_name = manifest.package.name.clone();
        let standalone_mod_name = if pkg_name == "main" {
            "__standalone__".to_string()
        } else {
            "main".to_string()
        };

        let mut input = PackageInput {
            package_name: pkg_name.clone(),
            root_module_name: standalone_mod_name.clone(),
            modules: Vec::new(),
            external_modules: Vec::new(),
        };

        // Include the enclosing package's library modules from `src/` (excluding `src/bin/`
        // and `src/main.finch` when `src/lib.finch` is present) so scripts under `examples/`,
        // integration tests under `tests/`, and secondary binaries under `src/bin/` can
        // `import <pkg_name>` and its submodules with full live overlays!
        let mut lib_input = load_bounded_directory_input(source_root, &pkg_name, true);
        apply_overlays_to_package(source_root, &pkg_name, true, &mut lib_input, overlays);
        strip_bin_main_from_library_module(source_root, &pkg_name, &mut lib_input);
        input.modules.extend(lib_input.modules);

        // Load `[rust.*]` bindings from the enclosing manifest.
        load_rust_bindings(
            manifest_dir,
            manifest_path,
            &manifest,
            target,
            &mut input.external_modules,
            &mut extras,
        );

        // Load `[dependencies]` and `[dev-dependencies]` (including `{ workspace = true }`).
        let mut visited_deps = BTreeSet::new();
        visited_deps.insert(canonical_or_normalized(manifest_dir));
        let mut dep_ctx = DepLoadContext {
            target,
            overlays,
            visited: &mut visited_deps,
            modules_out: &mut input.modules,
            external_modules: &mut input.external_modules,
            extras: &mut extras,
        };
        load_local_dependencies(manifest_dir, &manifest, &mut dep_ctx, true);

        // Add the standalone target file itself as the isolated root module.
        input.modules.push(ModuleInput {
            name: standalone_mod_name,
            package_name: None,
            files: vec![(standalone_name, standalone_text)],
        });

        (input, extras)
    }
}

/// Extra metadata gathered while loading `[rust.*]` bindings from `finch.toml`.
#[derive(Debug, Default)]
pub struct PackageLoadExtras {
    /// Failed `[rust.<pkg>]` bindings (`rust_pkg -> diagnostic message`).
    pub rust_binding_errors: HashMap<String, String>,
    /// Location of `[rust.<pkg>]` in `finch.toml` (`rust_pkg -> Location`).
    pub rust_module_locations: HashMap<String, Location>,
    /// Exported opaque Rust type locations & docs (`(rust_pkg, finch_type_name) -> (Location, doc)`).
    pub rust_type_locations: HashMap<(String, String), (Location, Option<String>)>,
    /// Exported Rust function/method locations & docs keyed by unique C-ABI shim symbol.
    pub rust_func_locations: HashMap<String, (Location, Option<String>)>,
}

struct DepLoadContext<'a> {
    target: SupportedTarget,
    overlays: &'a HashMap<String, OpenDocument>,
    visited: &'a mut BTreeSet<PathBuf>,
    modules_out: &'a mut Vec<ModuleInput>,
    external_modules: &'a mut Vec<ExternalModuleSummary>,
    extras: &'a mut PackageLoadExtras,
}

fn load_rust_bindings(
    manifest_dir: &Path,
    manifest_path: &Path,
    manifest: &FinchManifest,
    target: SupportedTarget,
    external_modules: &mut Vec<ExternalModuleSummary>,
    extras: &mut PackageLoadExtras,
) {
    for (rust_pkg, rust_cfg) in &manifest.rust {
        if let Some(existing) = external_modules
            .iter_mut()
            .find(|m| m.is_rust_binding && m.module_name == *rust_pkg)
        {
            existing.declare_rust_import(&manifest.package.name);
            continue;
        }
        match generate_rust_external_module(manifest_dir, rust_pkg, rust_cfg, target) {
            Ok((binding, mut external)) => {
                external.declare_rust_import(&manifest.package.name);
                extras.rust_module_locations.insert(
                    rust_pkg.clone(),
                    locate_manifest_rust_section(manifest_path, rust_pkg),
                );
                index_rust_binding_locations(
                    manifest_dir,
                    rust_pkg,
                    rust_cfg,
                    &binding.summary,
                    extras,
                );
                external_modules.push(external);
            }
            Err(err) => {
                extras.rust_binding_errors.insert(
                    rust_pkg.clone(),
                    format!(
                        "failed to load `[rust.{rust_pkg}]` binding declared in `{}`: {err}",
                        manifest_path.display()
                    ),
                );
            }
        }
    }
}

fn find_enclosing_workspace(start_dir: &Path) -> Option<(PathBuf, WorkspaceSection)> {
    let mut cursor = Some(start_dir);
    while let Some(dir) = cursor {
        let candidate = dir.join("finch.toml");
        if candidate.is_file()
            && let Some(ws) = read_workspace_section_from_path(&candidate)
        {
            return Some((canonical_or_normalized(dir), ws));
        }
        cursor = dir.parent();
    }
    None
}

fn resolve_dep_dir(
    manifest_dir: &Path,
    dep_name: &str,
    dep_spec: &DependencySpec,
    enclosing_ws: Option<&(PathBuf, WorkspaceSection)>,
) -> Option<PathBuf> {
    let DependencySpec::Detailed(d) = dep_spec else {
        return None;
    };
    if let Some(rel_path) = &d.path {
        return Some(if rel_path.is_absolute() {
            rel_path.clone()
        } else {
            manifest_dir.join(rel_path)
        });
    }
    if d.workspace == Some(true)
        && let Some((ws_dir, ws)) = enclosing_ws
        && let Some(DependencySpec::Detailed(ws_dep)) = ws.dependencies.get(dep_name)
        && let Some(ws_path) = &ws_dep.path
    {
        return Some(if ws_path.is_absolute() {
            ws_path.clone()
        } else {
            ws_dir.join(ws_path)
        });
    }
    None
}

fn load_local_dependencies(
    manifest_dir: &Path,
    manifest: &FinchManifest,
    dep_ctx: &mut DepLoadContext<'_>,
    include_dev: bool,
) {
    let enclosing_ws = find_enclosing_workspace(manifest_dir);
    let all_deps = manifest
        .dependencies
        .iter()
        .chain(manifest.dev_dependencies.iter().filter(|_| include_dev));

    for (dep_name, dep_spec) in all_deps {
        let Some(dep_dir) =
            resolve_dep_dir(manifest_dir, dep_name, dep_spec, enclosing_ws.as_ref())
        else {
            continue;
        };
        if !dep_dir.is_dir() {
            continue;
        }

        let canon_dep = canonical_or_normalized(&dep_dir);
        if !dep_ctx.visited.insert(canon_dep.clone()) {
            continue;
        }

        let dep_manifest_path = canon_dep.join("finch.toml");
        let dep_manifest = if dep_manifest_path.is_file() {
            FinchManifest::from_path(&dep_manifest_path, Some(dep_ctx.target.canonical_triple()))
                .ok()
                .map(|(m, _)| m)
        } else {
            None
        };

        let dep_has_src = canon_dep.join("src").is_dir();
        let dep_src = if dep_has_src {
            canon_dep.join("src")
        } else {
            canon_dep.clone()
        };

        let dep_pkg_name = dep_manifest
            .as_ref()
            .map(|m| m.package.name.clone())
            .unwrap_or_else(|| dep_name.clone());

        let mut dep_input = load_bounded_directory_input(&dep_src, dep_name, dep_has_src);
        apply_overlays_to_package(
            &dep_src,
            dep_name,
            dep_has_src,
            &mut dep_input,
            dep_ctx.overlays,
        );
        strip_bin_main_from_library_module(&dep_src, dep_name, &mut dep_input);
        for mut m in dep_input.modules {
            m.package_name = Some(dep_pkg_name.clone());
            dep_ctx.modules_out.push(m);
        }

        if let Some(dm) = &dep_manifest {
            load_rust_bindings(
                &canon_dep,
                &dep_manifest_path,
                dm,
                dep_ctx.target,
                dep_ctx.external_modules,
                dep_ctx.extras,
            );
            load_local_dependencies(&canon_dep, dm, dep_ctx, false);
        }
    }
}

/// Applies all matching open in-memory document overlays onto `input`, replacing
/// on-disk contents and inserting unsaved new `.finch` files under `source_root`
/// (respecting sub-package boundaries so nested `finch.toml` / `Cargo.toml` / `src/bin`
/// files are never pulled into the wrong package).
fn apply_overlays_to_package(
    source_root: &Path,
    root_mod_name: &str,
    skip_root_bin_dir: bool,
    input: &mut PackageInput,
    overlays: &HashMap<String, OpenDocument>,
) {
    let canon_root = canonical_or_normalized(source_root);
    let mut matched_uris: HashSet<&str> = HashSet::new();

    for module in &mut input.modules {
        for (file_path_str, content) in &mut module.files {
            let disk_canon = canonical_or_normalized(Path::new(file_path_str));
            for doc in overlays.values() {
                let doc_matches = doc
                    .canonical_path
                    .as_ref()
                    .is_some_and(|cp| cp == &disk_canon)
                    || doc
                        .path
                        .as_ref()
                        .is_some_and(|p| p == Path::new(file_path_str));
                if doc_matches {
                    *content = doc.text.clone();
                    matched_uris.insert(doc.uri.as_str());
                    break;
                }
            }
        }
    }

    // Insert any open `.finch` files under `source_root` that don't exist on disk yet,
    // without crossing nested `finch.toml`/`Cargo.toml`/ignored directory boundaries.
    for doc in overlays.values() {
        if matched_uris.contains(doc.uri.as_str()) {
            continue;
        }
        let Some(doc_canon) = &doc.canonical_path else {
            continue;
        };
        if doc_canon.extension().and_then(|e| e.to_str()) != Some("finch") {
            continue;
        }
        let Ok(rel) = doc_canon.strip_prefix(&canon_root) else {
            continue;
        };
        if relative_path_crosses_boundary(&canon_root, rel, skip_root_bin_dir) {
            continue;
        }
        let mod_name = module_name_for_relative_path(root_mod_name, rel);
        let file_display = doc.path.as_ref().unwrap_or(doc_canon).display().to_string();

        if let Some(existing_mod) = input.modules.iter_mut().find(|m| m.name == mod_name) {
            existing_mod.files.push((file_display, doc.text.clone()));
        } else {
            input.modules.push(ModuleInput {
                name: mod_name,
                package_name: None,
                files: vec![(file_display, doc.text.clone())],
            });
        }
    }
}

/// Removes `src/main.finch` from a package's library module when `src/lib.finch` is
/// also present, so external standalone targets (`examples/*.finch`, `tests/*.finch`,
/// `src/bin/*.finch`) and downstream dependents import the library cleanly without
/// colliding on `func main()`.
fn strip_bin_main_from_library_module(
    source_root: &Path,
    pkg_name: &str,
    input: &mut PackageInput,
) {
    let canon_lib = canonical_or_normalized(&source_root.join("lib.finch"));
    let canon_main = canonical_or_normalized(&source_root.join("main.finch"));
    let Some(lib_mod) = input.modules.iter_mut().find(|m| m.name == pkg_name) else {
        return;
    };
    let has_lib = lib_mod
        .files
        .iter()
        .any(|(p, _)| canonical_or_normalized(Path::new(p)) == canon_lib);
    if has_lib {
        lib_mod
            .files
            .retain(|(p, _)| canonical_or_normalized(Path::new(p)) != canon_main);
    }
}

/// When a package defines BOTH `src/lib.finch` and `src/main.finch` (and its
/// package name is not `"main"`), separates `src/main.finch` into the binary root
/// module `"main"` so `main.finch` can cleanly `import <pkg_name>` without
/// triggering a self-import error (matching `finch-pkg` target layout).
fn split_dual_bin_lib_package(source_root: &Path, pkg_name: &str, input: &mut PackageInput) {
    if pkg_name == "main" {
        return;
    }
    let canon_lib = canonical_or_normalized(&source_root.join("lib.finch"));
    let canon_main = canonical_or_normalized(&source_root.join("main.finch"));

    let Some(lib_mod) = input.modules.iter_mut().find(|m| m.name == pkg_name) else {
        return;
    };
    let has_lib = lib_mod
        .files
        .iter()
        .any(|(p, _)| canonical_or_normalized(Path::new(p)) == canon_lib);
    let main_idx = lib_mod
        .files
        .iter()
        .position(|(p, _)| canonical_or_normalized(Path::new(p)) == canon_main);

    if has_lib && let Some(idx) = main_idx {
        let main_entry = lib_mod.files.remove(idx);
        input.root_module_name = "main".to_string();
        input.modules.push(ModuleInput {
            name: "main".to_string(),
            package_name: None,
            files: vec![main_entry],
        });
    }
}

fn ensure_non_empty_package(
    input: &mut PackageInput,
    overlays: &HashMap<String, OpenDocument>,
    trigger_uri: Option<&str>,
) {
    if !input.modules.is_empty() {
        return;
    }
    if let Some(uri) = trigger_uri
        && let Some(doc) = overlays.get(uri)
    {
        let name = doc
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| uri.to_string());
        input.modules.push(ModuleInput {
            name: input.root_module_name.clone(),
            package_name: None,
            files: vec![(name, doc.text.clone())],
        });
    }
}

fn module_name_for_relative_path(root_mod_name: &str, rel_file: &Path) -> String {
    let Some(parent) = rel_file.parent() else {
        return root_mod_name.to_string();
    };
    let mut segments = Vec::new();
    for comp in parent.components() {
        if let Some(seg) = comp.as_os_str().to_str()
            && !seg.is_empty()
            && seg != "."
        {
            segments.push(seg.to_string());
        }
    }
    if segments.is_empty() {
        return root_mod_name.to_string();
    }
    if root_mod_name.is_empty() || root_mod_name == "main" {
        segments.join(".")
    } else {
        format!("{root_mod_name}.{}", segments.join("."))
    }
}

/// Bounded directory loader that applies Finch's directory-as-module rule WITHOUT
/// ever descending into nested packages (`finch.toml`), Rust crates (`Cargo.toml`),
/// hidden directories (`.git`, `.finch-cache`), `target/`, `node_modules/`, or
/// (for `[package]` `src/` trees) secondary binary folders (`src/bin/`).
const MAX_BOUNDED_MODULE_DEPTH: usize = 16;
const MAX_BOUNDED_MODULE_DIRS: usize = 512;

fn load_bounded_directory_input(
    root_dir: &Path,
    package_name: &str,
    skip_root_bin_dir: bool,
) -> PackageInput {
    let mut modules = Vec::new();
    let mut visited_dirs = 0usize;
    let _ = collect_bounded_dir_modules(
        root_dir,
        package_name,
        0,
        skip_root_bin_dir,
        &mut visited_dirs,
        &mut modules,
    );
    PackageInput {
        package_name: package_name.to_string(),
        root_module_name: package_name.to_string(),
        modules,
        external_modules: Vec::new(),
    }
}

fn collect_bounded_dir_modules(
    dir: &Path,
    mod_name: &str,
    depth: usize,
    skip_root_bin_dir: bool,
    visited_dirs: &mut usize,
    out: &mut Vec<ModuleInput>,
) -> std::io::Result<()> {
    if depth > MAX_BOUNDED_MODULE_DEPTH || *visited_dirs >= MAX_BOUNDED_MODULE_DIRS {
        return Ok(());
    }
    *visited_dirs += 1;

    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                && !is_ignored_module_subdir_name(&name)
                && !(depth == 0 && skip_root_bin_dir && name == "bin")
                && !dir_has_package_boundary_manifest(&path)
            {
                subdirs.push((path, name));
            }
        } else if file_type.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("finch")
            && let Ok(content) = fs::read_to_string(&path)
        {
            files.push((path.display().to_string(), content));
        }
    }

    if !files.is_empty() {
        out.push(ModuleInput {
            name: mod_name.to_string(),
            package_name: None,
            files,
        });
    }

    for (sub_path, sub_name) in subdirs {
        let child_mod = if mod_name.is_empty() || mod_name == "main" {
            sub_name
        } else {
            format!("{mod_name}.{sub_name}")
        };
        let _ =
            collect_bounded_dir_modules(&sub_path, &child_mod, depth + 1, false, visited_dirs, out);
    }

    Ok(())
}

fn dir_has_package_boundary_manifest(dir: &Path) -> bool {
    dir.join("finch.toml").is_file() || dir.join("Cargo.toml").is_file()
}

fn relative_path_crosses_boundary(
    canon_root: &Path,
    rel_file: &Path,
    skip_root_bin_dir: bool,
) -> bool {
    let Some(parent) = rel_file.parent() else {
        return false;
    };
    let mut cur = canon_root.to_path_buf();
    for (idx, comp) in parent.components().enumerate() {
        let Some(seg) = comp.as_os_str().to_str() else {
            return true;
        };
        if seg.is_empty() || seg == "." {
            continue;
        }
        if is_ignored_module_subdir_name(seg) {
            return true;
        }
        if idx == 0 && skip_root_bin_dir && seg == "bin" {
            return true;
        }
        cur.push(seg);
        if dir_has_package_boundary_manifest(&cur) {
            return true;
        }
    }
    false
}

struct DirectFinchDirSummary {
    file_count: usize,
    main_count: usize,
    imports: Vec<Vec<String>>,
}

/// Inspects all `.finch` files directly in `dir` (merging disk files with open in-memory
/// document overlays) using `finch-syntax` to count top-level `func main` definitions and
/// extract exact `import` paths.
fn inspect_direct_finch_dir(
    dir: &Path,
    overlays: &HashMap<String, OpenDocument>,
    target: TargetEnv<'_>,
) -> DirectFinchDirSummary {
    let canon_dir = canonical_or_normalized(dir);
    let mut sources: BTreeMap<PathBuf, String> = BTreeMap::new();

    if let Ok(read_dir) = fs::read_dir(&canon_dir) {
        for entry in read_dir.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some("finch")
                && let Ok(text) = fs::read_to_string(&p)
            {
                sources.insert(canonical_or_normalized(&p), text);
            }
        }
    }

    for doc in overlays.values() {
        let Some(cp) = &doc.canonical_path else {
            continue;
        };
        if cp.extension().and_then(|e| e.to_str()) != Some("finch") {
            continue;
        }
        if cp.parent() == Some(canon_dir.as_path()) {
            sources.insert(cp.clone(), doc.text.clone());
        }
    }

    let mut main_count = 0usize;
    let mut imports = Vec::new();
    for text in sources.values() {
        let mut bag = DiagnosticBag::new();
        let sf = finch_syntax::parse_with_target(FileId::new(0), text, target, &mut bag);
        let mut file_has_main = false;
        for decl in &sf.decls {
            match &decl.kind {
                DeclKind::Func(f) if !f.is_test && f.name.name == "main" => {
                    file_has_main = true;
                }
                DeclKind::Import(imp) => {
                    let segs: Vec<String> =
                        imp.path.segments.iter().map(|s| s.name.clone()).collect();
                    if !segs.is_empty() {
                        imports.push(segs);
                    }
                }
                _ => {}
            }
        }
        if file_has_main {
            main_count += 1;
        }
    }

    DirectFinchDirSummary {
        file_count: sources.len(),
        main_count,
        imports,
    }
}

/// Embedded source names are relative to the toolchain, regardless of
/// which project directory started the editor.
fn toolchain_path(name: &str) -> PathBuf {
    canonical_or_normalized(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(name),
    )
}

fn read_single_file_source(
    canonical_file: &Path,
    overlays: &HashMap<String, OpenDocument>,
    trigger_uri: Option<&str>,
) -> (String, String) {
    if let Some(uri) = trigger_uri
        && let Some(doc) = overlays.get(uri)
    {
        let name = doc
            .path
            .as_ref()
            .unwrap_or(&canonical_file.to_path_buf())
            .display()
            .to_string();
        return (name, doc.text.clone());
    }
    for doc in overlays.values() {
        if doc.canonical_path.as_deref() == Some(canonical_file) {
            let name = doc
                .path
                .as_deref()
                .unwrap_or(canonical_file)
                .display()
                .to_string();
            return (name, doc.text.clone());
        }
    }
    let text = fs::read_to_string(canonical_file).unwrap_or_default();
    (canonical_file.display().to_string(), text)
}

fn standalone_target_uri_for_key(
    pkg_key: &PackageRootKey,
    preferred_uris: &HashMap<PathBuf, String>,
    trigger_uri: Option<&str>,
) -> Option<String> {
    match pkg_key {
        PackageRootKey::SingleDocument { uri } => Some(uri.clone()),
        PackageRootKey::SingleFile { canonical_file }
        | PackageRootKey::ManifestStandalone { canonical_file, .. } => trigger_uri
            .map(ToString::to_string)
            .or_else(|| preferred_uris.get(canonical_file).cloned())
            .or_else(|| Some(path_to_file_uri(canonical_file))),
        PackageRootKey::Manifest { .. }
        | PackageRootKey::Directory { .. }
        | PackageRootKey::Toolchain { .. } => None,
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

fn build_preferred_uri_map(overlays: &HashMap<String, OpenDocument>) -> HashMap<PathBuf, String> {
    let mut map = HashMap::new();
    for doc in overlays.values() {
        if let Some(cp) = &doc.canonical_path {
            map.insert(cp.clone(), doc.uri.clone());
        }
    }
    map
}

/// Keep declarations, typed bodies and parsed files for editor queries.
pub fn run_full_analysis(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
) -> AnalysisSnapshot {
    run_full_analysis_with_extras(input, config, preferred_uris, &PackageLoadExtras::default())
}

/// Run semantic analysis with loaded Rust FFI binding
/// metadata and error records attached to the resulting [`AnalysisSnapshot`].
pub fn run_full_analysis_with_extras(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
    extras: &PackageLoadExtras,
) -> AnalysisSnapshot {
    run_full_analysis_with_extras_and_scope(
        input,
        config,
        preferred_uris,
        extras,
        None,
        Some(&finch_lint::LintConfig::default()),
    )
}

fn run_full_analysis_with_extras_and_scope(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
    extras: &PackageLoadExtras,
    standalone_target_uri: Option<String>,
    lint_config: Option<&finch_lint::LintConfig>,
) -> AnalysisSnapshot {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);

    let loaded = module_loader::load_editor_package(input, target_env, &mut bag);
    let PackageAnalysis {
        ctx,
        modules: hir_modules,
    } = analyze_loaded_package(&loaded, &mut bag);

    // Analysis only borrows the syntax trees, so the snapshot can own them.
    let mut ast_files = HashMap::new();
    let mut doc_comments = HashMap::new();
    let mut file_to_module = HashMap::new();
    for (mid, module) in loaded.modules {
        for file in module.files {
            file_to_module.insert(file.file, mid);
            collect_doc_comments_from_ast(&file, &mut doc_comments);
            ast_files.insert(file.file, file);
        }
    }

    // Surface any `[rust.<pkg>]` bindgen errors directly on `import <pkg>` statements
    // instead of leaving only a generic unknown-module error.
    if !extras.rust_binding_errors.is_empty() {
        for ast_file in ast_files.values() {
            for decl in &ast_file.decls {
                if let DeclKind::Import(imp) = &decl.kind
                    && let Some(root_seg) = imp.path.segments.first()
                    && let Some(err_msg) = extras.rust_binding_errors.get(&root_seg.name)
                {
                    bag.emit(
                        Diagnostic::error(err_msg.clone())
                            .with_code("E0901")
                            .with_primary_label(
                                imp.path.span,
                                format!("`[rust.{}]` failed to load", root_seg.name),
                            ),
                    );
                }
            }
        }
    }

    // Index external Rust FFI module/type/function declaration locations & doc comments.
    let mut external_module_locations: HashMap<ModuleId, Location> = HashMap::new();
    let mut external_def_locations: HashMap<DefId, Location> = HashMap::new();
    let mut external_def_docs: HashMap<DefId, String> = HashMap::new();

    for (&mid, scope) in &ctx.modules {
        if let Some(loc) = extras.rust_module_locations.get(&scope.name) {
            external_module_locations.insert(mid, loc.clone());
        }
    }
    for (&def_id, op) in &ctx.opaques {
        if let Some(scope) = ctx.modules.get(&op.module_id)
            && let Some((loc, doc)) = extras
                .rust_type_locations
                .get(&(scope.name.clone(), op.name.clone()))
        {
            external_def_locations.insert(def_id, loc.clone());
            if let Some(d) = doc {
                external_def_docs.insert(def_id, d.clone());
            }
        }
    }
    for (&def_id, func_sig) in &ctx.funcs {
        if let Some(c_sym) = &func_sig.ffi_c_symbol
            && let Some((loc, doc)) = extras.rust_func_locations.get(c_sym)
        {
            external_def_locations.insert(def_id, loc.clone());
            if let Some(d) = doc {
                external_def_docs.insert(def_id, d.clone());
            }
        }
    }

    // Build URI <-> FileId maps from `loaded.source_map`.
    let mut uri_to_file = HashMap::new();
    let mut file_to_uri = HashMap::new();
    let mut canonical_to_file = HashMap::new();
    let mut embedded_stdlib_files = HashSet::new();

    for sf in loaded.source_map.files() {
        let fid = sf.id();
        let raw_name = sf.name();
        let is_embedded_std = raw_name.starts_with("stdlib/") && !Path::new(raw_name).is_absolute();
        if is_embedded_std {
            embedded_stdlib_files.insert(fid);
        }

        let (default_uri, maybe_path) = if raw_name
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
        {
            (raw_name.to_string(), file_uri_to_path(raw_name))
        } else if raw_name.contains("://") || raw_name.starts_with("untitled:") {
            (raw_name.to_string(), None)
        } else {
            let p = if is_embedded_std {
                toolchain_path(raw_name)
            } else {
                PathBuf::from(raw_name)
            };
            (path_to_file_uri(&p), Some(p))
        };

        let mut uri = default_uri.clone();
        if let Some(p) = &maybe_path {
            let canon = canonical_or_normalized(p);
            if let Some(client_uri) = preferred_uris.get(&canon) {
                uri = client_uri.clone();
            }
            let canon_uri = path_to_file_uri(&canon);
            uri_to_file.insert(canon_uri, fid);
            canonical_to_file.insert(canon, fid);
        }
        uri_to_file.insert(default_uri, fid);
        uri_to_file.insert(uri.clone(), fid);
        file_to_uri.insert(fid, uri);
    }

    let mut lints = finch_lint::LintAnalysis::default();
    if let Some(lint_config) = lint_config
        && !bag.has_errors()
    {
        // Keep dependencies and the embedded standard library available for
        // resolution without publishing suggestions against their sources.
        let names: HashSet<_> = input
            .modules
            .iter()
            .filter(|m| {
                m.package_name
                    .as_ref()
                    .is_none_or(|name| name == &input.package_name)
            })
            .flat_map(|m| m.files.iter().map(|(name, _)| name.as_str()))
            .collect();
        let selected = loaded
            .source_map
            .files()
            .iter()
            .filter(|file| {
                names.contains(file.name()) && !embedded_stdlib_files.contains(&file.id())
            })
            .filter(|file| {
                standalone_target_uri
                    .as_ref()
                    .is_none_or(|uri| file_to_uri.get(&file.id()) == Some(uri))
            })
            .filter_map(|file| ast_files.get(&file.id()));
        lints = finch_lint::analyze_modules(
            &hir_modules,
            &loaded.source_map,
            &lint_config.clone().with_target(config.target),
            selected,
        );
        if standalone_target_uri.is_some() {
            // The file may supply an import to an unchecked sibling.
            lints
                .fixes
                .retain(|fix| fix.code != finch_lint::LintCode::L0015);
        }
    }
    bag.sort_deterministic();

    AnalysisSnapshot {
        lints,
        source_map: loaded.source_map,
        diagnostics: bag,
        hir_modules,
        ctx,
        ast_files,
        doc_comments,
        uri_to_file,
        file_to_uri,
        file_to_module,
        canonical_to_file,
        external_module_locations,
        external_def_locations,
        external_def_docs,
        standalone_target_uri,
        embedded_stdlib_files,
    }
}

fn collect_doc_comments_from_ast(sf: &ast::SourceFile, out: &mut HashMap<Span, String>) {
    for decl in &sf.decls {
        if let Some(doc) = &decl.doc {
            out.insert(decl.span, doc.clone());
        }
        match &decl.kind {
            DeclKind::Func(f) => {
                if let Some(doc) = f.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(f.span, doc.clone());
                    out.insert(f.name.span, doc.clone());
                }
            }
            DeclKind::Struct(s) => {
                if let Some(doc) = s.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(s.span, doc.clone());
                    out.insert(s.name.span, doc.clone());
                }
                for field in &s.fields {
                    if let Some(doc) = &field.doc {
                        out.insert(field.span, doc.clone());
                        out.insert(field.name.span, doc.clone());
                    }
                }
                for prop in &s.computed_props {
                    if let Some(doc) = &prop.doc {
                        out.insert(prop.span, doc.clone());
                        out.insert(prop.name.span, doc.clone());
                    }
                }
            }
            DeclKind::Class(c) => {
                if let Some(doc) = c.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(c.span, doc.clone());
                    out.insert(c.name.span, doc.clone());
                }
                for field in &c.fields {
                    if let Some(doc) = &field.doc {
                        out.insert(field.span, doc.clone());
                        out.insert(field.name.span, doc.clone());
                    }
                }
                for prop in &c.computed_props {
                    if let Some(doc) = &prop.doc {
                        out.insert(prop.span, doc.clone());
                        out.insert(prop.name.span, doc.clone());
                    }
                }
            }
            DeclKind::Enum(e) => {
                if let Some(doc) = e.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(e.span, doc.clone());
                    out.insert(e.name.span, doc.clone());
                }
                for case in &e.cases {
                    if let Some(doc) = &case.doc {
                        out.insert(case.span, doc.clone());
                        out.insert(case.name.span, doc.clone());
                    }
                }
            }
            DeclKind::Trait(t) => {
                if let Some(doc) = t.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(t.span, doc.clone());
                    out.insert(t.name.span, doc.clone());
                }
                for assoc in &t.assoc_types {
                    if let Some(doc) = &assoc.doc {
                        out.insert(assoc.span, doc.clone());
                        out.insert(assoc.name.span, doc.clone());
                    }
                }
                for m in &t.methods {
                    if let Some(doc) = &m.doc {
                        out.insert(m.span, doc.clone());
                        out.insert(m.name.span, doc.clone());
                    }
                }
            }
            DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ImplItem::Init(init) => {
                            if let Some(doc) = &init.doc {
                                out.insert(init.span, doc.clone());
                            }
                        }
                        ImplItem::Method(m) => {
                            if let Some(doc) = &m.doc {
                                out.insert(m.span, doc.clone());
                                out.insert(m.name.span, doc.clone());
                            }
                        }
                    }
                }
            }
            DeclKind::TypeAlias(ta) => {
                if let Some(doc) = ta.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(ta.span, doc.clone());
                    out.insert(ta.name.span, doc.clone());
                }
            }
            DeclKind::ModuleLet(ml) => {
                if let Some(doc) = ml.doc.as_ref().or(decl.doc.as_ref()) {
                    out.insert(ml.span, doc.clone());
                    out.insert(ml.name.span, doc.clone());
                }
            }
            DeclKind::Import(_) | DeclKind::Error => {}
        }
    }
}

fn host_supported_target() -> SupportedTarget {
    SupportedTarget::host().unwrap_or(SupportedTarget::MacOsArm64)
}

// ---------------------------------------------------------------------------
// External Rust FFI Declaration Locator (`finch.toml` + `src/**/*.rs`)
// ---------------------------------------------------------------------------

fn locate_manifest_rust_section(manifest_path: &Path, rust_pkg: &str) -> Location {
    let uri = path_to_file_uri(&canonical_or_normalized(manifest_path));
    let header = format!("[rust.{rust_pkg}]");
    if let Ok(content) = fs::read_to_string(manifest_path) {
        for (line_idx, line) in content.lines().enumerate() {
            if let Some(col_bytes) = line.find(&header) {
                let start_col = line
                    .get(..col_bytes)
                    .map_or(0, |s| s.encode_utf16().count()) as u32;
                let end_col = start_col.saturating_add(header.encode_utf16().count() as u32);
                return Location {
                    uri,
                    range: Range::new(
                        Position::new(line_idx as u32, start_col),
                        Position::new(line_idx as u32, end_col),
                    ),
                };
            }
        }
    }
    Location {
        uri,
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
    }
}

#[derive(Default)]
struct RustDeclIndex {
    types: HashMap<String, (Location, Option<String>)>,
    free_funcs: HashMap<String, (Location, Option<String>)>,
    methods: HashMap<(String, String), (Location, Option<String>)>,
}

fn index_rust_binding_locations(
    manifest_dir: &Path,
    rust_pkg: &str,
    rust_cfg: &RustPackageConfig,
    summary: &BindingPackageSummary,
    extras: &mut PackageLoadExtras,
) {
    let Some(raw_dir) = rust_cfg.adapter.as_deref().or(rust_cfg.path.as_deref()) else {
        return;
    };
    let crate_dir = if raw_dir.is_absolute() {
        raw_dir.to_path_buf()
    } else {
        manifest_dir.join(raw_dir)
    };
    let src_dir = if crate_dir.join("src").is_dir() {
        crate_dir.join("src")
    } else {
        crate_dir
    };

    let mut rs_files = Vec::new();
    collect_rs_files_sorted(&src_dir, &mut rs_files);

    let mut index = RustDeclIndex::default();
    for rs_path in &rs_files {
        if let Ok(content) = fs::read_to_string(rs_path) {
            let uri = path_to_file_uri(&canonical_or_normalized(rs_path));
            scan_rust_source_decls(&uri, &content, &mut index);
        }
    }

    for ty in &summary.types {
        let short_name = ty.rust_path.rsplit("::").next().unwrap_or(&ty.rust_path);
        if let Some(entry) = index.types.get(short_name) {
            extras
                .rust_type_locations
                .insert((rust_pkg.to_string(), ty.finch_name.clone()), entry.clone());
        }
    }

    for func in &summary.functions {
        let loc_opt = if let Some((owner_raw, method_name)) = func.rust_path.rsplit_once("::") {
            let owner_short = owner_raw.rsplit("::").next().unwrap_or(owner_raw);
            index
                .methods
                .get(&(owner_short.to_string(), method_name.to_string()))
                .or_else(|| index.free_funcs.get(method_name))
        } else {
            index.free_funcs.get(&func.rust_path)
        };
        if let Some(entry) = loc_opt {
            extras
                .rust_func_locations
                .insert(func.c_symbol.clone(), entry.clone());
        }
    }
}

fn collect_rs_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    // Visit `lib.rs` first so primary re-exports/declarations take priority.
    let mut subdirs = Vec::new();
    let mut other_rs = Vec::new();
    for p in paths {
        if p.is_dir() {
            if p.file_name().and_then(|s| s.to_str()) != Some("target") {
                subdirs.push(p);
            }
        } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
            if p.file_name().and_then(|s| s.to_str()) == Some("lib.rs") {
                out.push(p);
            } else {
                other_rs.push(p);
            }
        }
    }
    out.extend(other_rs);
    for sub in subdirs {
        collect_rs_files_sorted(&sub, out);
    }
}

fn scan_rust_source_decls(uri: &str, content: &str, index: &mut RustDeclIndex) {
    let mut pending_docs: Vec<String> = Vec::new();
    let mut brace_depth: usize = 0;
    let mut current_impl: Option<(String, usize)> = None;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if let Some(doc) = trimmed.strip_prefix("///") {
            pending_docs.push(doc.strip_prefix(' ').unwrap_or(doc).to_string());
            continue;
        }
        if trimmed.starts_with("#[") {
            continue;
        }

        let doc_opt = if pending_docs.is_empty() {
            None
        } else {
            Some(pending_docs.join("\n"))
        };

        // Detect `impl <Type>` blocks (inherent impls without `for`).
        if current_impl.is_none()
            && let Some(impl_ty) = parse_rust_inherent_impl_owner(trimmed)
        {
            let opens = raw_line.bytes().filter(|&b| b == b'{').count();
            let closes = raw_line.bytes().filter(|&b| b == b'}').count();
            if opens > closes {
                current_impl = Some((impl_ty, brace_depth));
            }
            brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
            pending_docs.clear();
            continue;
        }

        // Detect `struct <Name>` / `enum <Name>` at top/module scope.
        if current_impl.is_none()
            && let Some((name, col_bytes)) = find_rust_decl_name(raw_line, "struct ")
                .or_else(|| find_rust_decl_name(raw_line, "enum "))
        {
            let loc = make_ident_location(uri, raw_line, line_idx, col_bytes, &name);
            index.types.entry(name).or_insert((loc, doc_opt));
            pending_docs.clear();
        } else if let Some((name, col_bytes)) = find_rust_decl_name(raw_line, "fn ") {
            let loc = make_ident_location(uri, raw_line, line_idx, col_bytes, &name);
            if let Some((owner, _)) = &current_impl {
                index
                    .methods
                    .entry((owner.clone(), name))
                    .or_insert((loc, doc_opt));
            } else {
                index.free_funcs.entry(name).or_insert((loc, doc_opt));
            }
            pending_docs.clear();
        } else if !trimmed.is_empty() && !trimmed.starts_with("//") {
            pending_docs.clear();
        }

        let opens = raw_line.bytes().filter(|&b| b == b'{').count();
        let closes = raw_line.bytes().filter(|&b| b == b'}').count();
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        if let Some((_, enter_depth)) = &current_impl
            && brace_depth <= *enter_depth
        {
            current_impl = None;
        }
    }
}

fn parse_rust_inherent_impl_owner(trimmed: &str) -> Option<String> {
    let after = trimmed.strip_prefix("impl")?.trim_start();
    // Skip optional generic parameter list `impl<...>`
    let rest = if let Some(after_lt) = after.strip_prefix('<') {
        let close = after_lt.find('>')?;
        after_lt.get(close + 1..)?.trim_start()
    } else {
        after
    };
    // Trait impls (`impl Trait for Type`) are not inherent method blocks.
    if rest.contains(" for ") {
        return None;
    }
    let head = rest.split(['{', '<', ' ', '\t']).next()?;
    let short = head.rsplit("::").next().unwrap_or(head);
    if !short.is_empty()
        && short
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(short.to_string())
    } else {
        None
    }
}

fn find_rust_decl_name(raw_line: &str, keyword_with_space: &str) -> Option<(String, usize)> {
    let trimmed = raw_line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let kw_pos = raw_line.find(keyword_with_space)?;
    // Ensure keyword is at word boundary (start of line or preceded by whitespace).
    if kw_pos > 0
        && !raw_line
            .as_bytes()
            .get(kw_pos - 1)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let after_kw_start = kw_pos + keyword_with_space.len();
    let after_kw = raw_line.get(after_kw_start..)?;
    let ws_len = after_kw.len() - after_kw.trim_start().len();
    let ident_start = after_kw_start + ws_len;
    let ident_slice = raw_line.get(ident_start..)?;
    let ident_len = ident_slice
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if ident_len == 0 {
        return None;
    }
    let name = ident_slice.get(..ident_len)?.to_string();
    Some((name, ident_start))
}

fn make_ident_location(
    uri: &str,
    raw_line: &str,
    line_idx: usize,
    col_bytes: usize,
    ident: &str,
) -> Location {
    let start_col = raw_line
        .get(..col_bytes)
        .map_or(0, |s| s.encode_utf16().count()) as u32;
    let end_col = start_col.saturating_add(ident.encode_utf16().count() as u32);
    Location {
        uri: uri.to_string(),
        range: Range::new(
            Position::new(line_idx as u32, start_col),
            Position::new(line_idx as u32, end_col),
        ),
    }
}
