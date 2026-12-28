//! What a program can name before its own declarations are collected: the
//! prelude, the native part of the standard library and external modules.

mod builtin;
mod external;
mod handles;
mod prelude;
mod runtime;
mod search;
mod standard;
mod values;

pub(crate) use builtin::{ELEMENT_PARAM, VALUE_PARAM};
pub(super) use runtime::attach_source_builtins;

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use super::{ConformanceIndex, ModuleNames, ModuleScope, SemaContext, test_files};
use crate::hir::SemaMetrics;
use crate::ids::{DefIdGen, ModuleId, PackageId};
use crate::module_loader::LoadedPackage;

impl SemaContext {
    /// Creates a new [`SemaContext`] seeded with the Finch prelude and standard library.
    pub fn new(loaded: &LoadedPackage) -> Self {
        let mut ctx = Self {
            package_id: loaded.package_id,
            package_name: loaded.package_name.clone(),
            root_module: loaded.root_module,
            topo_order: loaded.topo_order.clone(),
            external_module_ids: loaded.external_modules.keys().copied().collect(),
            def_gen: DefIdGen::new(),
            next_type_param: 1,
            defs: HashMap::new(),
            modules: BTreeMap::new(),
            module_by_name: loaded.module_by_name.clone(),
            structs: BTreeMap::new(),
            classes: BTreeMap::new(),
            enums: BTreeMap::new(),
            opaques: BTreeMap::new(),
            traits: BTreeMap::new(),
            form_traits: Vec::new(),
            type_aliases: BTreeMap::new(),
            type_params: HashMap::new(),
            funcs: BTreeMap::new(),
            impls: BTreeMap::new(),
            module_lets: BTreeMap::new(),
            static_lets: BTreeMap::new(),
            inherent_methods: BTreeMap::new(),
            explicit_inits: BTreeMap::new(),
            builtin_methods: HashMap::new(),
            conformances: Vec::new(),
            tests: test_files::TestDeclarations::default(),
            conformance_index: ConformanceIndex::default(),
            func_where_envs: HashMap::new(),
            empty_where_env: crate::assoc::WhereEnv::default(),
            type_facts: HashMap::new(),
            transfer_conditional_params: HashMap::new(),
            cursor_nominals: OnceLock::new(),
            runtime_builtins: HashMap::new(),
            runtime_symbols: HashMap::new(),
            implicit_calls: HashMap::new(),
            rust_functions: Default::default(),
            rust_descriptors: HashMap::new(),
            callback_summaries: HashMap::new(),
            confined_callbacks: HashMap::new(),
            ownership_summaries: HashMap::new(),
            exit_summaries: HashMap::new(),
            metrics: SemaMetrics::default(),
            rewriter: None,
        };

        ctx.seed_prelude_and_stdlib();

        // Seed external modules (Rust bindgen / precompiled .meta summaries) in deterministic ModuleId order.
        let mut ext_ids: Vec<ModuleId> = loaded.external_modules.keys().copied().collect();
        ext_ids.sort();
        for mid in ext_ids {
            let ext = &loaded.external_modules[&mid];
            let pkg_id = loaded
                .package_ids
                .get(&ext.package_name)
                .copied()
                .unwrap_or(PackageId::new(999));
            ctx.seed_external_module(mid, pkg_id, ext);
        }

        // Create or update scopes for all loaded modules (user modules and on-demand embedded stdlib modules).
        for (&mid, lm) in &loaded.modules {
            let mut imported_names = HashMap::new();
            for (imp_name, _) in &lm.raw_imports {
                let target_opt = if lm.package_id == PackageId::STD {
                    crate::module_loader::stdlib_module_id(imp_name)
                        .or_else(|| loaded.module_by_name.get(imp_name).copied())
                } else {
                    lm.import_targets.get(imp_name).copied()
                };
                if let Some(target_id) = target_opt {
                    // The loader has refused a second module of the same name.
                    for key in [crate::module_loader::import_qualifier(imp_name), imp_name] {
                        imported_names.entry(key.to_owned()).or_insert(target_id);
                    }
                }
            }
            if let Some(existing) = ctx.modules.get_mut(&mid) {
                existing.imports = lm.resolved_imports.clone();
                existing.imported_names = imported_names;
            } else {
                ctx.modules.insert(
                    mid,
                    ModuleScope {
                        id: mid,
                        package_id: lm.package_id,
                        name: lm.name.clone(),
                        names: ModuleNames {
                            imports: lm.resolved_imports.clone(),
                            imported_names,
                            ..ModuleNames::default()
                        },
                        ..ModuleScope::default()
                    },
                );
            }

            if let Some(scope) = ctx.modules.get_mut(&mid) {
                scope.trusted_toolchain.clone_from(&lm.trusted_toolchain);
                scope.packed_files.clone_from(&lm.packed_files);
                if mid == loaded.root_module {
                    scope.unlisted_source =
                        crate::module_loader::unlisted_toolchain_source(lm, &loaded.source_map);
                }
                scope.files = lm.files.iter().map(|file| file.file).collect();
                scope.test_sources = std::sync::Arc::new(lm.test_sources.clone());
                scope.test_imports = lm.resolved_test_imports.clone();
                for (name, span) in &lm.raw_test_imports {
                    let short = crate::module_loader::import_qualifier(name);
                    for key in [name.as_str(), short] {
                        scope
                            .test_import_spans
                            .entry(key.to_owned())
                            .or_insert(*span);
                        if let Some(&id) = lm.import_targets.get(name)
                            && scope.test_imports.contains(&id)
                            && !scope.imported_names.contains_key(key)
                        {
                            scope
                                .test_imported_names
                                .entry(key.to_owned())
                                .or_insert(id);
                        }
                    }
                }
            }

            ctx.add_test_files(lm.test_files.iter().copied());
            ctx.seed_private_declarations(&lm.trusted_toolchain, mid);
        }

        ctx
    }
}
