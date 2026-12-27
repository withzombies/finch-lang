//! Topological multi-project build orchestrator, shared Finch crate archiving
//! (`target/{debug,release}/deps/lib<pkg>.a` + `.meta` + `.fingerprint`),
//! incremental `Fresh` tracking, and native executable linking.

mod fingerprint;

use core::fmt;
use finchc::driver::{ScopedDir, unique_name};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_bindgen::rust_lock::{RUST_LOCK_FILE_NAME, lock_wrappers};
use finch_bindgen::{BindgenError, CargoPolicy, RustImport, build_generated_wrapper_staticlib};
use finch_codegen::{
    CodegenError, LinkError, LinkOptions, LinkedExecutable, link_objects, packed_symbols,
};
use finch_diagnostics::ColorMode;
use finch_sema::{
    ExternalModuleSummary, ImportGraph, ModuleInput, ModuleSummary, PackageInput, PackedModule,
    SemaConfig, SemaOutput, check_package_for,
};
pub use finchc::ResolvedRustDep as ResolvedRustBinding;
use finchc::backend::{LoweringError, Product};
use finchc::{DriverError, RuntimeLocateError, RuntimeSearchConfig, locate_runtime_lib};
use serde::{Deserialize, Serialize};

use crate::packed::{self, PackedFolder, Record};
use crate::sources::{SourceError, write_lock_file};
use crate::test_support;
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
    /// The public declarations as text, which `finch publish` compares
    /// with those of the release before.
    #[serde(default)]
    pub api: finch_sema::api::Listing,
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
    /// The compiler, the linker or a file failed.
    Driver(DriverError),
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
    /// A folder of `[files]` cannot be packed.
    Files {
        manifest: PathBuf,
        name: String,
        reason: String,
    },
}

finchc::wrap_errors!(BuildError {
    Workspace(WorkspaceError),
    Driver(DriverError),
    Driver(BindgenError),
    Driver(LoweringError),
    Driver(CodegenError),
    Driver(LinkError),
    Driver(RuntimeLocateError),
});

impl BuildError {
    /// Renders this error into plain or ANSI diagnostic text.
    pub fn render(&self, color: ColorMode) -> String {
        match self {
            Self::Driver(err) => err.render(color),
            Self::Workspace(err) => format!("error: {err}\n"),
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
            Self::Files {
                manifest,
                name,
                reason,
            } => format!(
                "error: cannot pack `{name}` of `[files]` in `{}`: {reason}\n",
                manifest.display()
            ),
            Self::Serialize { path, message } => {
                format!(
                    "error: failed to serialize `{}`: {message}\n",
                    path.display()
                )
            }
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
                let line = format!("    Checking {}", ws.describe(dep_pkg));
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

        // Always build upstream shared Finch library dependencies.
        session.ensure_upstream_built(pkg)?;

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
                    release: config.release,
                    allow_cargo_build: true,
                    ..Default::default()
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
    packed: Vec<PackedFolder>,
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
        stem: &str,
        bindings: &[ResolvedRustBinding],
        source_key: &str,
        packed: Vec<PackedFolder>,
    ) -> Result<BinaryLink, BuildError> {
        let options = self
            .native
            .link_options(self.ws, self.config, output, bindings)?;
        let fingerprint = fingerprint::binary(source_key, &options, &packed)?;
        // The debugger on macOS reads this file. Everywhere, a build that finds
        // only native code changed links it again.
        let options = options.with_keep_object(self.deps_dir().join(format!("{stem}.finch.o")));
        Ok(BinaryLink {
            options,
            fingerprint,
            packed,
        })
    }

    /// Build the libraries that `pkg` uses, in topological order, and return
    /// their fingerprints by package name.
    fn ensure_upstream_built(
        &mut self,
        pkg: &PackageInfo,
    ) -> Result<BTreeMap<String, String>, BuildError> {
        let mut fingerprints = BTreeMap::new();
        for name in self.ws.topo_order_for(&pkg.name, false)? {
            let dep = self.ws.package(&name)?;
            if name != pkg.name && dep.targets.lib.is_some() {
                fingerprints.insert(name, self.ensure_library_built(dep)?.fingerprint);
            }
        }
        Ok(fingerprints)
    }

    fn ensure_library_built(&mut self, pkg: &PackageInfo) -> Result<BuiltLibrary, BuildError> {
        if let Some(existing) = self.built_libs.get(&pkg.name) {
            return Ok(existing.clone());
        }

        // 1. Build direct & transitive upstream library dependencies first (topological order).
        let upstream_fps = self.ensure_upstream_built(pkg)?;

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
        )?;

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
        let described = self.ws.describe(pkg);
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

            fs::create_dir_all(&deps_dir)
                .map_err(DriverError::io("create deps directory", &deps_dir))?;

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
        let mut dep_fps = self.ensure_upstream_built(pkg)?;
        if pkg.targets.lib.is_some() {
            let own = self.ensure_library_built(pkg)?;
            dep_fps.insert(pkg.name.clone(), own.fingerprint);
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
        )?;

        let deps_dir = self.deps_dir();
        let binary_path = self.config.executable(self.ws, bin);
        // Packages of a workspace may share a binary name.
        let stem = format!("{}--{}", pkg.name, bin.name);
        let fp_path = deps_dir.join(format!("{stem}.bin.fingerprint"));

        // Validate native archives on a possible hit. On a cold build, report
        // Finch diagnostics before invoking Cargo or looking for a runtime.
        let stored = fs::read_to_string(&fp_path).ok();
        // The last build of the same sources tells which packed folders they use.
        let record_path = deps_dir.join(format!("{stem}.files.json"));
        let record = if pkg_input.packed_modules.is_empty() {
            None
        } else {
            Some(Record::read(&record_path))
        };
        let candidate = if binary_path.is_file()
            && record.as_ref().is_none_or(|r| r.source_key == source_key)
            && stored
                .as_ref()
                .is_some_and(|key| key.starts_with(&source_key))
        {
            let used = record.as_ref().map(Record::used).unwrap_or_default();
            let packed = packed::pack(self.ws, &pkg_input, &used)?;
            Some(self.prepare_binary_link(
                &binary_path,
                &stem,
                &rust_bindings,
                &source_key,
                packed,
            )?)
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

        let object_key_path = deps_dir.join(format!("{stem}.object.key"));
        let kept = candidate.as_ref().and_then(|link| {
            let object = fs::read(link.options.keep_object.as_ref()?).ok()?;
            let key = fs::read_to_string(&object_key_path).ok()?;
            (key == fingerprint::object(&source_key, &object)).then_some(object)
        });
        let action = if kept.is_some() {
            "  Linking"
        } else {
            "Compiling"
        };
        self.status(format!(
            "   {action} {} v{} (bin `{}`)",
            pkg.name, pkg.version, bin.name
        ));

        let object = match kept {
            Some(object) => object,
            None => {
                let sema = run_sema_reporting(&pkg_input, self.ws.target, ImportGraph::Production)?;
                Product::Binary
                    .lower(sema, self.ws.target, self.config.release)?
                    .emit()?
                    .object_bytes
            }
        };

        let link = match candidate {
            Some(link) => link,
            None => {
                let packed = packed::pack(self.ws, &pkg_input, &packed_symbols(&object)?)?;
                self.prepare_binary_link(&binary_path, &stem, &rust_bindings, &source_key, packed)?
            }
        };
        let linked: LinkedExecutable =
            link_objects(&packed::objects(&object, &link.packed), &link.options)?;

        fs::create_dir_all(&deps_dir)
            .map_err(DriverError::io("create deps directory", &deps_dir))?;
        write_bytes_atomic(
            &object_key_path,
            fingerprint::object(&source_key, &object).as_bytes(),
        )?;
        if let Some(before) = record {
            write_json_atomic(&record_path, &Record::new(&source_key, &link.packed))?;
            for line in before.describe(&link.packed) {
                self.status(line);
            }
        }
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

/// Runs `finch_sema::check_package_for` and converts diagnostics to an error.
pub fn run_sema_checked(
    pkg_input: &PackageInput,
    target: SupportedTarget,
    graph: ImportGraph,
) -> Result<SemaOutput, BuildError> {
    let sema = check_package_for(pkg_input, SemaConfig { target }, graph);
    if !sema.is_ok() {
        return Err(BuildError::Driver(DriverError::Diagnostics {
            source_map: sema.source_map,
            diagnostics: sema.diagnostics,
        }));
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
    let mut modules = modules_beside_library(pkg, root.clone(), &package, &suite.path, source)?;
    modules.extend(test_support::modules(pkg, &package)?);
    let (mut input, bindings) =
        assemble_package_input(ws, pkg, root, modules, rust_cache, ImportGraph::Tests)?;
    input.package_name = package;
    Ok((input, bindings))
}

pub(crate) fn read_source(path: &Path, action: &'static str) -> Result<String, BuildError> {
    Ok(fs::read_to_string(path).map_err(DriverError::io(action, path))?)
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
    collector.collect_package_rust_deps(pkg, ws.target, &ws.cargo)?;
    packed::check(pkg)?;
    collector.packed_modules = pkg.packed_modules(&pkg.name);
    collector.collect_transitive_deps(ws, pkg, graph != ImportGraph::Production)?;
    modules.extend(collector.dep_modules);

    let input = PackageInput {
        package_name: pkg.name.clone(),
        root_module_name,
        modules,
        external_modules: collector.external_modules,
        packed_modules: collector.packed_modules,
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
    pub packed_modules: Vec<PackedModule>,
}

impl<'a> DepCollector<'a> {
    /// Creates a new dependency collector sharing `rust_cache`.
    pub fn new(rust_cache: &'a mut BTreeMap<String, ResolvedRustBinding>) -> Self {
        Self {
            rust_cache,
            dep_modules: Vec::new(),
            rust_bindings: Vec::new(),
            external_modules: Vec::new(),
            packed_modules: Vec::new(),
        }
    }

    /// Collects deduplicated `[rust.*]` bindings declared on `pkg`.
    pub fn collect_package_rust_deps(
        &mut self,
        pkg: &PackageInfo,
        target: SupportedTarget,
        cargo: &CargoPolicy,
    ) -> Result<(), BuildError> {
        for (rust_alias, rust_cfg) in &pkg.rust_deps {
            let key = format!("{}:{rust_alias}", pkg.name);
            let import = RustImport {
                manifest_dir: &pkg.manifest_dir,
                alias: rust_alias,
                config: rust_cfg,
                target,
                cargo,
            };
            let resolved = if let Some(cached) = self.rust_cache.get(&key) {
                cached.clone()
            } else {
                let item = ResolvedRustBinding::resolve(import)?;
                self.rust_cache.insert(key, item.clone());
                item
            };
            resolved.register(
                &pkg.name,
                import,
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
                packed::check(dep_pkg)?;
                self.packed_modules
                    .extend(dep_pkg.packed_modules(&import_alias));
            }

            if visited_pkgs.insert(dep_pkg_name) {
                self.collect_package_rust_deps(dep_pkg, ws.target, &ws.cargo)?;
                for sub_edge in dep_pkg.dependencies.values() {
                    queue.push((sub_edge.package_name.clone(), sub_edge.alias.clone()));
                }
            }
        }

        Ok(())
    }
}

/// Chooses the Rust crates for all packages of the project and their tests, and
/// writes `finch-rust.lock`. Answers whether the file changed.
pub(crate) fn lock_rust_crates(ws: &Workspace) -> Result<bool, BuildError> {
    let mut cache = BTreeMap::new();
    for package in ws.packages.values() {
        DepCollector::new(&mut cache).collect_package_rust_deps(package, ws.target, &ws.cargo)?;
    }
    let wrappers: Vec<_> = cache.values().map(|dep| &dep.binding.shim_crate).collect();
    let text = if wrappers.is_empty() {
        None
    } else {
        let text = lock_wrappers(&wrappers, &ws.cargo);
        Some(text.map_err(|e| WorkspaceError::from(SourceError::Failed(e)))?)
    };
    let path = ws.root_dir.join(RUST_LOCK_FILE_NAME);
    Ok(write_lock_file(&path, text.as_deref()).map_err(DriverError::io("write", &path))?)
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
    fs::create_dir_all(&check_dir).map_err(DriverError::io(
        "create check metadata directory",
        &check_dir,
    ))?;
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
        api: finch_sema::api::listing(typed_pkg, &summaries),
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
    fs::create_dir_all(parent)
        .map_err(DriverError::io("create archive parent directory", parent))?;

    let tmp_dir = ScopedDir::create_in(parent, ".finch-ar", "create temporary archive directory")?;

    let obj_path = tmp_dir.path().join(format!("{pkg_name}.o"));
    fs::write(&obj_path, object_bytes)
        .map_err(DriverError::io("write library object file", &obj_path))?;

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
        .map_err(DriverError::io("invoke archiver `ar`", Path::new(ar_bin)))?;

    if !output.status.success() {
        return Err(BuildError::ArchiveFailed {
            archive: archive_path.to_path_buf(),
            tool: ar_bin.to_string(),
            status_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    fs::rename(&staged_archive, archive_path)
        .map_err(DriverError::io("install static archive", archive_path))?;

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
    fs::create_dir_all(parent)
        .map_err(DriverError::io("create output parent directory", parent))?;

    let staged_path = parent.join(unique_name(".finch-tmp"));
    fs::write(&staged_path, bytes)
        .map_err(DriverError::io("write temporary file", &staged_path))?;
    if let Err(source) = fs::rename(&staged_path, path) {
        let _ = fs::remove_file(&staged_path);
        return Err(DriverError::io("install output file", path)(source).into());
    }
    Ok(())
}
