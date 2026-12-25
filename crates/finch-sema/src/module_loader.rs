//! Directory-as-module loading, single-file compilation support, external/Rust
//! binding summaries, and acyclic import graph verification (`guide/src/functions-and-closures.md`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_syntax::ast::{DeclKind, SourceFile};
use finch_syntax::{TargetEnv, parse_with_target};
use serde::{Deserialize, Serialize};

use crate::hir::{ExitEffectSummary, ParamSummary, TypeFacts};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId};
use crate::ty::Ty;

/// Hint for an unselected public Rust item so `finch-sema` can diagnose it
/// before linking (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalUnselectedHint {
    pub finch_name: String,
    pub owner_type: Option<String>,
    pub rust_path: String,
    pub suggestion: String,
}

/// Summary of a type exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTypeSummary {
    pub name: String,
    pub is_class: bool,
    pub is_opaque: bool,
    pub generic_params: Vec<String>,
    pub facts: TypeFacts,
    /// Optional source `DefId` used inside `ExternalFuncSummary` signatures so
    /// `finch-sema::seed_external_module` remaps `Ty::Opaque` / nominal `DefId`s
    /// cleanly to the newly allocated module `DefId`.
    #[serde(default)]
    pub source_def_id: Option<DefId>,
}

/// Parameter of an external function or method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalParamSummary {
    pub external_label: Option<String>,
    pub internal_name: String,
    pub ty: Ty,
    #[serde(default)]
    pub is_sending: bool,
    #[serde(default)]
    pub has_default: bool,
}

/// Function or method exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFuncSummary {
    pub name: String,
    pub owner_type: Option<String>,
    pub is_static: bool,
    pub params: Vec<ExternalParamSummary>,
    pub ret_ty: Ty,
    #[serde(default)]
    pub ret_sending: bool,
    #[serde(default)]
    pub c_symbol: Option<String>,
    #[serde(default)]
    pub is_blocking: bool,
    #[serde(default)]
    pub is_audited_exit_safe: bool,
    #[serde(default)]
    pub callback_summaries: Vec<ParamSummary>,
    /// Cross-module aliasing, retention and task-transfer effects. Absent
    /// for foreign declarations with no Finch body.
    #[serde(default)]
    pub ownership_summary: Option<crate::OwnershipSummary>,
    #[serde(default)]
    pub exit_summary: Option<ExitEffectSummary>,
}

impl ExternalFuncSummary {
    /// Returns the canonical ordered-label [`CallableKey`] for this function.
    pub fn callable_key(&self) -> CallableKey {
        CallableKey::new(
            self.name.clone(),
            self.params
                .iter()
                .map(|p| p.external_label.clone())
                .collect(),
        )
    }
}

/// Trait exported by an external module summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTraitSummary {
    pub name: String,
    pub assoc_types: Vec<String>,
    pub methods: Vec<ExternalFuncSummary>,
}

/// Linkage supplied by bindgen. Keep the original symbols because a Finch
/// import or type name need not match its Rust crate or item path.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RustModuleAbi {
    /// Package names whose own manifests declare this import. Empty for
    /// standalone summaries passed directly to the checker by a host.
    #[serde(default)]
    pub importers: std::collections::BTreeSet<String>,
    pub descriptors: BTreeMap<String, String>,
    pub functions: BTreeMap<String, RustFunctionAbi>,
    /// Full `.meta` summary when this external module came from a precompiled
    /// Finch `.meta` file (`is_rust_binding == false`).
    #[serde(default)]
    pub finch_meta: Option<Box<crate::meta::ModuleSummary>>,
}

/// One machine argument or return register in a generated Rust wrapper.
/// Finch targets only 64-bit platforms. Keep signedness for the calling
/// convention, even when the IR stores both values in the same width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RustSlot {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F64,
    Bool,
    Pointer,
}

/// Scheduling is a property of the selected Rust export, never of a
/// Finch function's source type. Tokio only supplies a driver context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RustExecution {
    #[default]
    Direct,
    Blocking,
    Async,
    Tokio,
}

impl RustExecution {
    pub const fn is_async(self) -> bool {
        matches!(self, Self::Async | Self::Tokio)
    }
}

impl core::fmt::Display for RustExecution {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Direct => "direct",
            Self::Blocking => "blocking",
            Self::Async => "async",
            Self::Tokio => "tokio",
        })
    }
}

/// Additional information that cannot be inferred from Finch value types.
/// Argument positions include the receiver for instance methods.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RustFunctionAbi {
    /// How to execute the wrapper while the caller owns the input borrows.
    #[serde(default)]
    pub execution: RustExecution,
    pub params: Vec<RustSlot>,
    pub result: Option<RustSlot>,
    pub free_buffer: Option<String>,
    pub consumed: Vec<usize>,
    pub exclusive: Vec<usize>,
}

/// Summary of an externally compiled Finch module or Rust FFI crate importable
/// via `import <module_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalModuleSummary {
    pub package_name: String,
    pub module_name: String,
    pub is_rust_binding: bool,
    #[serde(default)]
    pub rust_abi: Option<Box<RustModuleAbi>>,
    pub types: Vec<ExternalTypeSummary>,
    pub traits: Vec<ExternalTraitSummary>,
    pub functions: Vec<ExternalFuncSummary>,
    pub unselected_hints: Vec<ExternalUnselectedHint>,
}

impl ExternalModuleSummary {
    /// Record a direct Rust import independently of the transitive link.
    pub fn declare_rust_import(&mut self, package: &str) {
        if self.is_rust_binding
            && let Some(abi) = &mut self.rust_abi
        {
            abi.importers.insert(package.to_owned());
        }
    }

    /// Returns the full Finch `.meta` summary if this external module came from
    /// [`ModuleSummary::to_external_module_summary`](crate::meta::ModuleSummary::to_external_module_summary).
    pub fn finch_meta(&self) -> Option<&crate::meta::ModuleSummary> {
        if self.is_rust_binding {
            return None;
        }
        self.rust_abi
            .as_deref()
            .and_then(|abi| abi.finch_meta.as_deref())
    }
}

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
    /// Only [`load_package_with_imports`] passes this text to the checker. The two
    /// functions of `fs` are private, and it allows them to no other module.
    fn source(&self) -> ModuleInput {
        let text = format!(
            "import fs\n/// The files that this program carries.\npub func root() -> fs.Root {{ fs.packedRoot(fs.rt_fs_packed_table({:?})) }}\n",
            self.symbol
        );
        ModuleInput {
            name: self.name.clone(),
            package_name: Some(self.package_name.clone()),
            files: vec![(self.manifest.clone(), text)],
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
    fn includes_tests(self, package: PackageId, is_root_module: bool) -> bool {
        match self {
            Self::Production => false,
            Self::Tests => package == PackageId::ROOT,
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
    /// The compiler wrote it, for a [`PackedModule`].
    pub packed_files: bool,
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

mod standard_sources;
pub use standard_sources::{STDLIB_MODULES, embedded_stdlib_sources, stdlib_module_id};

/// Resolve only canonical files named by the toolchain's embedded manifest.
/// Editors also use this to group files in logical modules that share a
/// directory, for example math and collections under stdlib/core.
pub fn toolchain_manifest_member(path: &Path) -> Option<(ModuleId, &'static str)> {
    let (owner, _, contents) = toolchain_entry(&path.canonicalize().ok()?)?;
    Some((owner, contents))
}

/// Diagnose a directory with a new sibling that this compiler doesn't list.
/// This is deliberately separate from granting access to private declarations.
/// Only registered siblings tell us which modules might have lost their builtins.
pub(crate) fn unlisted_toolchain_source(
    module: &LoadedModule,
    sources: &SourceMap,
) -> Option<(FileId, HashSet<&'static str>)> {
    if !module.trusted_toolchain.is_empty() || module.files.len() < 2 {
        return None;
    }
    let first = sources.get(module.files.first()?.file)?;
    let directory = Path::new(first.name()).parent()?;
    let parent = directory.canonicalize().ok()?;
    if parent.parent()?
        != Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../stdlib")
            .canonicalize()
            .ok()?
    {
        return None;
    }
    let mut owners = HashSet::new();
    let mut extra = None;
    for file in &module.files {
        let path = Path::new(sources.get(file.file)?.name());
        if path.parent()? != directory {
            return None;
        }
        if let Some((id, _)) = toolchain_manifest_member(path) {
            owners.insert(embedded_stdlib_sources(id)?.0);
        } else {
            extra.get_or_insert(file.file);
        }
    }
    Some((extra?, owners))
}

/// A downloaded compiler can check public clients, but a copy of the
/// implementation lacks its private runtime declarations and native imports.
/// Explain the failed lookup only when the entire input matches the embedded
/// sources. This must never grant trust or mask errors in an edited file.
pub(crate) fn copied_stdlib_diagnostic(
    loaded: &LoadedPackage,
    bag: &DiagnosticBag,
) -> Option<Diagnostic> {
    let module = loaded.modules.get(&loaded.root_module)?;
    if !module.trusted_toolchain.is_empty() {
        return None;
    }
    let cause = bag.diagnostics().iter().find(|error| {
        // A native import resolves to the module itself, or a private
        // function is missing. Other failures keep their own diagnostics.
        error
            .code
            .is_some_and(|code| matches!(code.0, "E0202" | "E0233"))
    })?;
    let span = cause.primary_span()?;
    let source = loaded.source_map.get(span.file)?;
    let directory = Path::new(source.name()).parent()?;
    let absolute = std::path::absolute(directory).ok()?;
    if absolute.parent()?.file_name()? != "stdlib" || absolute.file_name()?.to_str()? != module.name
    {
        return None;
    }
    // Some directories (notably core) contain several logical modules.
    // Require a complete directory, with no missing or duplicate members.
    let relative = Path::new("stdlib").join(&module.name);
    let mut expected = HashMap::new();
    for &(_, id) in STDLIB_MODULES {
        if let Some((owner, entries)) = embedded_stdlib_sources(id) {
            for &(name, contents) in entries {
                let path = Path::new(name);
                if path.parent() == Some(&relative) {
                    expected.insert(path.file_name()?, (owner, contents));
                }
            }
        }
    }
    if expected.len() != module.files.len() {
        return None;
    }
    let mut members = HashMap::new();
    for file in &module.files {
        let source = loaded.source_map.get(file.file)?;
        let path = Path::new(source.name());
        if path.parent()? != directory {
            return None;
        }
        let (owner, embedded) = expected.remove(path.file_name()?)?;
        if source.source() != embedded {
            return None;
        }
        members.insert(file.file, owner);
    }
    // Preserve diagnostics from an import or from the compiler itself.
    for diagnostic in bag.diagnostics() {
        if diagnostic.code.is_none() || !members.contains_key(&diagnostic.primary_span()?.file) {
            return None;
        }
    }
    let owner = members.get(&span.file)?;
    Some(Diagnostic::error("these standard library sources are outside the compiler's checkout")
        .with_code("E0206")
        .with_primary_label(span, "this module needs private declarations from its own checkout")
        .with_note(format!("Use `import {owner}` to call the installed library from your program."))
        .with_help("To test these sources, run `cargo build --release --locked -p finchc -p finch-rt` in this checkout and retry with `target/release/finchc`."))
}

fn toolchain_entry(file: &Path) -> Option<(ModuleId, &'static str, &'static str)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .ok()?;
    let relative = file.strip_prefix(&root).ok()?;
    STDLIB_MODULES.iter().find_map(|&(_, id)| {
        let (_, entries) = embedded_stdlib_sources(id)?;
        entries.iter().find_map(|&(source, contents)| {
            (Path::new(source) == relative).then_some((id, source, contents))
        })
    })
}

#[derive(Default)]
struct ToolchainSources {
    owners: Vec<ModuleId>,
    paths: HashSet<&'static str>,
}

/// A directory check may combine several genuine manifest entries in
/// stdlib/core. Reject the whole group on the first unrecognized file,
/// mismatched contents or directory change. Only editors can supply
/// unsaved text. Register each owner once, in manifest order.
fn trusted_toolchain_source(files: &[(String, String)], editor: bool) -> Option<ToolchainSources> {
    let mut owners = HashSet::new();
    let mut paths = HashSet::new();
    let mut directory = None;
    for (name, text) in files {
        let file = Path::new(name).canonicalize().ok()?;
        let (member, source, embedded) = toolchain_entry(&file)?;
        if !editor && embedded != text && fs::read_to_string(&file).as_ref().ok() != Some(text) {
            return None;
        }
        let parent = file.parent()?;
        if directory.as_deref().is_some_and(|dir| dir != parent) {
            return None;
        }
        directory = Some(parent.to_path_buf());
        owners.insert(member);
        paths.insert(source);
    }
    let owners = STDLIB_MODULES
        .iter()
        .filter_map(|&(_, id)| owners.remove(&id).then_some(id))
        .collect();
    Some(ToolchainSources { owners, paths })
}

/// A direct `finchc test stdlib/http/http.finch` still checks the complete
/// HTTP module. Use the selected file's manifest owner, not every source in
/// its directory (several modules live in `core`). The editor has already
/// supplied any open buffers, which take precedence over files on disk.
fn toolchain_siblings(
    selected: &mut ToolchainSources,
    bag: &mut DiagnosticBag,
) -> Vec<(String, String)> {
    let mut siblings = Vec::new();
    for &owner in &selected.owners {
        let Some((_, files)) = embedded_stdlib_sources(owner) else {
            continue;
        };
        for &(name, _) in files {
            if !selected.paths.insert(name) {
                continue;
            }
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(name);
            let canonical = path.canonicalize().ok().filter(|p| {
                toolchain_entry(p).is_some_and(|(id, source, _)| id == owner && source == name)
            });
            if let Some(path) = canonical
                && let Ok(text) = fs::read_to_string(&path)
            {
                siblings.push((path.display().to_string(), text));
            } else {
                bag.emit(Diagnostic::error(format!(
                    "could not load standard library source `{name}`"
                )));
            }
        }
    }
    siblings
}

/// Loads all `.finch` files from a directory tree into a [`PackageInput`],
/// applying Finch's directory-as-module rule (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`):
/// - All `.finch` files directly inside a directory share one module scope.
/// - Subdirectories are distinct modules (`sub`, `sub.nested`).
pub fn load_directory_input(
    root_dir: &Path,
    package_name: impl Into<String>,
) -> std::io::Result<PackageInput> {
    let pkg_name = package_name.into();
    let mut modules = Vec::new();
    collect_dir_modules(root_dir, &pkg_name, &mut modules)?;
    let root_module_name = pkg_name.clone();
    Ok(PackageInput {
        package_name: pkg_name,
        root_module_name,
        modules,
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    })
}

/// The name of the module in subdirectory `dir` of module `parent`. The files
/// of `main` have no name for others to import, so it adds no prefix.
pub fn child_module_name(parent: &str, dir: &str) -> String {
    if parent.is_empty() || parent == "main" {
        dir.to_string()
    } else {
        format!("{parent}.{dir}")
    }
}

fn collect_dir_modules(
    dir: &Path,
    mod_name: &str,
    out: &mut Vec<ModuleInput>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                && !name.starts_with('.')
                && name != "target"
            {
                subdirs.push((path, name));
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("finch") {
            let content = fs::read_to_string(&path)?;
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
        let child_mod = child_module_name(mod_name, &sub_name);
        collect_dir_modules(&sub_path, &child_mod, out)?;
    }

    Ok(())
}

/// Whether a source names `Decimal`. That type is written in Finch in the
/// module `decimal`, and is in scope without an import, as `Int` is. Its
/// sources are loaded only for a module that writes the name. A mention in
/// a comment loads them too, which costs time and changes nothing else.
fn names_decimal(source: &str) -> bool {
    const NAME: &str = "Decimal";
    let part_of_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = source.as_bytes();
    source.match_indices(NAME).any(|(at, _)| {
        let before = at.checked_sub(1).and_then(|i| bytes.get(i));
        let after = bytes.get(at + NAME.len());
        !before.is_some_and(|&b| part_of_name(b)) && !after.is_some_and(|&b| part_of_name(b))
    })
}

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
    let mut decimal_users: HashSet<ModuleId> = HashSet::new();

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
    let packed: Vec<ModuleInput> = input.packed_modules.iter().map(|m| m.source()).collect();
    let written = input.modules.iter().map(|module| (module, false));
    for (mod_in, packed_files) in written.chain(packed.iter().map(|module| (module, true))) {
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
        let names_decimal = mod_in
            .files
            .iter()
            .chain(&siblings)
            .any(|(_, source)| names_decimal(source));
        if names_decimal {
            decimal_users.insert(mid);
        }
        let include_tests = graph.includes_tests(pkg_id, mid == root_module);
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
            sf.decls.retain(|decl| {
                if let DeclKind::Import(imp) = &decl.kind {
                    let imported = imp.path.dotted();
                    if imp.is_test {
                        raw_test_imports.push((imported, imp.span));
                        return include_tests;
                    }
                    raw_imports.push((imported, imp.span));
                }
                include_tests || !matches!(&decl.kind, DeclKind::Func(f) if f.is_test)
            });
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
            let mut diag =
                Diagnostic::error(format!("duplicate module `{}`", mod_in.name)).with_code("E0201");
            if packed_files {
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
                id: mid,
                trusted_toolchain: toolchain.owners,
                packed_files,
                package_id: pkg_id,
                package_name: pkg_name,
                name: mod_in.name.clone(),
                files: parsed_files,
                test_files,
                test_sources,
                raw_imports,
                raw_test_imports,
                resolved_imports: Vec::new(),
                resolved_test_imports: Vec::new(),
                import_targets: HashMap::new(),
            },
        );
    }

    // Resolve import edges for user modules and queue any imported embedded stdlib modules.
    let mut pending_std: Vec<ModuleId> = Vec::new();
    for loaded in modules.values_mut() {
        let mut seen = HashSet::new();
        if loaded.id != ModuleId::STD_DECIMAL && decimal_users.contains(&loaded.id) {
            seen.insert(ModuleId::STD_DECIMAL);
            loaded.resolved_imports.push(ModuleId::STD_DECIMAL);
            pending_std.push(ModuleId::STD_DECIMAL);
        }
        let include_tests = graph.includes_tests(loaded.package_id, loaded.id == root_module);
        let ordinary = loaded.raw_imports.iter().map(|edge| (edge, false));
        let tests = loaded
            .raw_test_imports
            .iter()
            .filter(|_| include_tests)
            .map(|edge| (edge, true));
        for ((imp_name, span), test_only) in ordinary.chain(tests) {
            // A package can have an `fs` of its own. The files need the real one.
            let mut target = if loaded.packed_files {
                stdlib_module_id(imp_name)
            } else {
                module_by_name.get(imp_name).copied()
            };
            // The alias of a Rust part belongs to the package that declares it.
            let is_private = |id: &ModuleId| {
                external_modules.get(id).is_some_and(|ext| {
                    ext.is_rust_binding
                        && ext.rust_abi.as_ref().is_some_and(|abi| {
                            !abi.importers.is_empty()
                                && !abi.importers.contains(&loaded.package_name)
                        })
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
                            .with_code("E0203")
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
                            .with_code("E0202")
                            .with_primary_label(*span, "self-import is not allowed"),
                    );
                } else if seen.insert(target_id) {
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
                        .with_code("E0203")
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
        let files_name_decimal = files_to_load.iter().any(|(_, src)| names_decimal(src));

        for (virt_path, src) in files_to_load {
            let file_id: FileId = source_map.add_static_file(virt_path, src);
            let mut sf = parse_with_target(file_id, src, target, bag);
            // A client never imports the standard library's private test graph.
            sf.decls.retain(|decl| match &decl.kind {
                DeclKind::Func(f) => !f.is_test,
                DeclKind::Import(imp) => !imp.is_test,
                _ => true,
            });
            for decl in &sf.decls {
                if let DeclKind::Import(imp) = &decl.kind {
                    let imported = imp.path.dotted();
                    raw_imports.push((imported, imp.span));
                }
            }
            parsed_files.push(sf);
        }

        let mut seen = HashSet::new();
        let mut resolved_imports = Vec::new();
        if std_mid != ModuleId::STD_DECIMAL && files_name_decimal {
            seen.insert(ModuleId::STD_DECIMAL);
            resolved_imports.push(ModuleId::STD_DECIMAL);
            pending_std.push(ModuleId::STD_DECIMAL);
        }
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
                        .with_code("E0203")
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
                id: std_mid,
                trusted_toolchain: vec![std_mid],
                packed_files: false,
                package_id: PackageId::STD,
                package_name: "std".to_string(),
                name: mod_name.to_string(),
                files: parsed_files,
                test_files: Vec::new(),
                test_sources: Vec::new(),
                raw_imports,
                raw_test_imports: Vec::new(),
                resolved_imports,
                resolved_test_imports: Vec::new(),
                import_targets: HashMap::new(),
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
                                .with_code("E0204")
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
