//! Package input construction, zero-clone editor overlay view, bounded directory
//! loader, and `(PathBuf, mtime, len)`-fingerprinted caches for `[rust.*]` bindings
//! and disk-loaded local Finch path dependencies.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use finch_abi::SupportedTarget;
use finch_bindgen::rust_lock::{CargoPolicy, RUST_LOCK_FILE_NAME};
use finch_bindgen::{BindgenError, ResolvedRustDep, RustImport};
use finch_diagnostics::Diagnostic;
use finch_project::files::packed_modules;
use finch_project::sources::{
    SourceSpec, StoredSources, inside, read_local, read_sources, repository_of,
};
use finch_project::{
    DependencySpec, FinchManifest, MANIFEST_FILE_NAME, RustPackageConfig, WorkspaceSection,
    read_workspace_section_from_path,
};
use finch_sema::{
    ExternalModuleSummary, ModuleInput, PackageInput, PackedModule, child_module_name,
    include_source_dir, module_loader, source_root_of,
};

use super::discovery::dir_has_package_boundary_manifest;
use super::rust_index::{
    collect_rs_files_sorted, index_rust_binding_locations, locate_manifest_rust_section,
};
use super::{OpenDocument, PackageRootKey, Workspace, canonical_or_normalized};
use crate::position::{file_uri_to_path, path_to_file_uri};
use crate::protocol::Location;

/// Extra metadata gathered while loading `[rust.*]` bindings from `finch.toml`.
#[derive(Debug, Default)]
pub struct PackageLoadExtras {
    /// Failed `[rust.<pkg>]` bindings (`rust_pkg -> diagnostic`, with the
    /// code of the failure and no label yet).
    pub rust_binding_errors: HashMap<String, Diagnostic>,
    /// The wrappers of the program. The names below are theirs, and two
    /// packages can use one alias for different ones.
    pub rust_bindings: Vec<ResolvedRustDep>,
    /// Location of `[rust.<pkg>]` in `finch.toml` (`wrapper -> Location`).
    pub rust_module_locations: HashMap<String, Location>,
    /// Exported opaque Rust type locations & docs (`(wrapper, finch_type_name) -> (Location, doc)`).
    pub rust_type_locations: HashMap<(String, String), RustLocEntry>,
    /// Exported Rust function/method locations & docs keyed by unique C-ABI shim symbol.
    pub rust_func_locations: HashMap<String, RustLocEntry>,
}

/// Lightweight `(path, mtime, len)` file metadata fingerprint for cache validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
    pub len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileStamp {
        path: path.to_path_buf(),
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// Observable hit/miss counters for `[rust.*]` bindgen and local dependency caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoaderCacheStats {
    pub rust_hits: usize,
    pub rust_misses: usize,
    pub dep_hits: usize,
    pub dep_misses: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RustBindingCacheKey {
    manifest_dir: PathBuf,
    rust_pkg: String,
    target: SupportedTarget,
}

/// The declaration of a bound Rust item and its doc comment.
pub(super) type RustLocEntry = (Location, Option<String>);

#[derive(Clone)]
struct CachedRustSuccess {
    /// The binding under its alias. Each program names the wrapper itself.
    dep: ResolvedRustDep,
    module_location: Location,
}

#[derive(Clone)]
enum CachedRustOutcome {
    Ok(std::sync::Arc<CachedRustSuccess>),
    Err(Diagnostic),
}

#[derive(Clone)]
struct CachedRustBindingEntry {
    manifest_stamp: Option<FileStamp>,
    rust_cfg: RustPackageConfig,
    source_stamps: Vec<FileStamp>,
    outcome: CachedRustOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DepModulesCacheKey {
    dep_dir: PathBuf,
    dep_name: String,
    target: SupportedTarget,
}

#[derive(Clone)]
struct CachedDepModulesEntry {
    manifest_stamp: Option<FileStamp>,
    dep_has_src: bool,
    source_stamps: Vec<FileStamp>,
    manifest: Option<FinchManifest>,
    modules: Vec<ModuleInput>,
}

/// Persistent workspace-level caches for `[rust.*]` bindings and local dependencies.
#[derive(Default)]
pub(super) struct LoaderCaches {
    rust_bindings: HashMap<RustBindingCacheKey, CachedRustBindingEntry>,
    dep_modules: HashMap<DepModulesCacheKey, CachedDepModulesEntry>,
    pub(super) stats: LoaderCacheStats,
}

/// Zero-clone view over `Workspace::open_docs` with an optional single-document
/// probe patch (used by `probe_with_patched_text` so completion/signature probes
/// never clone `open_docs`).
pub(super) struct OverlayView<'a> {
    base: &'a HashMap<String, OpenDocument>,
    patched: Option<OpenDocument>,
}

impl<'a> OverlayView<'a> {
    pub(super) fn from_open_docs(base: &'a HashMap<String, OpenDocument>) -> Self {
        Self {
            base,
            patched: None,
        }
    }

    pub(super) fn with_patched(
        base: &'a HashMap<String, OpenDocument>,
        uri: &str,
        patched_text: String,
    ) -> Self {
        let doc = if let Some(existing) = base.get(uri) {
            OpenDocument {
                uri: existing.uri.clone(),
                path: existing.path.clone(),
                canonical_path: existing.canonical_path.clone(),
                version: existing.version,
                text: patched_text,
            }
        } else {
            let path = file_uri_to_path(uri);
            let canonical_path = path.as_deref().map(canonical_or_normalized);
            OpenDocument {
                uri: uri.to_string(),
                path,
                canonical_path,
                version: 0,
                text: patched_text,
            }
        };
        Self {
            base,
            patched: Some(doc),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.base.is_empty() && self.patched.is_none()
    }

    pub(super) fn len_upper_bound(&self) -> usize {
        self.base.len() + usize::from(self.patched.is_some())
    }

    pub(super) fn get(&self, uri: &str) -> Option<&OpenDocument> {
        if let Some(p) = &self.patched
            && p.uri == uri
        {
            return Some(p);
        }
        self.base.get(uri)
    }

    /// Yields every active overlay document once, with `patched` replacing any
    /// matching URI or canonical path from `base`.
    pub(super) fn iter_effective(&self) -> impl Iterator<Item = &OpenDocument> {
        let patched_ref = self.patched.as_ref();
        self.base
            .values()
            .filter(move |doc| {
                !patched_ref.is_some_and(|p| {
                    p.uri == doc.uri
                        || (p.canonical_path.is_some() && p.canonical_path == doc.canonical_path)
                })
            })
            .chain(self.patched.iter())
    }

    fn touches_manifest_or_rust_dirs(&self, canon_manifest: &Path, rust_dirs: &[PathBuf]) -> bool {
        if self.is_empty() {
            return false;
        }
        for doc in self.iter_effective() {
            if let Some(cp) = &doc.canonical_path
                && (cp == canon_manifest || rust_dirs.iter().any(|d| cp.starts_with(d)))
            {
                return true;
            }
        }
        false
    }

    fn touches_dep_package(&self, canon_dep: &Path, dep_src: &Path, dep_has_src: bool) -> bool {
        if self.is_empty() {
            return false;
        }
        let canon_manifest = canon_dep.join(MANIFEST_FILE_NAME);
        let canon_src = canonical_or_normalized(dep_src);
        for doc in self.iter_effective() {
            if let Some(cp) = &doc.canonical_path {
                if cp == &canon_manifest {
                    return true;
                }
                if cp.extension().and_then(|e| e.to_str()) == Some("finch")
                    && let Ok(rel) = cp.strip_prefix(&canon_src)
                    && !relative_path_crosses_boundary(&canon_src, rel, dep_has_src)
                {
                    return true;
                }
            } else if let Some(p) = &doc.path
                && (p == &canon_manifest
                    || (p.extension().and_then(|e| e.to_str()) == Some("finch")
                        && p.starts_with(dep_src)))
            {
                return true;
            }
        }
        false
    }
}

impl Workspace {
    pub(super) fn build_package_input(
        &self,
        pkg_key: &PackageRootKey,
        overlays: &OverlayView<'_>,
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
                    packed_modules: Vec::new(),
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
        overlays: &OverlayView<'_>,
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

        let source = (manifest_dir, manifest_path, &manifest);
        load_dependencies(
            source,
            target,
            overlays,
            &self.loader_caches,
            &mut input,
            &mut extras,
        );

        ensure_non_empty_package(&mut input, overlays, trigger_uri);
        (input, extras)
    }

    fn build_manifest_standalone_input(
        &self,
        manifest_dir: &Path,
        manifest_path: &Path,
        source_root: &Path,
        canonical_file: &Path,
        overlays: &OverlayView<'_>,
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
            packed_modules: Vec::new(),
        };

        // Include the enclosing package's library modules from `src/` (excluding `src/bin/`
        // and `src/main.finch` when `src/lib.finch` is present) so scripts under `examples/`,
        // integration tests under `tests/`, and secondary binaries under `src/bin/` can
        // `import <pkg_name>` and its submodules with full live overlays!
        let mut lib_input = load_bounded_directory_input(source_root, &pkg_name, true);
        apply_overlays_to_package(source_root, &pkg_name, true, &mut lib_input, overlays);
        take_main_beside_lib(source_root, &pkg_name, &mut lib_input);
        input.modules.extend(lib_input.modules);

        let source = (manifest_dir, manifest_path, &manifest);
        load_dependencies(
            source,
            target,
            overlays,
            &self.loader_caches,
            &mut input,
            &mut extras,
        );

        // The files in `tests/` share the module `support`.
        let tests = canonical_or_normalized(manifest_dir).join("tests");
        if canonical_file.starts_with(&tests) {
            let folder = tests.join("support");
            let mut shared = load_bounded_directory_input(&folder, "support", false);
            apply_overlays_to_package(&folder, "support", false, &mut shared, overlays);
            input.modules.extend(shared.modules);
            if canonical_file.starts_with(&folder) {
                input.root_module_name = "support".to_string();
                return (input, extras);
            }
        }

        // Add the standalone target file itself as the isolated root module.
        input.modules.push(ModuleInput {
            name: standalone_mod_name,
            package_name: None,
            files: vec![(standalone_name, standalone_text)],
        });

        (input, extras)
    }
}

/// What the project of an open file says about repositories and Rust crates.
/// It also holds for the packages that the project uses.
struct Project {
    sources: StoredSources,
    cargo: CargoPolicy,
    rust_lock: Option<FileStamp>,
}

impl Project {
    /// The project is the workspace that names the package, or the package itself.
    fn of_package(manifest_dir: &Path) -> Self {
        let own = canonical_or_normalized(manifest_dir);
        let root = find_enclosing_workspace(manifest_dir)
            .filter(|(root, section)| {
                let mut members = section.members.iter();
                members.any(|member| canonical_or_normalized(&root.join(member)) == own)
            })
            .map_or_else(|| manifest_dir.to_path_buf(), |(root, _)| root);
        Self {
            sources: StoredSources::of_project(&root),
            cargo: CargoPolicy::read(&root)
                .unwrap_or_default()
                .may_add(read_local(&root).is_ok_and(|local| !local.is_empty())),
            rust_lock: file_stamp(&root.join(RUST_LOCK_FILE_NAME)),
        }
    }
}

struct DepLoadContext<'a> {
    target: SupportedTarget,
    overlays: &'a OverlayView<'a>,
    loader_caches: &'a Mutex<LoaderCaches>,
    visited: &'a mut BTreeSet<PathBuf>,
    project: &'a Project,
    modules_out: &'a mut Vec<ModuleInput>,
    external_modules: &'a mut Vec<ExternalModuleSummary>,
    packed_modules: &'a mut Vec<PackedModule>,
    extras: &'a mut PackageLoadExtras,
}

/// Load the Rust bindings of a package, then its local path dependencies,
/// including development dependencies, with any open buffers in them.
fn load_dependencies(
    (manifest_dir, manifest_path, manifest): (&Path, &Path, &FinchManifest),
    target: SupportedTarget,
    overlays: &OverlayView<'_>,
    loader_caches: &Mutex<LoaderCaches>,
    input: &mut PackageInput,
    extras: &mut PackageLoadExtras,
) {
    let own = &manifest.package.name;
    input.packed_modules = packed_modules(own, own, manifest_path, &manifest.files);
    let project = &Project::of_package(manifest_dir);
    load_rust_bindings(
        (manifest_dir, manifest_path, manifest),
        project,
        target,
        overlays,
        loader_caches,
        &mut input.external_modules,
        extras,
    );
    let mut dep_ctx = DepLoadContext {
        target,
        overlays,
        loader_caches,
        visited: &mut BTreeSet::from([canonical_or_normalized(manifest_dir)]),
        project,
        modules_out: &mut input.modules,
        external_modules: &mut input.external_modules,
        packed_modules: &mut input.packed_modules,
        extras,
    };
    load_local_dependencies(manifest_dir, manifest, &mut dep_ctx, true);
}

fn collect_rust_crate_dirs_and_stamps(
    manifest_dir: &Path,
    rust_cfg: &RustPackageConfig,
) -> (Vec<PathBuf>, Vec<FileStamp>) {
    let mut crate_dirs = Vec::new();
    let mut stamps = Vec::new();

    if let Some(lock_stamp) = file_stamp(&manifest_dir.join("Cargo.lock")) {
        stamps.push(lock_stamp);
    }

    for raw_dir in [rust_cfg.path.as_deref(), rust_cfg.adapter.as_deref()]
        .into_iter()
        .flatten()
    {
        let resolved = if raw_dir.is_absolute() {
            raw_dir.to_path_buf()
        } else {
            manifest_dir.join(raw_dir)
        };
        let canon = canonical_or_normalized(&resolved);
        if crate_dirs.contains(&canon) {
            continue;
        }
        if let Some(cargo_toml) = file_stamp(&canon.join("Cargo.toml")) {
            stamps.push(cargo_toml);
        }
        if let Some(cargo_lock) = file_stamp(&canon.join("Cargo.lock")) {
            stamps.push(cargo_lock);
        }
        let src_dir = if canon.join("src").is_dir() {
            canon.join("src")
        } else {
            canon.clone()
        };
        let mut rs_files = Vec::new();
        collect_rs_files_sorted(&src_dir, &mut rs_files);
        for rs in rs_files {
            if let Some(stamp) = file_stamp(&rs) {
                stamps.push(stamp);
            }
        }
        crate_dirs.push(canon);
    }

    (crate_dirs, stamps)
}

fn apply_cached_rust_outcome(
    import: RustImport<'_>,
    importer: &str,
    manifest_path: &Path,
    outcome: &CachedRustOutcome,
    external_modules: &mut Vec<ExternalModuleSummary>,
    extras: &mut PackageLoadExtras,
) {
    let cached = match outcome {
        CachedRustOutcome::Ok(cached) => cached,
        CachedRustOutcome::Err(diagnostic) => {
            extras
                .rust_binding_errors
                .insert(import.alias.to_owned(), diagnostic.clone());
            return;
        }
    };
    let known = extras.rust_bindings.len();
    let registered = cached.dep.clone().register(
        importer,
        import,
        &mut extras.rust_bindings,
        external_modules,
    );
    let wrapper = match registered {
        // Another package has the same binding.
        Ok(_) if extras.rust_bindings.len() == known => return,
        Ok(wrapper) => wrapper,
        Err(err) => {
            let diagnostic = binding_error(import.alias, manifest_path, &err);
            extras
                .rust_binding_errors
                .insert(import.alias.to_owned(), diagnostic);
            return;
        }
    };
    // The symbols carry the name of the wrapper, which depends on the other
    // packages of this program.
    if let Some(dep) = extras.rust_bindings.get(known) {
        index_rust_binding_locations(
            &wrapper,
            &dep.binding,
            &mut extras.rust_type_locations,
            &mut extras.rust_func_locations,
        );
    }
    extras
        .rust_module_locations
        .insert(wrapper, cached.module_location.clone());
}

/// The diagnostic of the failure, with its own code, notes and help. The
/// message also names the binding and the manifest that declares it.
fn binding_error(alias: &str, manifest_path: &Path, err: &BindgenError) -> Diagnostic {
    let mut diagnostic = err.to_diagnostic();
    diagnostic.message = format!(
        "failed to load `[rust.{alias}]` binding declared in `{}`: {}",
        manifest_path.display(),
        diagnostic.message
    );
    diagnostic
}

fn compute_rust_binding_outcome(import: RustImport<'_>, manifest_path: &Path) -> CachedRustOutcome {
    let dep = match ResolvedRustDep::resolve(import) {
        Ok(dep) => dep,
        Err(err) => {
            return CachedRustOutcome::Err(binding_error(import.alias, manifest_path, &err));
        }
    };
    CachedRustOutcome::Ok(std::sync::Arc::new(CachedRustSuccess {
        module_location: locate_manifest_rust_section(manifest_path, import.alias),
        dep,
    }))
}

fn load_rust_bindings(
    (manifest_dir, manifest_path, manifest): (&Path, &Path, &FinchManifest),
    project: &Project,
    target: SupportedTarget,
    overlays: &OverlayView<'_>,
    loader_caches: &Mutex<LoaderCaches>,
    external_modules: &mut Vec<ExternalModuleSummary>,
    extras: &mut PackageLoadExtras,
) {
    let canon_manifest_dir = canonical_or_normalized(manifest_dir);
    let canon_manifest_path = canonical_or_normalized(manifest_path);
    let manifest_stamp = file_stamp(&canon_manifest_path);

    for (rust_pkg, rust_cfg) in &manifest.rust {
        let import = RustImport {
            manifest_dir,
            alias: rust_pkg,
            config: rust_cfg,
            target,
            cargo: &project.cargo,
        };
        let key = RustBindingCacheKey {
            manifest_dir: canon_manifest_dir.clone(),
            rust_pkg: rust_pkg.clone(),
            target,
        };
        let (crate_dirs, mut source_stamps) =
            collect_rust_crate_dirs_and_stamps(manifest_dir, rust_cfg);
        source_stamps.extend(project.rust_lock.clone());
        let overlay_touched =
            overlays.touches_manifest_or_rust_dirs(&canon_manifest_path, &crate_dirs);

        if overlay_touched {
            if let Ok(mut caches) = loader_caches.lock() {
                caches.rust_bindings.remove(&key);
                caches.stats.rust_misses += 1;
            }
            let outcome = compute_rust_binding_outcome(import, manifest_path);
            apply_cached_rust_outcome(
                import,
                &manifest.package.name,
                manifest_path,
                &outcome,
                external_modules,
                extras,
            );
            continue;
        }

        let cached_outcome = loader_caches.lock().ok().and_then(|mut caches| {
            let hit = caches
                .rust_bindings
                .get(&key)
                .filter(|entry| {
                    entry.manifest_stamp == manifest_stamp
                        && entry.rust_cfg == *rust_cfg
                        && entry.source_stamps == source_stamps
                })
                .map(|entry| entry.outcome.clone());
            if hit.is_some() {
                caches.stats.rust_hits += 1;
            }
            hit
        });

        let outcome = if let Some(hit) = cached_outcome {
            hit
        } else {
            let fresh = compute_rust_binding_outcome(import, manifest_path);
            if let Ok(mut caches) = loader_caches.lock() {
                caches.stats.rust_misses += 1;
                caches.rust_bindings.insert(
                    key,
                    CachedRustBindingEntry {
                        manifest_stamp: manifest_stamp.clone(),
                        rust_cfg: rust_cfg.clone(),
                        source_stamps,
                        outcome: fresh.clone(),
                    },
                );
            }
            fresh
        };

        apply_cached_rust_outcome(
            import,
            &manifest.package.name,
            manifest_path,
            &outcome,
            external_modules,
            extras,
        );
    }
}

pub(super) fn find_enclosing_workspace(start_dir: &Path) -> Option<(PathBuf, WorkspaceSection)> {
    let mut cursor = Some(start_dir);
    let last = repository_of(start_dir);
    while let Some(dir) = cursor {
        let candidate = dir.join(MANIFEST_FILE_NAME);
        if candidate.is_file()
            && let Some(ws) = read_workspace_section_from_path(&candidate)
        {
            return Some((canonical_or_normalized(dir), ws));
        }
        cursor = dir.parent().filter(|_| last.as_deref() != Some(dir));
    }
    None
}

pub(super) fn resolve_dep_dir(
    manifest_dir: &Path,
    dep_name: &str,
    dep_spec: &DependencySpec,
    enclosing_ws: Option<&(PathBuf, WorkspaceSection)>,
) -> Option<PathBuf> {
    let DependencySpec::Detailed(d) = dep_spec else {
        return None;
    };
    // A package from a repository must not make the editor read other folders.
    let folder = |base: &Path, path: &Path| match repository_of(manifest_dir) {
        Some(repository) => inside(&repository, base, path).ok(),
        None => Some(base.join(path)),
    };
    if let Some(path) = &d.path {
        return folder(manifest_dir, path);
    }
    if d.workspace == Some(true)
        && let Some((ws_dir, ws)) = enclosing_ws
        && let Some(DependencySpec::Detailed(ws_dep)) = ws.dependencies.get(dep_name)
        && let Some(ws_path) = &ws_dep.path
    {
        return folder(ws_dir, ws_path);
    }
    None
}

/// What `from` means in a package: an entry of its own `[sources]` or of its workspace's.
fn repository_spec(
    manifest: &FinchManifest,
    dep_name: &str,
    dep_spec: &DependencySpec,
    enclosing_ws: Option<&(PathBuf, WorkspaceSection)>,
) -> Option<SourceSpec> {
    let DependencySpec::Detailed(own) = dep_spec else {
        return None;
    };
    let shared = || match enclosing_ws?.1.dependencies.get(dep_name)? {
        DependencySpec::Detailed(shared) if own.workspace == Some(true) => shared.from.as_ref(),
        _ => None,
    };
    let name = own.from.as_ref().or_else(shared)?;
    manifest.sources.get(name).cloned().or_else(|| {
        let (root, _) = enclosing_ws?;
        read_sources(&root.join(MANIFEST_FILE_NAME)).remove(name)
    })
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
        let local = resolve_dep_dir(manifest_dir, dep_name, dep_spec, enclosing_ws.as_ref());
        let Some(dep_dir) = local.or_else(|| {
            let spec = repository_spec(manifest, dep_name, dep_spec, enclosing_ws.as_ref())?;
            dep_ctx.project.sources.package(&spec, dep_name)
        }) else {
            continue;
        };
        if !dep_dir.is_dir() {
            continue;
        }

        let canon_dep = canonical_or_normalized(&dep_dir);
        if !dep_ctx.visited.insert(canon_dep.clone()) {
            continue;
        }

        let dep_manifest_path = canon_dep.join(MANIFEST_FILE_NAME);
        let dep_src = source_root_of(&canon_dep);
        let dep_has_src = dep_src != canon_dep;

        let key = DepModulesCacheKey {
            dep_dir: canon_dep.clone(),
            dep_name: dep_name.clone(),
            target: dep_ctx.target,
        };

        let overlay_touched =
            dep_ctx
                .overlays
                .touches_dep_package(&canon_dep, &dep_src, dep_has_src);

        let dep_manifest = if overlay_touched {
            if let Ok(mut caches) = dep_ctx.loader_caches.lock() {
                caches.dep_modules.remove(&key);
                caches.stats.dep_misses += 1;
            }
            let dm = parse_dep_manifest(&dep_manifest_path, dep_ctx.target);
            let dep_pkg_name = dm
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
            take_main_beside_lib(&dep_src, dep_name, &mut dep_input);
            for mut m in dep_input.modules {
                m.package_name = Some(dep_pkg_name.clone());
                dep_ctx.modules_out.push(m);
            }
            dm
        } else {
            let manifest_stamp = file_stamp(&dep_manifest_path);
            let source_stamps = collect_bounded_finch_stamps(&dep_src, dep_has_src);

            let cached = dep_ctx.loader_caches.lock().ok().and_then(|mut caches| {
                let hit = caches
                    .dep_modules
                    .get(&key)
                    .filter(|entry| {
                        entry.manifest_stamp == manifest_stamp
                            && entry.dep_has_src == dep_has_src
                            && entry.source_stamps == source_stamps
                    })
                    .map(|entry| (entry.manifest.clone(), entry.modules.clone()));
                if hit.is_some() {
                    caches.stats.dep_hits += 1;
                }
                hit
            });

            if let Some((dm, cached_modules)) = cached {
                dep_ctx.modules_out.extend(cached_modules);
                dm
            } else {
                let dm = parse_dep_manifest(&dep_manifest_path, dep_ctx.target);
                let dep_pkg_name = dm
                    .as_ref()
                    .map(|m| m.package.name.clone())
                    .unwrap_or_else(|| dep_name.clone());
                let mut dep_input = load_bounded_directory_input(&dep_src, dep_name, dep_has_src);
                take_main_beside_lib(&dep_src, dep_name, &mut dep_input);
                let mut prepared_modules = Vec::with_capacity(dep_input.modules.len());
                for mut m in dep_input.modules {
                    m.package_name = Some(dep_pkg_name.clone());
                    prepared_modules.push(m);
                }
                if let Ok(mut caches) = dep_ctx.loader_caches.lock() {
                    caches.stats.dep_misses += 1;
                    caches.dep_modules.insert(
                        key,
                        CachedDepModulesEntry {
                            manifest_stamp,
                            dep_has_src,
                            source_stamps,
                            manifest: dm.clone(),
                            modules: prepared_modules.clone(),
                        },
                    );
                }
                dep_ctx.modules_out.extend(prepared_modules);
                dm
            }
        };

        if let Some(dm) = &dep_manifest {
            let name = &dm.package.name;
            let files = packed_modules(name, dep_name, &dep_manifest_path, &dm.files);
            dep_ctx.packed_modules.extend(files);
            // Building Rust code runs it, so the project has to allow it first.
            if dep_ctx
                .project
                .sources
                .may_use_rust(&canon_dep, &dm.package.name)
            {
                load_rust_bindings(
                    (&canon_dep, &dep_manifest_path, dm),
                    dep_ctx.project,
                    dep_ctx.target,
                    dep_ctx.overlays,
                    dep_ctx.loader_caches,
                    dep_ctx.external_modules,
                    dep_ctx.extras,
                );
            }
            load_local_dependencies(&canon_dep, dm, dep_ctx, false);
        }
    }
}

fn parse_dep_manifest(dep_manifest_path: &Path, target: SupportedTarget) -> Option<FinchManifest> {
    if dep_manifest_path.is_file() {
        FinchManifest::from_path(dep_manifest_path, Some(target.canonical_triple()))
            .ok()
            .map(|(m, _)| m)
    } else {
        None
    }
}

/// Applies all matching open in-memory document overlays onto `input`, replacing
/// on-disk contents and inserting unsaved new `.finch` files under `source_root`
/// (respecting sub-package boundaries so nested `finch.toml` / `Cargo.toml` / `src/bin`
/// files are never pulled into the wrong package).
pub(super) fn apply_overlays_to_package(
    source_root: &Path,
    root_mod_name: &str,
    skip_root_bin_dir: bool,
    input: &mut PackageInput,
    overlays: &OverlayView<'_>,
) {
    if overlays.is_empty() {
        return;
    }

    let canon_root = canonical_or_normalized(source_root);
    let mut matched_uris: HashSet<&str> = HashSet::new();

    // Index overlays once so file matching is O(1) without repeated canonicalize syscalls.
    let cap = overlays.len_upper_bound();
    let mut by_canon: HashMap<&Path, &OpenDocument> = HashMap::with_capacity(cap);
    let mut by_path: HashMap<&Path, &OpenDocument> = HashMap::with_capacity(cap);
    for doc in overlays.iter_effective() {
        if let Some(cp) = doc.canonical_path.as_deref() {
            by_canon.entry(cp).or_insert(doc);
        }
        if let Some(p) = doc.path.as_deref() {
            by_path.entry(p).or_insert(doc);
        }
    }

    for module in &mut input.modules {
        for (file_path_str, content) in &mut module.files {
            let file_path = Path::new(file_path_str);
            let matched = by_path.get(file_path).copied().or_else(|| {
                let disk_canon = canonical_or_normalized(file_path);
                by_canon.get(disk_canon.as_path()).copied()
            });
            if let Some(doc) = matched {
                *content = doc.text.clone();
                matched_uris.insert(doc.uri.as_str());
            }
        }
    }

    // Insert any open `.finch` files under `source_root` that don't exist on disk yet,
    // without crossing nested `finch.toml`/`Cargo.toml`/ignored directory boundaries.
    for doc in overlays.iter_effective() {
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

/// Takes `src/main.finch` out of a package's library module when `src/lib.finch` is
/// also present, so external standalone targets (`examples/*.finch`, `tests/*.finch`,
/// `src/bin/*.finch`) and downstream dependents import the library cleanly without
/// colliding on `func main()`.
fn take_main_beside_lib(
    source_root: &Path,
    pkg_name: &str,
    input: &mut PackageInput,
) -> Option<(String, String)> {
    let library = input.modules.iter_mut().find(|m| m.name == pkg_name)?;
    let find = |name: &str| {
        let wanted = canonical_or_normalized(&source_root.join(name));
        let mut files = library.files.iter();
        files.position(|(p, _)| canonical_or_normalized(Path::new(p)) == wanted)
    };
    find("lib.finch")?;
    let main = find("main.finch")?;
    Some(library.files.remove(main))
}

/// When a package defines BOTH `src/lib.finch` and `src/main.finch` (and its
/// package name is not `"main"`), separates `src/main.finch` into the binary root
/// module `"main"` so `main.finch` can cleanly `import <pkg_name>` without
/// triggering a self-import error (matching `finch-pkg` target layout).
fn split_dual_bin_lib_package(source_root: &Path, pkg_name: &str, input: &mut PackageInput) {
    if pkg_name != "main"
        && let Some(main) = take_main_beside_lib(source_root, pkg_name, input)
    {
        input.root_module_name = "main".to_string();
        input.modules.push(ModuleInput {
            name: "main".to_string(),
            package_name: None,
            files: vec![main],
        });
    }
}

fn ensure_non_empty_package(
    input: &mut PackageInput,
    overlays: &OverlayView<'_>,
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
    let mut name = root_mod_name.to_string();
    for part in parent.components() {
        if let Some(part) = part.as_os_str().to_str()
            && !part.is_empty()
            && part != "."
        {
            name = child_module_name(&name, part);
        }
    }
    name
}

/// Bounded directory loader that applies Finch's directory-as-module rule. It
/// enters the directories that the compiler enters (`include_source_dir`: no
/// dot-directory, no `target/`, and for a `[package]` `src/` tree no `src/bin/`)
/// and, as an editor that may be opened anywhere, also stops at a nested
/// package (`finch.toml`) or Rust crate (`Cargo.toml`) and at the two bounds.
const MAX_BOUNDED_MODULE_DEPTH: usize = 16;
const MAX_BOUNDED_MODULE_DIRS: usize = 512;

pub(super) fn load_bounded_directory_input(
    root_dir: &Path,
    package_name: &str,
    skip_root_bin_dir: bool,
) -> PackageInput {
    let mut modules = Vec::new();
    walk_bounded_module_dirs(
        root_dir,
        package_name,
        skip_root_bin_dir,
        &mut |mod_name, entries| {
            let files: Vec<_> = entries
                .iter()
                .filter_map(|entry| {
                    let path = entry.path();
                    let content = fs::read_to_string(&path).ok()?;
                    Some((path.display().to_string(), content))
                })
                .collect();
            if !files.is_empty() {
                modules.push(ModuleInput {
                    name: mod_name.to_string(),
                    package_name: None,
                    files,
                });
            }
        },
    );
    PackageInput {
        package_name: package_name.to_string(),
        root_module_name: package_name.to_string(),
        modules,
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    }
}

/// Collects `(path, mtime, len)` metadata stamps for all `.finch` files under `root_dir`
/// in the directories that [`load_bounded_directory_input`] reads, without
/// reading file contents from disk.
fn collect_bounded_finch_stamps(root_dir: &Path, skip_root_bin_dir: bool) -> Vec<FileStamp> {
    let mut stamps = Vec::new();
    walk_bounded_module_dirs(root_dir, "", skip_root_bin_dir, &mut |_, entries| {
        for entry in entries {
            if let Ok(meta) = entry.metadata() {
                stamps.push(FileStamp {
                    path: entry.path(),
                    modified: meta.modified().ok(),
                    len: meta.len(),
                });
            }
        }
    });
    stamps
}

/// Visits each directory of the bounded walk, parent before children and
/// names in order, with the name of its module and its `.finch` files. An
/// unreadable directory is left out.
fn walk_bounded_module_dirs(
    root_dir: &Path,
    root_module: &str,
    skip_root_bin_dir: bool,
    visit: &mut dyn FnMut(&str, &[fs::DirEntry]),
) {
    let mut visited_dirs = 0usize;
    walk_bounded_module_dir(
        root_dir,
        root_module,
        0,
        skip_root_bin_dir,
        &mut visited_dirs,
        visit,
    );
}

fn walk_bounded_module_dir(
    dir: &Path,
    mod_name: &str,
    depth: usize,
    skip_root_bin_dir: bool,
    visited_dirs: &mut usize,
    visit: &mut dyn FnMut(&str, &[fs::DirEntry]),
) {
    if depth > MAX_BOUNDED_MODULE_DEPTH || *visited_dirs >= MAX_BOUNDED_MODULE_DIRS {
        return;
    }
    *visited_dirs += 1;

    let Ok(mut entries) =
        fs::read_dir(dir).and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
    else {
        return;
    };
    entries.sort_by_key(fs::DirEntry::file_name);

    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str())
                && include_source_dir(name.as_bytes(), depth == 0 && skip_root_bin_dir)
                && !dir_has_package_boundary_manifest(&path)
            {
                let child_mod = child_module_name(mod_name, name);
                subdirs.push((path, child_mod));
            }
        } else if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("finch")
        {
            files.push(entry);
        }
    }

    visit(mod_name, &files);

    for (sub_path, child_mod) in subdirs {
        walk_bounded_module_dir(&sub_path, &child_mod, depth + 1, false, visited_dirs, visit);
    }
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
        if !include_source_dir(seg.as_bytes(), idx == 0 && skip_root_bin_dir) {
            return true;
        }
        cur.push(seg);
        if dir_has_package_boundary_manifest(&cur) {
            return true;
        }
    }
    false
}

/// Embedded source names are relative to the toolchain, regardless of
/// which project directory started the editor.
pub(super) fn toolchain_path(name: &str) -> PathBuf {
    canonical_or_normalized(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(name),
    )
}

pub(super) fn read_single_file_source(
    canonical_file: &Path,
    overlays: &OverlayView<'_>,
    trigger_uri: Option<&str>,
) -> (String, String) {
    if let Some(uri) = trigger_uri
        && let Some(doc) = overlays.get(uri)
    {
        let name = doc
            .path
            .as_deref()
            .unwrap_or(canonical_file)
            .display()
            .to_string();
        return (name, doc.text.clone());
    }
    for doc in overlays.iter_effective() {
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

pub(super) fn standalone_target_uri_for_key(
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

pub(super) fn build_preferred_uri_map(overlays: &OverlayView<'_>) -> HashMap<PathBuf, String> {
    let mut map = HashMap::new();
    for doc in overlays.iter_effective() {
        if let Some(cp) = &doc.canonical_path {
            map.insert(cp.clone(), doc.uri.clone());
        }
    }
    map
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The editor enters the directories that the compiler enters:
    /// `node_modules` is a module like any other, and a dot-directory,
    /// `target` and `bin` at the source root of a package are not.
    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn the_bounded_walk_follows_the_directory_rule_of_the_compiler() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in [
            "node_modules",
            "node_modules/left",
            "bin",
            "kit/bin",
            "target",
            ".cache",
            "vendored",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("unit.finch"), "").unwrap();
        }
        fs::write(root.join("main.finch"), "").unwrap();
        fs::write(root.join("vendored/finch.toml"), "").unwrap();

        let names = |skip_root_bin_dir| -> Vec<String> {
            load_bounded_directory_input(root, "birds", skip_root_bin_dir)
                .modules
                .into_iter()
                .map(|module| module.name)
                .collect()
        };
        let package = [
            "birds",
            "birds.kit.bin",
            "birds.node_modules",
            "birds.node_modules.left",
        ];
        assert_eq!(names(true), package);
        let mut directory = package.to_vec();
        directory.insert(1, "birds.bin");
        assert_eq!(names(false), directory);

        let crosses =
            |file: &str, skip| relative_path_crosses_boundary(root, Path::new(file), skip);
        assert!(!crosses("node_modules/left/unit.finch", true));
        assert!(crosses("bin/unit.finch", true));
        assert!(!crosses("bin/unit.finch", false));
        assert!(!crosses("kit/bin/unit.finch", true));
        assert!(crosses("target/unit.finch", false));
        assert!(crosses(".cache/unit.finch", false));
        assert!(crosses("vendored/unit.finch", false));
    }
}
