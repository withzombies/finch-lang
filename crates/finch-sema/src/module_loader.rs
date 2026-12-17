//! Directory-as-module loading, single-file compilation support, external/Rust
//! binding summaries, and acyclic import graph verification (`book/calls.md`, `book/interop.md`).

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
/// before linking (`book/interop.md`).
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

/// Summary of an externally compiled Finch module or Rust FFI crate importable
/// via `import <module_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalModuleSummary {
    pub package_name: String,
    pub module_name: String,
    pub is_rust_binding: bool,
    pub types: Vec<ExternalTypeSummary>,
    pub traits: Vec<ExternalTraitSummary>,
    pub functions: Vec<ExternalFuncSummary>,
    pub unselected_hints: Vec<ExternalUnselectedHint>,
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
        }
    }
}

/// Parsed module before semantic collection.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub id: ModuleId,
    pub package_id: PackageId,
    pub package_name: String,
    pub name: String,
    pub files: Vec<SourceFile>,
    /// Direct import edges `(imported_module_name, import_span)`.
    pub raw_imports: Vec<(String, Span)>,
    /// Resolved `ModuleId` imports (including stdlib and external modules).
    pub resolved_imports: Vec<ModuleId>,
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

/// Maps well-known standard library module names to reserved [`ModuleId`]s.
pub fn stdlib_module_id(name: &str) -> Option<ModuleId> {
    match name {
        "tasks" => Some(ModuleId::STD_TASKS),
        "sync" => Some(ModuleId::STD_SYNC),
        "streams" => Some(ModuleId::STD_STREAMS),
        "Json" => Some(ModuleId::STD_JSON),
        "Tiny" => Some(ModuleId::STD_TINY),
        "io" => Some(ModuleId::STD_IO),
        _ => None,
    }
}

/// Loads all `.finch` files from a directory tree into a [`PackageInput`],
/// applying Finch's directory-as-module rule (`book/calls.md#visibility-is-explicit`):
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
    })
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
        let child_mod = if mod_name.is_empty() || mod_name == "main" {
            sub_name
        } else {
            format!("{mod_name}.{sub_name}")
        };
        collect_dir_modules(&sub_path, &child_mod, out)?;
    }

    Ok(())
}

/// Parses all files in `input`, resolves module imports, and rejects cyclic imports.
pub fn load_package(
    input: &PackageInput,
    target: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> LoadedPackage {
    let mut source_map = SourceMap::new();
    let mut modules: BTreeMap<ModuleId, LoadedModule> = BTreeMap::new();
    let mut module_by_name: HashMap<String, ModuleId> = HashMap::new();
    let mut external_modules: HashMap<ModuleId, ExternalModuleSummary> = HashMap::new();
    let mut package_ids: HashMap<String, PackageId> = HashMap::new();

    package_ids.insert("std".to_string(), PackageId::STD);
    package_ids.insert(input.package_name.clone(), PackageId::ROOT);
    let mut next_pkg: u32 = 2;

    // Register stdlib modules in name lookup.
    for (name, mid) in [
        ("tasks", ModuleId::STD_TASKS),
        ("sync", ModuleId::STD_SYNC),
        ("streams", ModuleId::STD_STREAMS),
        ("Json", ModuleId::STD_JSON),
        ("Tiny", ModuleId::STD_TINY),
        ("io", ModuleId::STD_IO),
    ] {
        module_by_name.insert(name.to_string(), mid);
    }

    let mut next_mod = ModuleId::FIRST_USER;

    // Register external summaries first.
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
        external_modules.insert(mid, ext.clone());
    }

    // Parse all Finch source modules.
    let mut root_module = ModuleId::new(next_mod);
    for mod_in in &input.modules {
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

        let mut parsed_files = Vec::with_capacity(mod_in.files.len());
        let mut raw_imports = Vec::new();

        for (file_name, source) in &mod_in.files {
            let file_id: FileId = source_map.add_file(file_name.clone(), source.clone());
            let sf = parse_with_target(file_id, source, target, bag);
            for decl in &sf.decls {
                if let DeclKind::Import(imp) = &decl.kind {
                    let imported = imp
                        .path
                        .segments
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    raw_imports.push((imported, imp.span));
                }
            }
            parsed_files.push(sf);
        }

        if module_by_name.insert(mod_in.name.clone(), mid).is_some()
            && !matches!(
                mod_in.name.as_str(),
                "tasks" | "sync" | "streams" | "Json" | "Tiny" | "io"
            )
        {
            bag.emit(
                Diagnostic::error(format!("duplicate module `{}`", mod_in.name)).with_code("E0201"),
            );
        }

        modules.insert(
            mid,
            LoadedModule {
                id: mid,
                package_id: pkg_id,
                package_name: pkg_name,
                name: mod_in.name.clone(),
                files: parsed_files,
                raw_imports,
                resolved_imports: Vec::new(),
            },
        );
    }

    // Resolve import edges.
    for loaded in modules.values_mut() {
        let mut seen = HashSet::new();
        for (imp_name, span) in &loaded.raw_imports {
            if let Some(&target_id) = module_by_name.get(imp_name) {
                if target_id == loaded.id {
                    bag.emit(
                        Diagnostic::error(format!("module `{}` cannot import itself", loaded.name))
                            .with_code("E0202")
                            .with_primary_label(*span, "self-import is not allowed"),
                    );
                } else if seen.insert(target_id) {
                    loaded.resolved_imports.push(target_id);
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
            for (imp_name, span) in &m.raw_imports {
                if let Some(target_mod) = modules.values().find(|cand| &cand.name == imp_name) {
                    let v = target_mod.id;
                    if v == u {
                        continue;
                    }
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
                                    .with_primary_label(*span, "creates an import cycle"),
                                );
                            }
                        }
                        _ => {}
                    }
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
