//! Topological multi-project build orchestrator, shared Finch crate archiving
//! (`target/{debug,release}/deps/lib<pkg>.a` + `.meta` + `.fingerprint`),
//! incremental `Fresh` tracking, and native executable linking.

mod fingerprint;

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_bindgen::{BindgenError, build_generated_wrapper_staticlib};
use finch_codegen::{CodegenError, LinkError, LinkOptions, LinkedExecutable, link_executable};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};
use finch_sema::{
    ExternalModuleSummary, ImportGraph, ModuleInput, ModuleSummary, PackageInput, SemaConfig,
    SemaOutput, check_package_for,
};
pub use finchc::ResolvedRustDep as ResolvedRustBinding;
use finchc::backend::{LoweringError, Product};
use finchc::{RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib};
use serde::{Deserialize, Serialize};

use crate::workspace::{
    BinTarget, IntegrationTestTarget, PackageInfo, Workspace, WorkspaceError, load_library_modules,
    load_pure_main_modules,
};

/// Compiler version embedded in build fingerprints and `.meta` artifacts.
pub const COMPILER_VERSION: &str = finch_abi::TOOLCHAIN_VERSION;

/// Verified package `.meta` JSON file written to `target/{debug,release}/deps/<pkg>.meta`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageMetaFile {
    pub package_name: String,
    pub version: String,
    pub target: String,
    pub abi_version: u32,
    pub compiler_version: String,
    pub fingerprint: String,
    pub modules: Vec<ModuleSummary>,
}

/// Build profile and options shared by `check`, `build`, `run`, and `test`.
#[derive(Debug, Clone)]
pub struct BuildConfig {
    pub release: bool,
    pub verbose: bool,
    pub runtime_lib: Option<PathBuf>,
}

impl BuildConfig {
    /// Returns `"release"` or `"debug"`.
    pub const fn profile_dir_name(&self) -> &'static str {
        if self.release { "release" } else { "debug" }
    }

    /// The IDE and the linker must agree, including in virtual workspaces.
    pub(crate) fn executable(&self, ws: &Workspace, bin: &BinTarget) -> PathBuf {
        ws.target_dir.join(self.profile_dir_name()).join(&bin.name)
    }
}

/// Summary of one built shared Finch library archive (`lib<pkg>.a`).
#[derive(Debug, Clone)]
pub struct BuiltLibrary {
    pub package_name: String,
    pub archive_path: PathBuf,
    pub meta_path: PathBuf,
    pub fingerprint_path: PathBuf,
    pub fingerprint: String,
    pub was_fresh: bool,
}

/// Summary of one built executable binary (`target/{debug,release}/<bin>`).
#[derive(Debug, Clone)]
pub struct BuiltBinary {
    pub package_name: String,
    pub bin_name: String,
    pub binary_path: PathBuf,
    pub was_fresh: bool,
}

/// Combined outcome of a `finch build` invocation.
#[derive(Debug, Clone, Default)]
pub struct BuildReport {
    pub libraries: Vec<BuiltLibrary>,
    pub binaries: Vec<BuiltBinary>,
    pub status_lines: Vec<String>,
}

/// Combined outcome of a `finch check` invocation.
#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub checked_packages: Vec<String>,
    pub status_lines: Vec<String>,
}

/// Unified build/link/check error for `finch-pkg`.
#[derive(Debug)]
pub enum BuildError {
    Workspace(WorkspaceError),
    Bindgen(BindgenError),
    Diagnostics {
        source_map: SourceMap,
        diagnostics: DiagnosticBag,
    },
    MirLowering {
        source_map: SourceMap,
        diagnostics: DiagnosticBag,
    },
    Codegen(CodegenError),
    Link(LinkError),
    Runtime(RuntimeLocateError),
    ArchiveFailed {
        archive: PathBuf,
        tool: String,
        status_code: Option<i32>,
        stderr: String,
    },
    Serialize {
        path: PathBuf,
        message: String,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<WorkspaceError> for BuildError {
    fn from(err: WorkspaceError) -> Self {
        Self::Workspace(err)
    }
}

impl From<BindgenError> for BuildError {
    fn from(err: BindgenError) -> Self {
        Self::Bindgen(err)
    }
}

impl From<LoweringError> for BuildError {
    fn from(error: LoweringError) -> Self {
        Self::MirLowering {
            source_map: error.source_map,
            diagnostics: error.diagnostics,
        }
    }
}

impl From<CodegenError> for BuildError {
    fn from(err: CodegenError) -> Self {
        Self::Codegen(err)
    }
}

impl From<LinkError> for BuildError {
    fn from(err: LinkError) -> Self {
        Self::Link(err)
    }
}

impl From<RuntimeLocateError> for BuildError {
    fn from(err: RuntimeLocateError) -> Self {
        Self::Runtime(err)
    }
}

impl BuildError {
    /// Renders this error into plain or ANSI diagnostic text.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Diagnostics {
                source_map,
                diagnostics,
            }
            | Self::MirLowering {
                source_map,
                diagnostics,
            } => DiagnosticEmitter::new(source_map, color).render_bag(diagnostics),
            Self::Bindgen(err) => {
                let empty_map = SourceMap::new();
                let mut bag = DiagnosticBag::new();
                bag.emit(err.to_diagnostic());
                DiagnosticEmitter::new(&empty_map, color).render_bag(&bag)
            }
            Self::Workspace(err) => format!("error: {err}\n"),
            Self::Codegen(err) => format!("error: code generation failed: {err}\n"),
            Self::Link(err) => format!("error: linking failed: {err}\n"),
            Self::Runtime(err) => format!("error: {err}\n"),
            Self::ArchiveFailed {
                archive,
                tool,
                status_code,
                stderr,
            } => format!(
                "error: failed to archive `{}` with `{tool}` (exit {:?}): {}\n",
                archive.display(),
                status_code,
                stderr.trim()
            ),
            Self::Serialize { path, message } => {
                format!(
                    "error: failed to serialize `{}`: {message}\n",
                    path.display()
                )
            }
            Self::Io {
                action,
                path,
                source,
            } => format!("error: failed to {action} `{}`: {source}\n", path.display()),
        }
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render(ColorMode::Plain))
    }
}

impl std::error::Error for BuildError {}

/// Selection filter for which targets of selected packages to build.
#[derive(Debug, Clone, Default)]
pub struct TargetFilter {
    pub lib_only: bool,
    pub bins_only: bool,
    pub specific_bin: Option<String>,
}

/// Runs `finch check` across the selected packages in topological order without
/// emitting native objects or invoking the system linker.
pub fn check_workspace_packages(
    ws: &Workspace,
    selected_packages: &[String],
    config: &BuildConfig,
) -> Result<CheckReport, BuildError> {
    let mut report = CheckReport::default();
    let mut checked_libs: BTreeSet<String> = BTreeSet::new();
    let mut rust_cache: BTreeMap<String, ResolvedRustBinding> = BTreeMap::new();

    for pkg_name in selected_packages {
        let topo = ws.topo_order_for(pkg_name, false)?;
        for dep_name in &topo {
            let dep_pkg = ws.package(dep_name)?;
            if dep_pkg.targets.lib.is_some() && checked_libs.insert(dep_name.clone()) {
                let line = format!(
                    "    Checking {} v{} ({})",
                    dep_pkg.name,
                    dep_pkg.version,
                    dep_pkg.manifest_dir.display()
                );
                eprintln!("{line}");
                report.status_lines.push(line);

                let (pkg_input, _rust_list) = assemble_library_package_input(
                    ws,
                    dep_pkg,
                    &mut rust_cache,
                    ImportGraph::Production,
                )?;
                let sema = run_sema_reporting(&pkg_input, ws.target, ImportGraph::Production)?;
                write_check_metadata(ws, dep_pkg, &sema, config)?;
                report.checked_packages.push(dep_pkg.name.clone());
            }
        }

        let pkg = ws.package(pkg_name)?;
        for bin in &pkg.targets.bins {
            let line = format!(
                "    Checking {} v{} (bin `{}`)",
                pkg.name, pkg.version, bin.name
            );
            eprintln!("{line}");
            report.status_lines.push(line);

            let (pkg_input, _rust_list) = assemble_binary_package_input(
                ws,
                pkg,
                bin,
                &mut rust_cache,
                ImportGraph::Production,
            )?;
            let _ = run_sema_reporting(&pkg_input, ws.target, ImportGraph::Production)?;
            if !report.checked_packages.contains(&pkg.name) {
                report.checked_packages.push(pkg.name.clone());
            }
        }
    }

    Ok(report)
}

/// Builds selected library archives (`deps/lib<pkg>.a` + `.meta`) and/or
/// standalone executables (`target/{debug,release}/<bin>`).
pub fn build_workspace_packages(
    ws: &Workspace,
    selected_packages: &[String],
    filter: &TargetFilter,
    config: &BuildConfig,
) -> Result<BuildReport, BuildError> {
    let mut session = BuildSession::new(ws, config);

    if let Some(wanted_bin) = &filter.specific_bin {
        let mut matched = false;
        for pkg_name in selected_packages {
            let pkg = ws.package(pkg_name)?;
            if let Some(bin) = pkg.targets.bins.iter().find(|b| &b.name == wanted_bin) {
                let built = session.build_binary(pkg, bin)?;
                session.report.binaries.push(built);
                matched = true;
            }
        }
        if !matched {
            let available: Vec<String> = selected_packages
                .iter()
                .filter_map(|p| ws.packages.get(p))
                .flat_map(|p| p.targets.bins.iter().map(|b| b.name.clone()))
                .collect();
            return Err(BuildError::Workspace(WorkspaceError::UnknownBinary {
                package: selected_packages.join(", "),
                bin_name: wanted_bin.clone(),
                available,
            }));
        }
        return Ok(session.report);
    }

    for pkg_name in selected_packages {
        let pkg = ws.package(pkg_name)?;

        // Always build upstream shared Finch library dependencies in topological order.
        let topo = ws.topo_order_for(pkg_name, false)?;
        for dep_name in &topo {
            if dep_name == pkg_name {
                continue;
            }
            let dep_pkg = ws.package(dep_name)?;
            if dep_pkg.targets.lib.is_some() {
                let _ = session.ensure_library_built(dep_pkg)?;
            }
        }

        if !filter.bins_only && pkg.targets.lib.is_some() {
            let _ = session.ensure_library_built(pkg)?;
        }

        if !filter.lib_only {
            for bin in &pkg.targets.bins {
                let built = session.build_binary(pkg, bin)?;
                session.report.binaries.push(built);
            }
        }
    }

    Ok(session.report)
}

/// Builds a single binary target (and its upstream shared Finch crates) for `finch run`.
pub fn build_single_binary(
    ws: &Workspace,
    pkg: &PackageInfo,
    bin: &BinTarget,
    config: &BuildConfig,
) -> Result<BuiltBinary, BuildError> {
    let mut session = BuildSession::new(ws, config);
    session.build_binary(pkg, bin)
}

/// Resolve the same runtime and companions for a production or test binary.
/// Cache entries live for one command. The next invocation asks Cargo to
/// check the whole Rust dependency graph, even on a Finch cache hit.
#[derive(Default)]
pub(crate) struct NativeLibraries {
    runtime: Option<PathBuf>,
    wrappers: BTreeMap<(String, u64, String), PathBuf>,
}

impl NativeLibraries {
    pub(crate) fn link_options(
        &mut self,
        ws: &Workspace,
        config: &BuildConfig,
        output: &Path,
        bindings: &[ResolvedRustBinding],
    ) -> Result<LinkOptions, BuildError> {
        let runtime = match &self.runtime {
            Some(path) => path,
            None => self
                .runtime
                .insert(locate_runtime_lib(&RuntimeSearchConfig {
                    target: Some(ws.target),
                    explicit_path: config.runtime_lib.clone(),
                    env_override: None,
                    exe_path_override: None,
                    workspace_search_start: None,
                    source_checkout_override: None,
                    release: config.release,
                    allow_cargo_build: true,
                })?),
        };
        let mut options = LinkOptions::new(ws.target, output).with_runtime_lib(runtime);
        for dep in bindings {
            let archive = match self.wrappers.entry((
                dep.package_name.clone(),
                dep.binding.summary.fingerprint,
                dep.binding.shim_crate.cargo_toml.clone(),
            )) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(build_generated_wrapper_staticlib(
                        &dep.binding,
                        ws.target,
                        &ws.cache_dir,
                        config.release,
                    )?)
                }
            };
            options.extra_libs.push(archive.clone());
        }
        Ok(options)
    }
}

struct BuildSession<'a> {
    ws: &'a Workspace,
    config: &'a BuildConfig,
    built_libs: BTreeMap<String, BuiltLibrary>,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    native: NativeLibraries,
    report: BuildReport,
}

struct BinaryLink {
    options: LinkOptions,
    fingerprint: String,
}

impl<'a> BuildSession<'a> {
    fn new(ws: &'a Workspace, config: &'a BuildConfig) -> Self {
        Self {
            ws,
            config,
            built_libs: BTreeMap::new(),
            rust_cache: BTreeMap::new(),
            native: NativeLibraries::default(),
            report: BuildReport::default(),
        }
    }

    fn profile_dir(&self) -> PathBuf {
        self.ws.target_dir.join(self.config.profile_dir_name())
    }

    fn deps_dir(&self) -> PathBuf {
        self.profile_dir().join("deps")
    }

    fn prepare_binary_link(
        &mut self,
        output: &Path,
        bindings: &[ResolvedRustBinding],
        source_key: &str,
    ) -> Result<BinaryLink, BuildError> {
        let options = self
            .native
            .link_options(self.ws, self.config, output, bindings)?;
        let fingerprint = fingerprint::binary(source_key, &options)?;
        let options = if self.ws.target == SupportedTarget::MacOsArm64 && !self.config.release {
            let name = output.file_name().unwrap_or_default().to_string_lossy();
            options.with_keep_object(self.deps_dir().join(format!("{name}.finch.o")))
        } else {
            options
        };
        Ok(BinaryLink {
            options,
            fingerprint,
        })
    }

    fn ensure_library_built(&mut self, pkg: &PackageInfo) -> Result<BuiltLibrary, BuildError> {
        if let Some(existing) = self.built_libs.get(&pkg.name) {
            return Ok(existing.clone());
        }

        // 1. Build direct & transitive upstream library dependencies first (topological order).
        let mut upstream_fps: BTreeMap<String, String> = BTreeMap::new();
        let topo = self.ws.topo_order_for(&pkg.name, false)?;
        for dep_name in &topo {
            if dep_name == &pkg.name {
                continue;
            }
            let dep_pkg = self.ws.package(dep_name)?;
            if dep_pkg.targets.lib.is_some() {
                let dep_built = self.ensure_library_built(dep_pkg)?;
                upstream_fps.insert(dep_pkg.name.clone(), dep_built.fingerprint);
            }
        }

        // 2. Resolve `[rust.*]` bindings for `pkg` and compute deterministic fingerprint.
        let (pkg_input, rust_bindings) = assemble_library_package_input(
            self.ws,
            pkg,
            &mut self.rust_cache,
            ImportGraph::Production,
        )?;
        let fingerprint = fingerprint::compute(
            pkg,
            None,
            &pkg_input,
            self.ws.target,
            self.config,
            &upstream_fps,
            &rust_bindings,
        );

        let deps_dir = self.deps_dir();
        let archive_path = deps_dir.join(format!("lib{}.a", pkg.name));
        let meta_path = deps_dir.join(format!("{}.meta", pkg.name));
        let fingerprint_path = deps_dir.join(format!("{}.fingerprint", pkg.name));

        // 3. Check incremental cache (`Fresh`).
        let was_fresh = archive_path.is_file()
            && meta_path.is_file()
            && fingerprint_path.is_file()
            && fs::read_to_string(&fingerprint_path)
                .is_ok_and(|stored| stored.trim() == fingerprint);
        let described = format!(
            "{} v{} ({})",
            pkg.name,
            pkg.version,
            pkg.manifest_dir.display()
        );
        if was_fresh {
            if self.config.verbose {
                self.status(format!("       Fresh {described}"));
            }
        } else {
            // 4. Compile shared Finch library crate -> `.meta` + `EntryMode::Library` `.o` -> `lib<pkg>.a`.
            self.status(format!("   Compiling {described}"));

            let sema = run_sema_reporting(&pkg_input, self.ws.target, ImportGraph::Production)?;

            let meta_file =
                build_package_meta_file(pkg, &sema.package, self.ws.target, &fingerprint);
            let compiled_obj = Product::Library
                .lower(sema, self.ws.target, self.config.release)?
                .emit()?;

            fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
                action: "create deps directory",
                path: deps_dir.clone(),
                source,
            })?;

            archive_object_to_staticlib(&pkg.name, &compiled_obj.object_bytes, &archive_path)?;

            write_json_atomic(&meta_path, &meta_file)?;
            write_bytes_atomic(&fingerprint_path, fingerprint.as_bytes())?;
        }

        let built = BuiltLibrary {
            package_name: pkg.name.clone(),
            archive_path,
            meta_path,
            fingerprint_path,
            fingerprint,
            was_fresh,
        };
        self.built_libs.insert(pkg.name.clone(), built.clone());
        self.report.libraries.push(built.clone());
        Ok(built)
    }

    fn status(&mut self, line: String) {
        eprintln!("{line}");
        self.report.status_lines.push(line);
    }

    fn build_binary(
        &mut self,
        pkg: &PackageInfo,
        bin: &BinTarget,
    ) -> Result<BuiltBinary, BuildError> {
        // 1. Ensure all upstream shared Finch libraries AND `pkg`'s own lib (if present) are built first!
        let mut dep_fps: BTreeMap<String, String> = BTreeMap::new();
        let topo = self.ws.topo_order_for(&pkg.name, false)?;
        for dep_name in &topo {
            let dep_pkg = self.ws.package(dep_name)?;
            if dep_pkg.targets.lib.is_some() {
                let built_lib = self.ensure_library_built(dep_pkg)?;
                dep_fps.insert(dep_pkg.name.clone(), built_lib.fingerprint);
            }
        }

        // 2. Assemble full binary `PackageInput` and compute binary fingerprint.
        let (pkg_input, rust_bindings) = assemble_binary_package_input(
            self.ws,
            pkg,
            bin,
            &mut self.rust_cache,
            ImportGraph::Production,
        )?;
        let source_key = fingerprint::compute(
            pkg,
            Some(bin),
            &pkg_input,
            self.ws.target,
            self.config,
            &dep_fps,
            &rust_bindings,
        );

        let deps_dir = self.deps_dir();
        let binary_path = self.config.executable(self.ws, bin);
        let fp_path = deps_dir.join(format!("{}.bin.fingerprint", bin.name));

        // Validate native archives on a possible hit. On a cold build, report
        // Finch diagnostics before invoking Cargo or looking for a runtime.
        let stored = fs::read_to_string(&fp_path).ok();
        let candidate = if binary_path.is_file()
            && stored
                .as_ref()
                .is_some_and(|key| key.starts_with(&source_key))
        {
            Some(self.prepare_binary_link(&binary_path, &rust_bindings, &source_key)?)
        } else {
            None
        };
        if let Some(link) = &candidate
            && stored.as_ref() == Some(&link.fingerprint)
            && link
                .options
                .keep_object
                .as_ref()
                .is_none_or(|path| path.is_file())
        {
            if self.config.verbose {
                self.status(format!(
                    "       Fresh {} v{} (bin `{}`)",
                    pkg.name, pkg.version, bin.name
                ));
            }
            return Ok(BuiltBinary {
                package_name: pkg.name.clone(),
                bin_name: bin.name.clone(),
                binary_path,
                was_fresh: true,
            });
        }

        self.status(format!(
            "   Compiling {} v{} (bin `{}`)",
            pkg.name, pkg.version, bin.name
        ));

        let sema = run_sema_reporting(&pkg_input, self.ws.target, ImportGraph::Production)?;
        let compiled_obj = Product::Binary
            .lower(sema, self.ws.target, self.config.release)?
            .emit()?;

        let link = match candidate {
            Some(link) => link,
            None => self.prepare_binary_link(&binary_path, &rust_bindings, &source_key)?,
        };
        let linked: LinkedExecutable = link_executable(&compiled_obj, &link.options)?;

        fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            action: "create deps directory",
            path: deps_dir.clone(),
            source,
        })?;
        write_bytes_atomic(&fp_path, link.fingerprint.as_bytes())?;

        Ok(BuiltBinary {
            package_name: pkg.name.clone(),
            bin_name: bin.name.clone(),
            binary_path: linked.output_path,
            was_fresh: false,
        })
    }
}

pub(crate) fn run_sema_reporting(
    pkg_input: &PackageInput,
    target: SupportedTarget,
    graph: ImportGraph,
) -> Result<SemaOutput, BuildError> {
    let checked = run_sema_checked(pkg_input, target, graph)?;
    finchc::driver::report_warnings(&checked, ColorMode::Plain);
    Ok(checked)
}

/// Runs `finch_sema::check_package_for` and converts diagnostics to [`BuildError::Diagnostics`].
pub fn run_sema_checked(
    pkg_input: &PackageInput,
    target: SupportedTarget,
    graph: ImportGraph,
) -> Result<SemaOutput, BuildError> {
    let sema = check_package_for(pkg_input, SemaConfig { target }, graph);
    if !sema.is_ok() {
        return Err(BuildError::Diagnostics {
            source_map: sema.source_map,
            diagnostics: sema.diagnostics,
        });
    }
    Ok(sema)
}

/// Assembles a [`PackageInput`] for a library package + its transitive Finch and `[rust.*]` deps.
pub fn assemble_library_package_input(
    ws: &Workspace,
    pkg: &PackageInfo,
    rust_cache: &mut BTreeMap<String, ResolvedRustBinding>,
    graph: ImportGraph,
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    let modules = load_library_modules(pkg, &pkg.name)?;
    assemble_package_input(ws, pkg, pkg.name.clone(), modules, rust_cache, graph)
}

/// Assembles a [`PackageInput`] for a binary target + its package's library (if any) +
/// all transitive Finch and `[rust.*]` dependencies.
pub fn assemble_binary_package_input(
    ws: &Workspace,
    pkg: &PackageInfo,
    bin: &BinTarget,
    rust_cache: &mut BTreeMap<String, ResolvedRustBinding>,
    graph: ImportGraph,
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    // A standalone main shares its module with sibling source files. All
    // other entry points live in their own module and can import the library.
    let (root, modules) = if pkg.targets.lib.is_none() && bin.is_default_main {
        (pkg.name.clone(), load_pure_main_modules(pkg)?)
    } else {
        let root = format!("__bin_{}", bin.name);
        let source = read_source(&bin.path, "read binary source")?;
        (
            root.clone(),
            modules_beside_library(pkg, root, &pkg.name, &bin.path, source)?,
        )
    };
    assemble_package_input(ws, pkg, root, modules, rust_cache, graph)
}

/// Assembles an integration suite as a package of its own, so that it sees
/// only the `pub` API of the library and follows the rules for trait owners.
pub(crate) fn assemble_integration_test_input(
    ws: &Workspace,
    pkg: &PackageInfo,
    suite: &IntegrationTestTarget,
    rust_cache: &mut BTreeMap<String, ResolvedRustBinding>,
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    let root = format!("__test_{}", suite.name);
    let package = format!("__test_{}_{}", pkg.name, suite.name);
    let source = read_source(&suite.path, "read integration test file")?;
    let modules = modules_beside_library(pkg, root.clone(), &package, &suite.path, source)?;
    let (mut input, bindings) =
        assemble_package_input(ws, pkg, root, modules, rust_cache, ImportGraph::Tests)?;
    input.package_name = package;
    Ok((input, bindings))
}

pub(crate) fn read_source(path: &Path, action: &'static str) -> Result<String, BuildError> {
    fs::read_to_string(path).map_err(|source| BuildError::Io {
        action,
        path: path.to_path_buf(),
        source,
    })
}

/// A module of one file, followed by the library that it can import.
fn modules_beside_library(
    pkg: &PackageInfo,
    name: String,
    package: &str,
    path: &Path,
    source: String,
) -> Result<Vec<ModuleInput>, BuildError> {
    let mut modules = vec![ModuleInput {
        name,
        package_name: Some(package.to_string()),
        files: vec![(path.display().to_string(), source)],
    }];
    if pkg.targets.lib.is_some() {
        modules.extend(load_library_modules(pkg, &pkg.name)?);
    }
    Ok(modules)
}

fn assemble_package_input(
    ws: &Workspace,
    pkg: &PackageInfo,
    root_module_name: String,
    mut modules: Vec<ModuleInput>,
    rust_cache: &mut BTreeMap<String, ResolvedRustBinding>,
    graph: ImportGraph,
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    let mut collector = DepCollector::new(rust_cache);
    collector.collect_package_rust_deps(pkg, ws.target)?;
    collector.collect_transitive_deps(ws, pkg, graph != ImportGraph::Production)?;
    modules.extend(collector.dep_modules);

    let input = PackageInput {
        package_name: pkg.name.clone(),
        root_module_name,
        modules,
        external_modules: collector.external_modules,
    };
    Ok((input, collector.rust_bindings))
}

/// Stateful collector for deduplicated transitive Finch library modules and
/// `[rust.*]` external bindings across a package dependency DAG.
pub struct DepCollector<'a> {
    rust_cache: &'a mut BTreeMap<String, ResolvedRustBinding>,
    pub dep_modules: Vec<ModuleInput>,
    pub rust_bindings: Vec<ResolvedRustBinding>,
    pub external_modules: Vec<ExternalModuleSummary>,
}

impl<'a> DepCollector<'a> {
    /// Creates a new dependency collector sharing `rust_cache`.
    pub fn new(rust_cache: &'a mut BTreeMap<String, ResolvedRustBinding>) -> Self {
        Self {
            rust_cache,
            dep_modules: Vec::new(),
            rust_bindings: Vec::new(),
            external_modules: Vec::new(),
        }
    }

    /// Collects deduplicated `[rust.*]` bindings declared on `pkg`.
    pub fn collect_package_rust_deps(
        &mut self,
        pkg: &PackageInfo,
        target: SupportedTarget,
    ) -> Result<(), BuildError> {
        for (rust_alias, rust_cfg) in &pkg.rust_deps {
            let key = format!("{}:{rust_alias}", pkg.name);
            let resolved = if let Some(cached) = self.rust_cache.get(&key) {
                cached.clone()
            } else {
                let item =
                    ResolvedRustBinding::resolve(&pkg.manifest_dir, rust_alias, rust_cfg, target)?;
                self.rust_cache.insert(key, item.clone());
                item
            };
            resolved.register(
                &pkg.name,
                &mut self.rust_bindings,
                &mut self.external_modules,
            )?;
        }
        Ok(())
    }

    /// Collects deduplicated library `ModuleInput`s and `[rust.*]` bindings for all
    /// transitive dependencies of `root_pkg` (optionally including `[dev-dependencies]`).
    pub fn collect_transitive_deps(
        &mut self,
        ws: &Workspace,
        root_pkg: &PackageInfo,
        include_root_dev_deps: bool,
    ) -> Result<(), BuildError> {
        let mut seen_mod_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut visited_pkgs: BTreeSet<String> = BTreeSet::new();
        visited_pkgs.insert(root_pkg.name.clone());

        let mut queue: Vec<(String, String)> = Vec::new();
        for edge in root_pkg.dependencies.values() {
            queue.push((edge.package_name.clone(), edge.alias.clone()));
        }
        if include_root_dev_deps {
            for edge in root_pkg.dev_dependencies.values() {
                queue.push((edge.package_name.clone(), edge.alias.clone()));
            }
        }

        while let Some((dep_pkg_name, import_alias)) = queue.pop() {
            let dep_pkg = ws.package(&dep_pkg_name)?;
            if seen_mod_keys.insert((dep_pkg_name.clone(), import_alias.clone())) {
                let dep_mods = load_library_modules(dep_pkg, &import_alias)?;
                self.dep_modules.extend(dep_mods);
            }

            if visited_pkgs.insert(dep_pkg_name) {
                self.collect_package_rust_deps(dep_pkg, ws.target)?;
                for sub_edge in dep_pkg.dependencies.values() {
                    queue.push((sub_edge.package_name.clone(), sub_edge.alias.clone()));
                }
            }
        }

        Ok(())
    }
}

fn write_check_metadata(
    ws: &Workspace,
    pkg: &PackageInfo,
    sema: &SemaOutput,
    config: &BuildConfig,
) -> Result<(), BuildError> {
    // A check can describe edits that never get built. Keep it separate
    // from the metadata paired with the last successful static archive.
    let check_dir = ws
        .target_dir
        .join(config.profile_dir_name())
        .join("deps/check");
    fs::create_dir_all(&check_dir).map_err(|source| BuildError::Io {
        action: "create check metadata directory",
        path: check_dir.clone(),
        source,
    })?;
    let meta_path = check_dir.join(format!("{}.meta", pkg.name));
    let meta_file = build_package_meta_file(pkg, &sema.package, ws.target, "check");
    write_json_atomic(&meta_path, &meta_file)
}

fn build_package_meta_file(
    pkg: &PackageInfo,
    typed_pkg: &finch_sema::TypedPackage,
    target: SupportedTarget,
    fingerprint: &str,
) -> PackageMetaFile {
    let prefix = format!("{}.", pkg.name);
    let mut summaries = Vec::new();
    for (&mid, hmod) in &typed_pkg.modules {
        if (hmod.name == pkg.name || hmod.name.starts_with(&prefix))
            && let Some(summary) =
                ModuleSummary::from_typed_package(typed_pkg, mid, target, BTreeMap::new())
        {
            summaries.push(summary);
        }
    }
    PackageMetaFile {
        package_name: pkg.name.clone(),
        version: pkg.version.clone(),
        target: target.canonical_triple().to_string(),
        abi_version: ABI_VERSION,
        compiler_version: COMPILER_VERSION.to_string(),
        fingerprint: fingerprint.to_string(),
        modules: summaries,
    }
}

/// Archives a compiled native `.o` object into `archive_path` (`lib<pkg>.a`) via `/usr/bin/ar rcs`.
pub fn archive_object_to_staticlib(
    pkg_name: &str,
    object_bytes: &[u8],
    archive_path: &Path,
) -> Result<(), BuildError> {
    let parent = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| BuildError::Io {
        action: "create archive parent directory",
        path: parent.to_path_buf(),
        source,
    })?;

    let tmp_dir = ScopedTempDir::create_in(parent, "finch-ar")?;

    let obj_path = tmp_dir.path().join(format!("{pkg_name}.o"));
    fs::write(&obj_path, object_bytes).map_err(|source| BuildError::Io {
        action: "write library object file",
        path: obj_path.clone(),
        source,
    })?;

    let staged_archive = tmp_dir.path().join(format!("lib{pkg_name}.a"));
    let ar_bin = if Path::new("/usr/bin/ar").is_file() {
        "/usr/bin/ar"
    } else {
        "ar"
    };

    let output = Command::new(ar_bin)
        .arg("rcs")
        .arg(&staged_archive)
        .arg(&obj_path)
        .output()
        .map_err(|source| BuildError::Io {
            action: "invoke archiver `ar`",
            path: PathBuf::from(ar_bin),
            source,
        })?;

    if !output.status.success() {
        return Err(BuildError::ArchiveFailed {
            archive: archive_path.to_path_buf(),
            tool: ar_bin.to_string(),
            status_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    fs::rename(&staged_archive, archive_path).map_err(|source| BuildError::Io {
        action: "install static archive",
        path: archive_path.to_path_buf(),
        source,
    })?;

    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), BuildError> {
    let json = serde_json::to_string_pretty(value).map_err(|err| BuildError::Serialize {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    write_bytes_atomic(path, json.as_bytes())
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), BuildError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| BuildError::Io {
        action: "create output parent directory",
        path: parent.to_path_buf(),
        source,
    })?;

    let seq = next_temp_seq();
    let pid = std::process::id();
    let staged_path = parent.join(format!(".finch-tmp-{pid}-{seq}"));
    fs::write(&staged_path, bytes).map_err(|source| BuildError::Io {
        action: "write temporary file",
        path: staged_path.clone(),
        source,
    })?;
    if let Err(source) = fs::rename(&staged_path, path) {
        let _ = fs::remove_file(&staged_path);
        return Err(BuildError::Io {
            action: "install output file",
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn next_temp_seq() -> u64 {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

struct ScopedTempDir {
    path: PathBuf,
}

impl ScopedTempDir {
    fn create_in(parent: &Path, prefix: &str) -> Result<Self, BuildError> {
        let seq = next_temp_seq();
        let pid = std::process::id();
        let dir = parent.join(format!(".{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&dir).map_err(|source| BuildError::Io {
            action: "create temporary archive directory",
            path: dir.clone(),
            source,
        })?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
