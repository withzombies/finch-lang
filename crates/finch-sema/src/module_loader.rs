//! The input model of a package and its loader: parse every module, resolve
//! the imports and reject a cyclic import graph
//! (`guide/src/functions-and-closures.md`). The child modules hold directory
//! discovery (`directory`), the summaries of external and Rust modules
//! (`summary`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`),
//! the embedded standard sources (`standard_sources`) and the trust in
//! toolchain files (`toolchain`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span, codes};
use finch_syntax::ast::{DeclKind, SourceFile};
use finch_syntax::{TargetEnv, parse_with_target};

use crate::ids::{ModuleId, PackageId};

/// Input specification for one Finch module (one directory of `.finch` files).
#[derive(Debug, Clone)]
pub struct ModuleInput {
    /// Dot-separated module name (e.g. `"main"`, `"scores"`, `"geometry"`, `"a.b"`).
    pub name: String,
    /// Optional explicit package name (defaults to the root package).
    pub package_name: Option<String>,
    /// `(virtual_or_real_file_name, source_text)` pairs sharing one module scope.
    pub files: Vec<(String, String)>,
}

/// Complete compilation input for a Finch package.
#[derive(Debug, Clone)]
pub struct PackageInput {
    pub package_name: String,
    pub root_module_name: String,
    pub modules: Vec<ModuleInput>,
    pub external_modules: Vec<ExternalModuleSummary>,
    pub packed_modules: Vec<PackedModule>,
}

/// A module that the compiler writes for an entry of `[files]` in a manifest.
/// It has only `root()`, which opens the files that the program carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedModule {
    /// `birds.pages` for the entry `pages` of the package `birds`.
    pub name: String,
    pub package_name: String,
    /// The name of the files for the linker, from `finch_abi::packed::symbol`.
    pub symbol: String,
    /// The manifest, to which messages and the editor point.
    pub manifest: String,
}

impl PackedModule {
    /// The declaration of `root()`. Its body needs what `fs` keeps private, so no
    /// source can say it: [`crate::packed_files::root_body`] makes it.
    fn source(&self) -> ModuleInput {
        let text =
            "import fs\n/// The files that this program carries.\npub func root() -> fs.Root {}\n";
        ModuleInput {
            name: self.name.clone(),
            package_name: Some(self.package_name.clone()),
            files: vec![(self.manifest.clone(), text.to_owned())],
        }
    }
}

impl PackageInput {
    /// Builds a single-file root package input.
    pub fn single_file(file_name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            package_name: "main".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(file_name.into(), source.into())],
            }],
            external_modules: Vec::new(),
            packed_modules: Vec::new(),
        }
    }
}

/// Does everything in a file of this name belong to the tests of its module?
pub fn is_test_file(name: &str) -> bool {
    name.ends_with("_tests.finch")
}

impl PackageInput {
    /// A module that is one file on its own is a program or an integration
    /// suite. Its name says nothing about what is in it.
    pub fn belongs_to_tests(&self, module: &ModuleInput, file: &str) -> bool {
        let is_program = module.name == self.root_module_name && module.files.len() == 1;
        is_test_file(file) && !is_program
    }

    /// Whether a check with `graph` looks into this file of `module`. It leaves
    /// out the test files whose tests it does not include.
    pub fn is_read(&self, module: &ModuleInput, file: &str, graph: ImportGraph) -> bool {
        let package = module.package_name.as_ref().unwrap_or(&self.package_name);
        let is_root_module = module.name == self.root_module_name;
        !self.belongs_to_tests(module, file)
            || graph.includes_tests(*package == self.package_name, is_root_module)
    }
}

/// Only a test graph checks inline tests in the selected package. Upstream
/// packages and embedded standard modules always use their production graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportGraph {
    Production,
    Tests,
    /// The tests of a binary, without those of the library beside it.
    RootModuleTests,
}

impl ImportGraph {
    fn includes_tests(self, is_root_package: bool, is_root_module: bool) -> bool {
        match self {
            Self::Production => false,
            Self::Tests => is_root_package,
            Self::RootModuleTests => is_root_module,
        }
    }
}

/// Parsed module before semantic collection.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    /// Set only for embedded toolchain files or a standalone module whose
    /// sources belong to one directory in the toolchain manifest.
    pub trusted_toolchain: Vec<ModuleId>,
    /// The [`PackedModule::symbol`] if the compiler wrote it for such a module.
    pub packed_files: Option<String>,
    pub id: ModuleId,
    pub package_id: PackageId,
    pub package_name: String,
    pub name: String,
    pub files: Vec<SourceFile>,
    /// Those of `files` that belong to the tests as a whole.
    pub test_files: Vec<FileId>,
    /// Name and text of every test file, also when `files` leaves them out.
    pub test_sources: Vec<(String, String)>,
    /// Direct import edges `(imported_module_name, import_span)`.
    pub raw_imports: Vec<(String, Span)>,
    /// Source locations for diagnostics, including in production builds.
    pub raw_test_imports: Vec<(String, Span)>,
    /// Resolved `ModuleId` imports (including stdlib and external modules).
    pub resolved_imports: Vec<ModuleId>,
    /// Test edges are never merged into the production import table.
    pub resolved_test_imports: Vec<ModuleId>,
    /// The module behind each imported name. Two packages can give the same
    /// name to different Rust parts.
    pub import_targets: HashMap<String, ModuleId>,
}

impl LoadedModule {
    /// The files that are not for its tests as a whole.
    fn code(&self) -> impl Iterator<Item = &SourceFile> {
        let is_test = |file: &&SourceFile| self.test_files.contains(&file.span.file);
        self.files.iter().filter(move |file| !is_test(file))
    }

    /// A module without files or imports. It trusts no toolchain source.
    fn new(id: ModuleId, package_id: PackageId, package_name: String, name: String) -> Self {
        Self {
            trusted_toolchain: Vec::new(),
            packed_files: None,
            id,
            package_id,
            package_name,
            name,
            files: Vec::new(),
            test_files: Vec::new(),
            test_sources: Vec::new(),
            raw_imports: Vec::new(),
            raw_test_imports: Vec::new(),
            resolved_imports: Vec::new(),
            resolved_test_imports: Vec::new(),
            import_targets: HashMap::new(),
        }
    }
}

/// Record the imports of a file, `@Test` imports apart. Without
/// `include_tests`, drop those and the test functions from the file.
fn strip_tests_and_collect_imports(
    file: &mut SourceFile,
    include_tests: bool,
    imports: &mut Vec<(String, Span)>,
    test_imports: &mut Vec<(String, Span)>,
) {
    file.decls.retain(|decl| {
        if let DeclKind::Import(import) = &decl.kind {
            let imported = import.path.dotted();
            if import.is_test {
                test_imports.push((imported, import.span));
                return include_tests;
            }
            imports.push((imported, import.span));
        }
        include_tests || !matches!(&decl.kind, DeclKind::Func(f) if f.is_test())
    });
}

/// The name by which code calls an imported module: `pages` for `shop.pages`.
pub(crate) fn import_qualifier(imported: &str) -> &str {
    imported.rsplit('.').next().unwrap_or(imported)
}

/// An import holds for its whole module, so one qualifier cannot stand for
/// two modules, whichever files import them.
fn shared_qualifier(first: (&str, Span), second: (&str, Span)) -> Diagnostic {
    let qualifier = import_qualifier(second.0);
    Diagnostic::error(format!(
        "`{}` and `{}` are both imported as `{qualifier}`",
        first.0, second.0
    ))
    .with_code(codes::E0283)
    .with_primary_label(second.1, format!("a second module named `{qualifier}`"))
    .with_secondary_label(
        first.1,
        format!("`{qualifier}` already means `{}`", first.0),
    )
    .with_note("an import holds for every file in its folder")
    .with_help(format!(
        "rename one of the two modules, or move the code that uses `{}` to a folder of its own",
        second.0
    ))
}

/// All parsed modules and source map ready for semantic collection.
#[derive(Debug)]
pub struct LoadedPackage {
    pub package_id: PackageId,
    pub package_name: String,
    pub root_module: ModuleId,
    pub source_map: SourceMap,
    pub modules: BTreeMap<ModuleId, LoadedModule>,
    pub module_by_name: HashMap<String, ModuleId>,
    pub external_modules: HashMap<ModuleId, ExternalModuleSummary>,
    pub package_ids: HashMap<String, PackageId>,
    /// Topological checking order (dependencies before importers).
    pub topo_order: Vec<ModuleId>,
}

impl LoadedPackage {
    /// The files of `package` that somebody wrote and that are not for its tests
    /// as a whole.
    pub fn written_files(&self, package: &str) -> impl Iterator<Item = &SourceFile> {
        let modules = self
            .modules
            .values()
            .filter(move |module| module.package_name == package && module.packed_files.is_none());
        modules.flat_map(LoadedModule::code)
    }

    /// The files whose places `finch fuzz` counts: those of `package`, also of its
    /// tests, and those of the library modules under it. The module `testing` is
    /// left out, because it makes the values and does not look at them.
    pub fn counted_files(&self, package: &str) -> impl Iterator<Item = &SourceFile> {
        let counted = self.modules.values().filter(move |module| {
            let is_library = module.package_id == PackageId::STD && module.name != "testing";
            let is_own = module.package_name == package;
            module.packed_files.is_none() && (is_own || is_library)
        });
        counted.flat_map(|module| &module.files)
    }
}

mod directory;
mod standard_sources;
mod summary;
mod toolchain;

pub use directory::{child_module_name, include_source_dir, load_directory_input, source_root_of};
pub use standard_sources::{STDLIB_MODULES, embedded_stdlib_sources, stdlib_module_id};
pub use summary::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalOrigin, ExternalParamSummary,
    ExternalTraitSummary, ExternalTypeSummary, ExternalUnselectedHint, RustExecution,
    RustFunctionAbi, RustModuleAbi, RustSlot,
};
pub use toolchain::toolchain_manifest_member;
pub(crate) use toolchain::{copied_stdlib_diagnostic, unlisted_toolchain_source};
use toolchain::{toolchain_siblings, trusted_toolchain_source};

/// Parses all files in `input`, resolves module imports, and rejects cyclic imports.
pub fn load_package(
    input: &PackageInput,
    target: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_for(input, target, ImportGraph::Tests, bag)
}

/// Loads production dependencies, plus the selected package's inline tests
/// when requested. Discard inactive edges before lookup or cycle checking.
pub fn load_package_for(
    input: &PackageInput,
    target: TargetEnv<'_>,
    graph: ImportGraph,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_input(input, target, graph, false, bag)
}

/// Load unsaved editor buffers. Match toolchain members before resolving
/// imports so an overlay and its embedded copy cannot both declare a trait.
pub fn load_editor_package(
    input: &PackageInput,
    target: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    load_package_input(input, target, ImportGraph::Tests, true, bag)
}

fn load_package_input(
    input: &PackageInput,
    target: TargetEnv<'_>,
    graph: ImportGraph,
    editor: bool,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    let mut source_map = SourceMap::new();
    let mut modules: BTreeMap<ModuleId, LoadedModule> = BTreeMap::new();
    let mut module_by_name: HashMap<String, ModuleId> = HashMap::new();
    let mut external_modules: HashMap<ModuleId, ExternalModuleSummary> = HashMap::new();
    let mut rust_aliases: HashMap<&str, Vec<ModuleId>> = HashMap::new();
    let mut package_ids: HashMap<String, PackageId> = HashMap::new();

    package_ids.insert("std".to_string(), PackageId::STD);
    package_ids.insert(input.package_name.clone(), PackageId::ROOT);
    let mut next_pkg: u32 = 2;

    // Register stdlib modules in name lookup.
    for &(name, mid) in STDLIB_MODULES {
        module_by_name.insert(name.to_string(), mid);
    }

    let mut next_mod = ModuleId::FIRST_USER;

    // Register external summaries first (intentionally shadowing stdlib names when
    // a package explicitly binds e.g. `[rust.math]`).
    for ext in &input.external_modules {
        let mid = ModuleId::new(next_mod);
        next_mod += 1;
        let _pkg_id = *package_ids
            .entry(ext.package_name.clone())
            .or_insert_with(|| {
                let id = PackageId::new(next_pkg);
                next_pkg += 1;
                id
            });
        module_by_name.insert(ext.module_name.clone(), mid);
        rust_aliases.entry(&ext.module_name).or_default().push(mid);
        external_modules.insert(mid, ext.clone());
    }

    // A standalone toolchain edit replaces the corresponding embedded file
    // by canonical manifest path, even when the compiler binary predates it.
    // Multi-module packages still need complete embedded dependencies.
    let mut standalone_paths = HashSet::new();

    // Parse all Finch source modules.
    let mut root_module = ModuleId::new(next_mod);
    let mut user_module_names: HashSet<String> = HashSet::new();
    let packed = input.packed_modules.iter();
    let packed: Vec<_> = packed
        .map(|m| (m.source(), Some(m.symbol.clone())))
        .collect();
    let written = input.modules.iter().map(|module| (module, None));
    let packed = packed
        .iter()
        .map(|(module, symbol)| (module, symbol.clone()));
    for (mod_in, packed_files) in written.chain(packed) {
        let mid = ModuleId::new(next_mod);
        next_mod += 1;
        if mod_in.name == input.root_module_name {
            root_module = mid;
        }
        let pkg_name = mod_in
            .package_name
            .clone()
            .unwrap_or_else(|| input.package_name.clone());
        let pkg_id = *package_ids.entry(pkg_name.clone()).or_insert_with(|| {
            let id = PackageId::new(next_pkg);
            next_pkg += 1;
            id
        });

        let mut toolchain = trusted_toolchain_source(&mod_in.files, editor).unwrap_or_default();
        let siblings = if input.modules.len() == 1 {
            let files = toolchain_siblings(&mut toolchain, bag);
            standalone_paths = toolchain.paths;
            files
        } else {
            Vec::new()
        };
        let mut parsed_files = Vec::with_capacity(mod_in.files.len() + siblings.len());
        let mut raw_imports = Vec::new();
        let mut raw_test_imports = Vec::new();
        let include_tests = graph.includes_tests(pkg_id == PackageId::ROOT, mid == root_module);
        let mut test_files = Vec::new();
        let mut test_sources = Vec::new();

        for (file_name, source) in mod_in.files.iter().chain(&siblings) {
            let for_tests = is_test_file(file_name)
                && (!siblings.is_empty() || input.belongs_to_tests(mod_in, file_name));
            if for_tests {
                test_sources.push((file_name.clone(), source.clone()));
                if !include_tests {
                    continue;
                }
            }
            let file_id: FileId = source_map.add_file(file_name.clone(), source.clone());
            let mut sf = parse_with_target(file_id, source, target, bag);
            if for_tests {
                test_files.push(file_id);
                for decl in &mut sf.decls {
                    if let DeclKind::Import(import) = &mut decl.kind {
                        import.is_test = true;
                    }
                }
            }
            strip_tests_and_collect_imports(
                &mut sf,
                include_tests,
                &mut raw_imports,
                &mut raw_test_imports,
            );
            parsed_files.push(sf);
        }

        // A bare toolchain directory can have the same name as the native
        // module it extends (e.g. io.File). Keep that import bound to the
        // predeclared module. Ordinary user modules retain self-import errors.
        let native_owner = input.modules.len() == 1
            && stdlib_module_id(&mod_in.name).is_some_and(|id| toolchain.owners.contains(&id));
        let prev_id = if native_owner {
            module_by_name.get(&mod_in.name).copied()
        } else {
            module_by_name.insert(mod_in.name.clone(), mid)
        };
        if !user_module_names.insert(mod_in.name.clone())
            || (prev_id.is_some() && stdlib_module_id(&mod_in.name).is_none())
        {
            let mut diag = Diagnostic::error(format!("duplicate module `{}`", mod_in.name))
                .with_code(codes::E0201);
            if packed_files.is_some() {
                diag = diag.with_help(format!(
                    "`[files]` in {} makes this module. Rename that entry or the folder of the other module",
                    mod_in.files[0].0
                ));
            }
            bag.emit(diag);
        }

        modules.insert(
            mid,
            LoadedModule {
                trusted_toolchain: toolchain.owners,
                packed_files,
                files: parsed_files,
                test_files,
                test_sources,
                raw_imports,
                raw_test_imports,
                ..LoadedModule::new(mid, pkg_id, pkg_name, mod_in.name.clone())
            },
        );
    }

    // Resolve import edges for user modules and queue any imported embedded stdlib modules.
    let mut pending_std: Vec<ModuleId> = Vec::new();
    for loaded in modules.values_mut() {
        let mut seen = HashSet::new();
        // The import that gave each qualifier its meaning.
        let mut qualifiers: HashMap<&str, (&str, Span)> = HashMap::new();
        let include_tests = graph.includes_tests(
            loaded.package_id == PackageId::ROOT,
            loaded.id == root_module,
        );
        let ordinary = loaded.raw_imports.iter().map(|edge| (edge, false));
        let tests = loaded
            .raw_test_imports
            .iter()
            .filter(|_| include_tests)
            .map(|edge| (edge, true));
        for ((imp_name, span), test_only) in ordinary.chain(tests) {
            // A package can have an `fs` of its own. The files need the real one.
            let mut target = if loaded.packed_files.is_some() {
                stdlib_module_id(imp_name)
            } else {
                module_by_name.get(imp_name).copied()
            };
            // The alias of a Rust part belongs to the package that declares it.
            let is_private = |id: &ModuleId| {
                external_modules
                    .get(id)
                    .is_some_and(|ext| match &ext.origin {
                        ExternalOrigin::Rust(abi) => {
                            !abi.importers.is_empty()
                                && !abi.importers.contains(&loaded.package_name)
                        }
                        ExternalOrigin::FinchMeta(_) | ExternalOrigin::Declared => false,
                    })
            };
            if target.is_some_and(|id| is_private(&id)) {
                // A dependency's private Rust alias must not shadow the
                // standard library for any other package in this graph.
                target = rust_aliases
                    .get(imp_name.as_str())
                    .and_then(|ids| ids.iter().find(|id| !is_private(id)).copied())
                    .or_else(|| stdlib_module_id(imp_name));
                if target.is_none() {
                    bag.emit(
                        Diagnostic::error(format!("Rust module `{imp_name}` is private to another package"))
                            .with_code(codes::E0203)
                            .with_primary_label(*span, format!("`{}` does not declare this import", loaded.package_name))
                            .with_help(format!("use the library's public Finch API or declare `[rust.{imp_name}]` in your own finch.toml")),
                    );
                    continue;
                }
            }
            if let Some(target_id) = target {
                loaded.import_targets.insert(imp_name.clone(), target_id);
                if target_id == loaded.id {
                    bag.emit(
                        Diagnostic::error(format!("module `{}` cannot import itself", loaded.name))
                            .with_code(codes::E0202)
                            .with_primary_label(*span, "self-import is not allowed"),
                    );
                } else if seen.insert(target_id) {
                    let qualifier = import_qualifier(imp_name);
                    if let Some(&first) = qualifiers.get(qualifier) {
                        bag.emit(shared_qualifier(first, (imp_name, *span)));
                    } else {
                        qualifiers.insert(qualifier, (imp_name, *span));
                    }
                    if test_only {
                        loaded.resolved_test_imports.push(target_id);
                    } else {
                        loaded.resolved_imports.push(target_id);
                    }
                    if embedded_stdlib_sources(target_id).is_some() {
                        pending_std.push(target_id);
                    }
                }
            } else {
                bag.emit(
                    Diagnostic::error(format!("unknown module `{imp_name}`"))
                        .with_code(codes::E0203)
                        .with_primary_label(*span, "no module with this name found"),
                );
            }
        }
    }

    // On-demand transitive loading of embedded pure-Finch standard library modules.
    let mut loaded_std: HashSet<ModuleId> = HashSet::new();
    while let Some(std_mid) = pending_std.pop() {
        if !loaded_std.insert(std_mid) {
            continue;
        }
        let Some((mod_name, embedded_files)) = embedded_stdlib_sources(std_mid) else {
            continue;
        };

        let files_to_load: Vec<(&'static str, &'static str)> = embedded_files
            .iter()
            .copied()
            .filter(|(path, _)| !is_test_file(path) && !standalone_paths.contains(*path))
            .collect();
        if files_to_load.is_empty() {
            continue;
        }

        let mut parsed_files = Vec::with_capacity(files_to_load.len());
        let mut raw_imports = Vec::new();

        for (virt_path, src) in files_to_load {
            let file_id: FileId = source_map.add_static_file(virt_path, src);
            let mut sf = parse_with_target(file_id, src, target, bag);
            // A client never imports the standard library's private test
            // graph, and a standard module records nothing about its own.
            strip_tests_and_collect_imports(&mut sf, false, &mut raw_imports, &mut Vec::new());
            parsed_files.push(sf);
        }

        let mut seen = HashSet::new();
        let mut resolved_imports = Vec::new();
        for (imp_name, span) in &raw_imports {
            if let Some(target_id) = stdlib_module_id(imp_name) {
                // Embedded stdlib files may self-import their own module (e.g. `import io`
                // inside `stdlib/io/io.finch` to call `io.File.open`); omit self-edges
                // from `resolved_imports` so topological ordering remains acyclic.
                if target_id != std_mid && seen.insert(target_id) {
                    resolved_imports.push(target_id);
                    if embedded_stdlib_sources(target_id).is_some() {
                        pending_std.push(target_id);
                    }
                }
            } else {
                bag.emit(
                    Diagnostic::error(format!("unknown stdlib module `{imp_name}`"))
                        .with_code(codes::E0203)
                        .with_primary_label(
                            *span,
                            "no standard library module with this name found",
                        ),
                );
            }
        }

        modules.insert(
            std_mid,
            LoadedModule {
                trusted_toolchain: vec![std_mid],
                files: parsed_files,
                raw_imports,
                resolved_imports,
                ..LoadedModule::new(
                    std_mid,
                    PackageId::STD,
                    "std".to_string(),
                    mod_name.to_string(),
                )
            },
        );
    }

    // Verify import graph is acyclic and compute topological order.
    let topo_order = check_acyclic_imports(&modules, bag);

    LoadedPackage {
        package_id: PackageId::ROOT,
        package_name: input.package_name.clone(),
        root_module,
        source_map,
        modules,
        module_by_name,
        external_modules,
        package_ids,
        topo_order,
    }
}

/// DFS cycle detection + topological sort over user modules.
fn check_acyclic_imports(
    modules: &BTreeMap<ModuleId, LoadedModule>,
    bag: &mut DiagnosticBag,
) -> Vec<ModuleId> {
    // 0 = unvisited, 1 = visiting, 2 = done
    let mut state: HashMap<ModuleId, u8> = HashMap::new();
    let mut stack: Vec<ModuleId> = Vec::new();
    let mut order: Vec<ModuleId> = Vec::new();
    let mut reported_cycles: HashSet<(ModuleId, ModuleId)> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        u: ModuleId,
        modules: &BTreeMap<ModuleId, LoadedModule>,
        state: &mut HashMap<ModuleId, u8>,
        stack: &mut Vec<ModuleId>,
        order: &mut Vec<ModuleId>,
        reported: &mut HashSet<(ModuleId, ModuleId)>,
        bag: &mut DiagnosticBag,
    ) {
        state.insert(u, 1);
        stack.push(u);
        if let Some(m) = modules.get(&u) {
            for &v in m.resolved_imports.iter().chain(&m.resolved_test_imports) {
                if v == u {
                    continue;
                }
                let Some(target_mod) = modules.get(&v) else {
                    continue;
                };
                let span = m
                    .raw_imports
                    .iter()
                    .chain(&m.raw_test_imports)
                    .find(|(name, _)| name == &target_mod.name)
                    .map(|(_, sp)| *sp)
                    .unwrap_or(Span::DUMMY);
                match state.get(&v).copied().unwrap_or(0) {
                    0 => dfs(v, modules, state, stack, order, reported, bag),
                    1 => {
                        let edge = if u < v { (u, v) } else { (v, u) };
                        if reported.insert(edge) {
                            let cycle_start = stack.iter().position(|&id| id == v).unwrap_or(0);
                            let mut names: Vec<String> = stack[cycle_start..]
                                .iter()
                                .filter_map(|id| modules.get(id).map(|lm| lm.name.clone()))
                                .collect();
                            names.push(target_mod.name.clone());
                            bag.emit(
                                Diagnostic::error(format!(
                                    "cyclic module import detected: {}",
                                    names.join(" -> ")
                                ))
                                .with_code(codes::E0204)
                                .with_primary_label(span, "creates an import cycle"),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        stack.pop();
        state.insert(u, 2);
        order.push(u);
    }

    for &mid in modules.keys() {
        if state.get(&mid).copied().unwrap_or(0) == 0 {
            dfs(
                mid,
                modules,
                &mut state,
                &mut stack,
                &mut order,
                &mut reported_cycles,
                bag,
            );
        }
    }
    order
}
