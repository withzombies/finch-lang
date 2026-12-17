//! Topological multi-project build orchestrator, shared Finch crate archiving
//! (`target/{debug,release}/deps/lib<pkg>.a` + `.meta` + `.fingerprint`),
//! incremental `Fresh` tracking, and native executable linking.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_bindgen::{
    BindgenError, GeneratedPackageBinding, RustPackageConfig, build_generated_wrapper_staticlib,
    generate_rust_external_module,
};
use finch_codegen::{
    CodegenError, CodegenOptions, EntryMode, LinkError, LinkOptions, LinkedExecutable, OptLevel,
    compile_module, link_executable,
};
use finch_diagnostics::{ColorMode, DiagnosticBag, DiagnosticEmitter, SourceMap};
use finch_mir::{LowerOptions, lower_typed_package};
use finch_sema::{
    ExternalModuleSummary, ModuleInput, ModuleSummary, PackageInput, SemaConfig, SemaOutput,
    check_package,
};
use finchc::{RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib};
use serde::{Deserialize, Serialize};

use crate::workspace::{
    BinTarget, PackageInfo, Workspace, WorkspaceError, load_library_modules, load_pure_main_modules,
};

/// Compiler version embedded in build fingerprints and `.meta` artifacts.
pub const COMPILER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Resolved `[rust.<pkg>]` dependency ready for semantic checking and staticlib linking.
#[derive(Debug, Clone)]
pub struct ResolvedRustBinding {
    pub package_name: String,
    pub manifest_dir: PathBuf,
    pub config: RustPackageConfig,
    pub binding: GeneratedPackageBinding,
    pub external_module: ExternalModuleSummary,
}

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

    /// Returns the Cranelift optimization level for this profile.
    pub const fn opt_level(&self) -> OptLevel {
        if self.release {
            OptLevel::Speed
        } else {
            OptLevel::None
        }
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

                let (pkg_input, _rust_list) =
                    assemble_library_package_input(ws, dep_pkg, &mut rust_cache)?;
                let sema = run_sema_checked(&pkg_input, ws.target)?;
                write_package_meta_only(ws, dep_pkg, &sema, config)?;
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

            let (pkg_input, _rust_list) =
                assemble_binary_package_input(ws, pkg, bin, &mut rust_cache)?;
            let _ = run_sema_checked(&pkg_input, ws.target)?;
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

struct BuildSession<'a> {
    ws: &'a Workspace,
    config: &'a BuildConfig,
    built_libs: BTreeMap<String, BuiltLibrary>,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    rust_archives: BTreeMap<String, PathBuf>,
    runtime_lib: Option<PathBuf>,
    report: BuildReport,
}

impl<'a> BuildSession<'a> {
    fn new(ws: &'a Workspace, config: &'a BuildConfig) -> Self {
        Self {
            ws,
            config,
            built_libs: BTreeMap::new(),
            rust_cache: BTreeMap::new(),
            rust_archives: BTreeMap::new(),
            runtime_lib: None,
            report: BuildReport::default(),
        }
    }

    fn profile_dir(&self) -> PathBuf {
        self.ws.target_dir.join(self.config.profile_dir_name())
    }

    fn deps_dir(&self) -> PathBuf {
        self.profile_dir().join("deps")
    }

    fn ensure_runtime_lib(&mut self) -> Result<PathBuf, BuildError> {
        if let Some(existing) = &self.runtime_lib {
            return Ok(existing.clone());
        }
        let rt = locate_runtime_lib(&RuntimeSearchConfig {
            explicit_path: self.config.runtime_lib.clone(),
            env_override: None,
            exe_path_override: None,
            workspace_search_start: None,
            release: self.config.release,
            allow_cargo_build: true,
        })?;
        self.runtime_lib = Some(rt.clone());
        Ok(rt)
    }

    fn ensure_rust_archives(
        &mut self,
        bindings: &[ResolvedRustBinding],
    ) -> Result<Vec<PathBuf>, BuildError> {
        let mut archives = Vec::with_capacity(bindings.len());
        for b in bindings {
            if let Some(cached) = self.rust_archives.get(&b.package_name) {
                archives.push(cached.clone());
                continue;
            }
            let archive = build_generated_wrapper_staticlib(
                &b.binding,
                &b.manifest_dir,
                &b.config,
                self.ws.target,
                &self.ws.cache_dir,
                self.config.release,
            )?;
            self.rust_archives
                .insert(b.package_name.clone(), archive.clone());
            archives.push(archive);
        }
        Ok(archives)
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
        let (pkg_input, rust_bindings) =
            assemble_library_package_input(self.ws, pkg, &mut self.rust_cache)?;
        let fingerprint = compute_library_fingerprint(
            pkg,
            self.ws.target,
            self.config,
            &upstream_fps,
            &rust_bindings,
        )?;

        let deps_dir = self.deps_dir();
        let archive_path = deps_dir.join(format!("lib{}.a", pkg.name));
        let meta_path = deps_dir.join(format!("{}.meta", pkg.name));
        let fingerprint_path = deps_dir.join(format!("{}.fingerprint", pkg.name));

        // 3. Check incremental cache (`Fresh`).
        if archive_path.is_file()
            && meta_path.is_file()
            && fingerprint_path.is_file()
            && let Ok(stored_fp) = fs::read_to_string(&fingerprint_path)
            && stored_fp.trim() == fingerprint
        {
            if self.config.verbose {
                let line = format!(
                    "       Fresh {} v{} ({})",
                    pkg.name,
                    pkg.version,
                    pkg.manifest_dir.display()
                );
                eprintln!("{line}");
                self.report.status_lines.push(line);
            }
            let built = BuiltLibrary {
                package_name: pkg.name.clone(),
                archive_path,
                meta_path,
                fingerprint_path,
                fingerprint,
                was_fresh: true,
            };
            self.built_libs.insert(pkg.name.clone(), built.clone());
            self.report.libraries.push(built.clone());
            return Ok(built);
        }

        // 4. Compile shared Finch library crate -> `.meta` + `EntryMode::Library` `.o` -> `lib<pkg>.a`.
        let line = format!(
            "   Compiling {} v{} ({})",
            pkg.name,
            pkg.version,
            pkg.manifest_dir.display()
        );
        eprintln!("{line}");
        self.report.status_lines.push(line);

        let sema = run_sema_checked(&pkg_input, self.ws.target)?;

        let lower_opts = LowerOptions {
            debug_assertions: !self.config.release,
            optimize: self.config.release,
            test_mode: false,
        };
        let mir_module = lower_typed_package(&sema.package, &lower_opts).map_err(|bag| {
            BuildError::MirLowering {
                source_map: sema.source_map,
                diagnostics: bag,
            }
        })?;

        let cg_opts = CodegenOptions::for_target(self.ws.target)
            .with_opt_level(self.config.opt_level())
            .with_entry_mode(EntryMode::Library);
        let compiled_obj = compile_module(&mir_module, &cg_opts)?;

        fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            action: "create deps directory",
            path: deps_dir.clone(),
            source,
        })?;

        archive_object_to_staticlib(&pkg.name, &compiled_obj.object_bytes, &archive_path)?;

        let meta_file = build_package_meta_file(pkg, &sema.package, self.ws.target, &fingerprint);
        write_json_atomic(&meta_path, &meta_file)?;
        write_bytes_atomic(&fingerprint_path, fingerprint.as_bytes())?;

        let built = BuiltLibrary {
            package_name: pkg.name.clone(),
            archive_path,
            meta_path,
            fingerprint_path,
            fingerprint,
            was_fresh: false,
        };
        self.built_libs.insert(pkg.name.clone(), built.clone());
        self.report.libraries.push(built.clone());
        Ok(built)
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
        let (pkg_input, rust_bindings) =
            assemble_binary_package_input(self.ws, pkg, bin, &mut self.rust_cache)?;
        let fingerprint = compute_binary_fingerprint(
            pkg,
            bin,
            self.ws.target,
            self.config,
            &dep_fps,
            &rust_bindings,
        )?;

        let profile_dir = self.profile_dir();
        let deps_dir = self.deps_dir();
        let binary_path = profile_dir.join(&bin.name);
        let fp_path = deps_dir.join(format!("{}.bin.fingerprint", bin.name));

        if binary_path.is_file()
            && fp_path.is_file()
            && let Ok(stored_fp) = fs::read_to_string(&fp_path)
            && stored_fp.trim() == fingerprint
        {
            if self.config.verbose {
                let line = format!(
                    "       Fresh {} v{} (bin `{}`)",
                    pkg.name, pkg.version, bin.name
                );
                eprintln!("{line}");
                self.report.status_lines.push(line);
            }
            return Ok(BuiltBinary {
                package_name: pkg.name.clone(),
                bin_name: bin.name.clone(),
                binary_path,
                was_fresh: true,
            });
        }

        let line = format!(
            "   Compiling {} v{} (bin `{}`)",
            pkg.name, pkg.version, bin.name
        );
        eprintln!("{line}");
        self.report.status_lines.push(line);

        let sema = run_sema_checked(&pkg_input, self.ws.target)?;
        let lower_opts = LowerOptions {
            debug_assertions: !self.config.release,
            optimize: self.config.release,
            test_mode: false,
        };
        let mir_module = lower_typed_package(&sema.package, &lower_opts).map_err(|bag| {
            BuildError::MirLowering {
                source_map: sema.source_map,
                diagnostics: bag,
            }
        })?;

        let cg_opts = CodegenOptions::for_target(self.ws.target)
            .with_opt_level(self.config.opt_level())
            .with_entry_mode(EntryMode::RuntimeMain);
        let compiled_obj = compile_module(&mir_module, &cg_opts)?;

        let runtime_lib = self.ensure_runtime_lib()?;
        let rust_archives = self.ensure_rust_archives(&rust_bindings)?;

        let mut link_opts =
            LinkOptions::new(self.ws.target, &binary_path).with_runtime_lib(&runtime_lib);
        for archive in &rust_archives {
            link_opts = link_opts.with_extra_lib(archive);
        }
        let linked: LinkedExecutable = link_executable(&compiled_obj, &link_opts)?;

        fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
            action: "create deps directory",
            path: deps_dir.clone(),
            source,
        })?;
        write_bytes_atomic(&fp_path, fingerprint.as_bytes())?;

        Ok(BuiltBinary {
            package_name: pkg.name.clone(),
            bin_name: bin.name.clone(),
            binary_path: linked.output_path,
            was_fresh: false,
        })
    }
}

/// Runs `finch_sema::check_package` and converts diagnostics to [`BuildError::Diagnostics`].
pub fn run_sema_checked(
    pkg_input: &PackageInput,
    target: SupportedTarget,
) -> Result<SemaOutput, BuildError> {
    let sema = check_package(pkg_input, SemaConfig { target });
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
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    let mut modules = load_library_modules(pkg, &pkg.name)?;
    let mut collector = DepCollector::new(rust_cache);
    collector.collect_package_rust_deps(pkg, ws.target)?;
    collector.collect_transitive_deps(ws, pkg, false)?;
    modules.extend(collector.dep_modules);

    let input = PackageInput {
        package_name: pkg.name.clone(),
        root_module_name: pkg.name.clone(),
        modules,
        external_modules: collector.external_modules,
    };
    Ok((input, collector.rust_bindings))
}

/// Assembles a [`PackageInput`] for a binary target + its package's library (if any) +
/// all transitive Finch and `[rust.*]` dependencies.
pub fn assemble_binary_package_input(
    ws: &Workspace,
    pkg: &PackageInfo,
    bin: &BinTarget,
    rust_cache: &mut BTreeMap<String, ResolvedRustBinding>,
) -> Result<(PackageInput, Vec<ResolvedRustBinding>), BuildError> {
    let mut modules = Vec::new();
    let root_module_name: String;

    if pkg.targets.lib.is_some() {
        // Package has a library target (`src/lib.finch`): include the library as `<pkg>`
        // and the binary entry as `__bin_<bin.name>` so the binary can `import <pkg>`.
        root_module_name = format!("__bin_{}", bin.name);
        let bin_src = fs::read_to_string(&bin.path).map_err(|source| BuildError::Io {
            action: "read binary source",
            path: bin.path.clone(),
            source,
        })?;
        modules.push(ModuleInput {
            name: root_module_name.clone(),
            package_name: Some(pkg.name.clone()),
            files: vec![(bin.path.display().to_string(), bin_src)],
        });
        let lib_mods = load_library_modules(pkg, &pkg.name)?;
        modules.extend(lib_mods);
    } else if bin.is_default_main {
        // Pure binary package without `src/lib.finch`: `src/main.finch` shares root module `<pkg>`
        // with any sibling `.finch` files and non-`bin` subdirectories under `src/`.
        root_module_name = pkg.name.clone();
        let main_mods = load_pure_main_modules(pkg)?;
        modules.extend(main_mods);
    } else {
        // Additional binary `src/bin/<name>.finch` in a package without `src/lib.finch`.
        root_module_name = format!("__bin_{}", bin.name);
        let bin_src = fs::read_to_string(&bin.path).map_err(|source| BuildError::Io {
            action: "read binary source",
            path: bin.path.clone(),
            source,
        })?;
        modules.push(ModuleInput {
            name: root_module_name.clone(),
            package_name: Some(pkg.name.clone()),
            files: vec![(bin.path.display().to_string(), bin_src)],
        });
    }

    let mut collector = DepCollector::new(rust_cache);
    collector.collect_package_rust_deps(pkg, ws.target)?;
    collector.collect_transitive_deps(ws, pkg, false)?;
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
    seen_rust: BTreeSet<String>,
    pub dep_modules: Vec<ModuleInput>,
    pub rust_bindings: Vec<ResolvedRustBinding>,
    pub external_modules: Vec<ExternalModuleSummary>,
}

impl<'a> DepCollector<'a> {
    /// Creates a new dependency collector sharing `rust_cache`.
    pub fn new(rust_cache: &'a mut BTreeMap<String, ResolvedRustBinding>) -> Self {
        Self {
            rust_cache,
            seen_rust: BTreeSet::new(),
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
            if !self.seen_rust.insert(rust_alias.clone()) {
                continue;
            }
            let resolved = if let Some(cached) = self.rust_cache.get(rust_alias) {
                cached.clone()
            } else {
                let (binding, external) =
                    generate_rust_external_module(&pkg.manifest_dir, rust_alias, rust_cfg, target)?;
                let item = ResolvedRustBinding {
                    package_name: rust_alias.clone(),
                    manifest_dir: pkg.manifest_dir.clone(),
                    config: rust_cfg.clone(),
                    binding,
                    external_module: external,
                };
                self.rust_cache.insert(rust_alias.clone(), item.clone());
                item
            };
            self.external_modules.push(resolved.external_module.clone());
            self.rust_bindings.push(resolved);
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

fn write_package_meta_only(
    ws: &Workspace,
    pkg: &PackageInfo,
    sema: &SemaOutput,
    config: &BuildConfig,
) -> Result<(), BuildError> {
    let deps_dir = ws.target_dir.join(config.profile_dir_name()).join("deps");
    fs::create_dir_all(&deps_dir).map_err(|source| BuildError::Io {
        action: "create deps directory",
        path: deps_dir.clone(),
        source,
    })?;
    let meta_path = deps_dir.join(format!("{}.meta", pkg.name));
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

fn compute_library_fingerprint(
    pkg: &PackageInfo,
    target: SupportedTarget,
    config: &BuildConfig,
    upstream_fps: &BTreeMap<String, String>,
    rust_bindings: &[ResolvedRustBinding],
) -> Result<String, BuildError> {
    let mut hasher = Fnv1aHasher::new();
    hasher.update_str("finch-lib-v1");
    hasher.update_str(COMPILER_VERSION);
    hasher.update_u64(u64::from(ABI_VERSION));
    hasher.update_str(target.canonical_triple());
    hasher.update_str(config.profile_dir_name());
    hasher.update_str(&pkg.name);
    hasher.update_str(&pkg.version);

    let manifest_bytes = fs::read(&pkg.manifest_path).map_err(|source| BuildError::Io {
        action: "read manifest for fingerprint",
        path: pkg.manifest_path.clone(),
        source,
    })?;
    hasher.update_bytes(&manifest_bytes);

    let lib_mods = load_library_modules(pkg, &pkg.name)?;
    for m in &lib_mods {
        hasher.update_str(&m.name);
        for (file_name, content) in &m.files {
            hasher.update_str(file_name);
            hasher.update_str(content);
        }
    }

    for (dep_name, dep_fp) in upstream_fps {
        hasher.update_str("dep:");
        hasher.update_str(dep_name);
        hasher.update_str(dep_fp);
    }

    for rb in rust_bindings {
        hasher.update_str("rust:");
        hasher.update_str(&rb.package_name);
        hasher.update_u64(rb.binding.summary.fingerprint);
    }

    Ok(hasher.finish_hex())
}

fn compute_binary_fingerprint(
    pkg: &PackageInfo,
    bin: &BinTarget,
    target: SupportedTarget,
    config: &BuildConfig,
    dep_fps: &BTreeMap<String, String>,
    rust_bindings: &[ResolvedRustBinding],
) -> Result<String, BuildError> {
    let mut hasher = Fnv1aHasher::new();
    hasher.update_str("finch-bin-v1");
    hasher.update_str(COMPILER_VERSION);
    hasher.update_u64(u64::from(ABI_VERSION));
    hasher.update_str(target.canonical_triple());
    hasher.update_str(config.profile_dir_name());
    hasher.update_str(&pkg.name);
    hasher.update_str(&bin.name);

    let manifest_bytes = fs::read(&pkg.manifest_path).map_err(|source| BuildError::Io {
        action: "read manifest for fingerprint",
        path: pkg.manifest_path.clone(),
        source,
    })?;
    hasher.update_bytes(&manifest_bytes);

    if pkg.targets.lib.is_none() && bin.is_default_main {
        let mods = load_pure_main_modules(pkg)?;
        for m in &mods {
            hasher.update_str(&m.name);
            for (file_name, content) in &m.files {
                hasher.update_str(file_name);
                hasher.update_str(content);
            }
        }
    } else {
        let bin_bytes = fs::read(&bin.path).map_err(|source| BuildError::Io {
            action: "read binary source for fingerprint",
            path: bin.path.clone(),
            source,
        })?;
        hasher.update_bytes(&bin_bytes);
    }

    for (dep_name, dep_fp) in dep_fps {
        hasher.update_str("dep:");
        hasher.update_str(dep_name);
        hasher.update_str(dep_fp);
    }

    for rb in rust_bindings {
        hasher.update_str("rust:");
        hasher.update_str(&rb.package_name);
        hasher.update_u64(rb.binding.summary.fingerprint);
    }

    Ok(hasher.finish_hex())
}

struct Fnv1aHasher {
    lo: u64,
    hi: u64,
}

impl Fnv1aHasher {
    const fn new() -> Self {
        Self {
            lo: 0xcbf2_9ce4_8422_2325,
            hi: 0x8422_2325_cbf2_9ce4,
        }
    }

    fn update_bytes(&mut self, bytes: &[u8]) {
        self.update_u64(bytes.len() as u64);
        for &b in bytes {
            self.lo ^= u64::from(b);
            self.lo = self.lo.wrapping_mul(0x0100_0000_01b3);
            self.hi ^= u64::from(b).wrapping_add(0x9e);
            self.hi = self.hi.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn update_str(&mut self, s: &str) {
        self.update_bytes(s.as_bytes());
    }

    fn update_u64(&mut self, value: u64) {
        for b in value.to_le_bytes() {
            self.lo ^= u64::from(b);
            self.lo = self.lo.wrapping_mul(0x0100_0000_01b3);
            self.hi ^= u64::from(b) ^ 0x5a;
            self.hi = self.hi.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish_hex(&self) -> String {
        format!("{:016x}{:016x}", self.hi, self.lo)
    }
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
