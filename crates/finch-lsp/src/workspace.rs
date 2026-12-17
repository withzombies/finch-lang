//! Open-document overlay manager, package discovery (`finch.toml` / directory-as-module),
//! `finch-bindgen` external summary loader, and cached semantic analysis snapshots.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use finch_abi::SupportedTarget;
use finch_bindgen::{DependencySpec, FinchManifest, generate_rust_external_module};
use finch_diagnostics::{DiagnosticBag, FileId, Span};
use finch_sema::collect::SemaContext;
use finch_sema::{
    DefId, ExternalModuleSummary, ModuleId, ModuleInput, PackageInput, SemaConfig, SemaOutput,
    TypedPackage, closures, collect, derive, exit_check, infer, isolation, load_directory_input,
    module_loader, traits,
};
use finch_syntax::TargetEnv;
use finch_syntax::ast::{self, DeclKind, ImplItem};

use crate::position::{apply_range_edit, file_uri_to_path, path_to_file_uri};
use crate::protocol::TextDocumentContentChangeEvent;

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
    pub sema: SemaOutput,
    pub ctx: SemaContext,
    pub ast_files: HashMap<FileId, ast::SourceFile>,
    /// Map from declaration/member span to its attached `///` doc comment.
    pub doc_comments: HashMap<Span, String>,
    pub uri_to_file: HashMap<String, FileId>,
    pub file_to_uri: HashMap<FileId, String>,
    pub file_to_module: HashMap<FileId, ModuleId>,
    pub canonical_to_file: HashMap<PathBuf, FileId>,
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

/// Discovered package root for a document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PackageRootKey {
    Manifest {
        manifest_dir: PathBuf,
        manifest_path: PathBuf,
        source_root: PathBuf,
    },
    Directory {
        root_dir: PathBuf,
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

        // If the closed file was a standalone document, clear its diagnostics and drop cache.
        if matches!(pkg_key, PackageRootKey::SingleDocument { .. }) {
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

        let input = self.build_package_input(&pkg_key, &overlay_docs, Some(uri));
        let preferred_uris = build_preferred_uri_map(&overlay_docs);
        Some(run_full_analysis(
            &input,
            SemaConfig {
                target: self.target,
            },
            &preferred_uris,
        ))
    }

    fn reanalyze_for_uri(&mut self, uri: &str) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let pkg_key = self.discover_package_root(uri);
        self.uri_to_package.insert(uri.to_string(), pkg_key.clone());
        self.analyze_package_key(&pkg_key, Some(uri))
    }

    fn analyze_package_key(
        &mut self,
        pkg_key: &PackageRootKey,
        trigger_uri: Option<&str>,
    ) -> (Arc<AnalysisSnapshot>, HashSet<String>) {
        let input = self.build_package_input(pkg_key, &self.open_docs, trigger_uri);
        let preferred_uris = build_preferred_uri_map(&self.open_docs);
        let snapshot = Arc::new(run_full_analysis(
            &input,
            SemaConfig {
                target: self.target,
            },
            &preferred_uris,
        ));

        // Map all URIs discovered in this package to this package key.
        for file_uri in snapshot.file_to_uri.values() {
            self.uri_to_package
                .insert(file_uri.clone(), pkg_key.clone());
        }

        let is_good = snapshot.sema.is_ok();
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

        // 1. Walk ancestors looking for `finch.toml`.
        let mut cursor = Some(parent_dir);
        while let Some(dir) = cursor {
            let manifest_path = dir.join("finch.toml");
            if manifest_path.is_file() {
                let canon_dir = canonical_or_normalized(dir);
                let canon_manifest = canon_dir.join("finch.toml");
                let source_root = if canon_dir.join("src").is_dir() {
                    canon_dir.join("src")
                } else {
                    canon_dir.clone()
                };
                return PackageRootKey::Manifest {
                    manifest_dir: canon_dir,
                    manifest_path: canon_manifest,
                    source_root,
                };
            }
            // Stop walking above a configured workspace root if we reached it.
            let canon_cur = canonical_or_normalized(dir);
            if self.workspace_roots.iter().any(|r| r == &canon_cur) {
                break;
            }
            cursor = dir.parent();
        }

        // 2. If parent directory exists on disk, find the enclosing directory-as-module root.
        if parent_dir.is_dir() {
            let mut root = canonical_or_normalized(parent_dir);

            // If inside a workspace root that contains `.finch` files or subdirs, climb up to
            // either the highest contiguous ancestor containing `.finch` files or a workspace root
            // containing `.finch` files.
            while let Some(up) = root.parent() {
                let up_buf = canonical_or_normalized(up);
                let within_ws = self.workspace_roots.is_empty()
                    || self.workspace_roots.iter().any(|r| up_buf.starts_with(r));
                if !within_ws {
                    break;
                }
                if dir_has_direct_finch_file(&up_buf) {
                    root = up_buf;
                } else {
                    break;
                }
            }
            return PackageRootKey::Directory { root_dir: root };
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
    ) -> PackageInput {
        match pkg_key {
            PackageRootKey::Manifest {
                manifest_dir,
                manifest_path,
                source_root,
            } => self.build_manifest_package_input(
                manifest_dir,
                manifest_path,
                source_root,
                overlays,
                trigger_uri,
            ),
            PackageRootKey::Directory { root_dir } => {
                let pkg_name = "main".to_string();
                let mut input =
                    load_directory_input(root_dir, &pkg_name).unwrap_or_else(|_| PackageInput {
                        package_name: pkg_name.clone(),
                        root_module_name: pkg_name.clone(),
                        modules: Vec::new(),
                        external_modules: Vec::new(),
                    });
                apply_overlays_to_package(root_dir, &pkg_name, &mut input, overlays);
                ensure_non_empty_package(&mut input, overlays, trigger_uri);
                input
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
                PackageInput::single_file(file_name, text)
            }
        }
    }

    fn build_manifest_package_input(
        &self,
        manifest_dir: &Path,
        manifest_path: &Path,
        source_root: &Path,
        overlays: &HashMap<String, OpenDocument>,
        trigger_uri: Option<&str>,
    ) -> PackageInput {
        let parsed = FinchManifest::from_path(manifest_path, Some(self.target.canonical_triple()));
        let Ok((manifest, target)) = parsed else {
            let pkg_name = "main".to_string();
            let mut input =
                load_directory_input(source_root, &pkg_name).unwrap_or_else(|_| PackageInput {
                    package_name: pkg_name.clone(),
                    root_module_name: pkg_name.clone(),
                    modules: Vec::new(),
                    external_modules: Vec::new(),
                });
            apply_overlays_to_package(source_root, &pkg_name, &mut input, overlays);
            ensure_non_empty_package(&mut input, overlays, trigger_uri);
            return input;
        };

        let pkg_name = manifest.package.name.clone();
        let mut input =
            load_directory_input(source_root, &pkg_name).unwrap_or_else(|_| PackageInput {
                package_name: pkg_name.clone(),
                root_module_name: pkg_name.clone(),
                modules: Vec::new(),
                external_modules: Vec::new(),
            });
        apply_overlays_to_package(source_root, &pkg_name, &mut input, overlays);

        // Load `[rust.*]` bindings via `finch-bindgen`, tolerating errors gracefully.
        let mut seen_rust = BTreeSet::new();
        load_rust_bindings(
            manifest_dir,
            &manifest,
            target,
            &mut seen_rust,
            &mut input.external_modules,
        );

        // Load local path `[dependencies]`, overlaying any open buffers in dependency packages too.
        let mut visited_deps = BTreeSet::new();
        visited_deps.insert(canonical_or_normalized(manifest_dir));
        let mut dep_ctx = DepLoadContext {
            target,
            overlays,
            visited: &mut visited_deps,
            seen_rust: &mut seen_rust,
            modules_out: &mut input.modules,
            external_modules: &mut input.external_modules,
        };
        load_local_dependencies(manifest_dir, &manifest, &mut dep_ctx);

        ensure_non_empty_package(&mut input, overlays, trigger_uri);
        input
    }
}

struct DepLoadContext<'a> {
    target: SupportedTarget,
    overlays: &'a HashMap<String, OpenDocument>,
    visited: &'a mut BTreeSet<PathBuf>,
    seen_rust: &'a mut BTreeSet<String>,
    modules_out: &'a mut Vec<ModuleInput>,
    external_modules: &'a mut Vec<ExternalModuleSummary>,
}

fn load_rust_bindings(
    manifest_dir: &Path,
    manifest: &FinchManifest,
    target: SupportedTarget,
    seen_rust: &mut BTreeSet<String>,
    external_modules: &mut Vec<ExternalModuleSummary>,
) {
    for (rust_pkg, rust_cfg) in &manifest.rust {
        if !seen_rust.insert(rust_pkg.clone()) {
            continue;
        }
        if let Ok((_binding, external)) =
            generate_rust_external_module(manifest_dir, rust_pkg, rust_cfg, target)
        {
            external_modules.push(external);
        }
    }
}

fn load_local_dependencies(
    manifest_dir: &Path,
    manifest: &FinchManifest,
    dep_ctx: &mut DepLoadContext<'_>,
) {
    for (dep_name, dep_spec) in &manifest.dependencies {
        let rel_path = match dep_spec {
            DependencySpec::Detailed(d) => match &d.path {
                Some(p) => p,
                None => continue,
            },
            DependencySpec::Version(_) => continue,
        };

        let dep_dir = if rel_path.is_absolute() {
            rel_path.clone()
        } else {
            manifest_dir.join(rel_path)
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

        let dep_src = if canon_dep.join("src").is_dir() {
            canon_dep.join("src")
        } else {
            canon_dep.clone()
        };

        let dep_pkg_name = dep_manifest
            .as_ref()
            .map(|m| m.package.name.clone())
            .unwrap_or_else(|| dep_name.clone());

        if let Ok(mut dep_input) = load_directory_input(&dep_src, dep_name) {
            apply_overlays_to_package(&dep_src, dep_name, &mut dep_input, dep_ctx.overlays);
            for mut m in dep_input.modules {
                m.package_name = Some(dep_pkg_name.clone());
                dep_ctx.modules_out.push(m);
            }
        }

        if let Some(dm) = &dep_manifest {
            load_rust_bindings(
                &canon_dep,
                dm,
                dep_ctx.target,
                dep_ctx.seen_rust,
                dep_ctx.external_modules,
            );
            load_local_dependencies(&canon_dep, dm, dep_ctx);
        }
    }
}

/// Applies all matching open in-memory document overlays onto `input`, replacing
/// on-disk contents and inserting unsaved new `.finch` files under `source_root`.
fn apply_overlays_to_package(
    source_root: &Path,
    root_mod_name: &str,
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

    // Insert any open `.finch` files under `source_root` that don't exist on disk yet.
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

fn dir_has_direct_finch_file(dir: &Path) -> bool {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return false;
    };
    for entry in read_dir.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("finch") {
            return true;
        }
    }
    false
}

/// Canonicalizes `path` if it exists on disk, or normalizes its parent + filename cleanly.
pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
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

/// Runs the complete 10-pass `finch-sema` pipeline and retains both `SemaOutput`,
/// `SemaContext`, parsed ASTs, and doc-comment tables for LSP queries.
pub fn run_full_analysis(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
) -> AnalysisSnapshot {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);

    // 1. Load & parse all files, verify acyclic import graph.
    let loaded = module_loader::load_package(input, target_env, &mut bag);

    // Extract ASTs, doc comments, and FileId <-> ModuleId mapping before consuming `loaded`.
    let mut ast_files: HashMap<FileId, ast::SourceFile> = HashMap::new();
    let mut doc_comments: HashMap<Span, String> = HashMap::new();
    let mut file_to_module: HashMap<FileId, ModuleId> = HashMap::new();

    for (&mid, lm) in &loaded.modules {
        for sf in &lm.files {
            file_to_module.insert(sf.file, mid);
            collect_doc_comments_from_ast(sf, &mut doc_comments);
            ast_files.insert(sf.file, sf.clone());
        }
    }

    // 2. Seed prelude/stdlib/externals & collect declarations.
    let mut ctx = SemaContext::new(&loaded);
    collect::collect_package(&mut ctx, &loaded, &mut bag);

    // 3. Expand compiler-synthesized traits before coherence.
    let pending_synthesis = derive::expand_synthesized_traits(&mut ctx, &mut bag);

    // 4. Coherence checking, special trait rules, associated-type inference.
    traits::check_traits_and_coherence(&mut ctx, &mut bag);

    // 5. Verify stored fields of synthesized types conform to their requested traits.
    derive::verify_synthesized_field_bounds(&ctx, &pending_synthesis, &mut bag);

    // 6. Bidirectional type checking -> typed HIR.
    let mut hir_modules = infer::check_all_bodies(&mut ctx, &mut bag);

    // 7. Derived `Send`, cycle reachability, `Drop` acyclicity, module state checks.
    isolation::derive_type_facts_and_check_module_state(&mut ctx, &hir_modules, &mut bag);

    // 8. Interprocedural callback summaries, closure captures, `par let` & `Scope`.
    closures::analyze_closures_and_callbacks(&mut ctx, &mut hir_modules, &mut bag);

    // 9. Region-based CFG isolation dataflow for `sending T`.
    isolation::check_region_isolation(&ctx, &hir_modules, &mut bag);

    // 10. Transitive `onExit` & `Drop.drop` verifier.
    exit_check::verify_exit_actions_and_drops(&mut ctx, &hir_modules, &mut bag);

    bag.sort_deterministic();

    let def_names: HashMap<DefId, String> = ctx
        .defs
        .iter()
        .map(|(&id, info)| (id, info.name.clone()))
        .collect();

    let package = TypedPackage {
        package_id: ctx.package_id,
        package_name: ctx.package_name.clone(),
        root_module: ctx.root_module,
        modules: hir_modules,
        def_names,
        type_facts: ctx.type_facts.clone(),
        conformances: ctx.conformances.clone(),
        callback_summaries: ctx.callback_summaries.clone(),
        exit_summaries: ctx.exit_summaries.clone(),
        metrics: ctx.metrics.clone(),
    };

    // Build URI <-> FileId maps from `loaded.source_map`.
    let mut uri_to_file = HashMap::new();
    let mut file_to_uri = HashMap::new();
    let mut canonical_to_file = HashMap::new();

    for sf in loaded.source_map.files() {
        let fid = sf.id();
        let raw_name = sf.name();
        let (default_uri, maybe_path) = if raw_name.starts_with("file://") {
            (raw_name.to_string(), file_uri_to_path(raw_name))
        } else if raw_name.contains("://") || raw_name.starts_with("untitled:") {
            (raw_name.to_string(), None)
        } else {
            let p = PathBuf::from(raw_name);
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

    let sema = SemaOutput {
        package,
        source_map: loaded.source_map,
        diagnostics: bag,
    };

    AnalysisSnapshot {
        sema,
        ctx,
        ast_files,
        doc_comments,
        uri_to_file,
        file_to_uri,
        file_to_module,
        canonical_to_file,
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

fn target_env_for(target: SupportedTarget) -> TargetEnv<'static> {
    match target {
        SupportedTarget::MacOsArm64 => TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        SupportedTarget::LinuxArm64 => TargetEnv {
            os: "Linux",
            arch: "arm64",
        },
        SupportedTarget::LinuxX86_64 => TargetEnv {
            os: "Linux",
            arch: "x86_64",
        },
    }
}

fn host_supported_target() -> SupportedTarget {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        SupportedTarget::MacOsArm64
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        SupportedTarget::LinuxArm64
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        SupportedTarget::LinuxX86_64
    } else {
        SupportedTarget::MacOsArm64
    }
}
