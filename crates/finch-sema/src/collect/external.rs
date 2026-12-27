//! External module seeding (`.meta` summaries and Rust FFI bindings).

use super::*;

impl SemaContext {
    pub(super) fn seed_external_module(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        ext: &ExternalModuleSummary,
    ) {
        if let Some(meta) = ext.finch_meta() {
            self.seed_finch_meta_module(mid, pkg_id, meta);
            return;
        }
        let mut scope = ModuleScope {
            id: mid,
            package_id: pkg_id,
            name: ext.module_name.clone(),
            unselected_hints: ext.unselected_hints.clone(),
            ..ModuleScope::default()
        };

        let rust = ext.rust_abi.as_deref().filter(|_| ext.is_rust_binding);
        if let Some(abi) = rust {
            self.rust_functions.extend(abi.functions.clone());
        }
        let mut type_defs: HashMap<String, DefId> = HashMap::new();
        let mut def_remap: HashMap<DefId, DefId> = HashMap::new();
        for et in &ext.types {
            let def_id = self.def_gen.next_id();
            if let Some(symbol) = rust.and_then(|abi| abi.descriptors.get(&et.name)) {
                self.rust_descriptors.insert(def_id, symbol.clone());
            }
            if let Some(src_def) = et.source_def_id {
                def_remap.insert(src_def, def_id);
            }
            let kind = if et.is_opaque {
                DefKind::Opaque
            } else if et.is_class {
                DefKind::Class
            } else {
                DefKind::Struct
            };
            self.register_def(def_id, mid, pkg_id, &et.name, Vis::Pub, kind, Span::DUMMY);
            let generics: Vec<HirGenericParam> = et
                .generic_params
                .iter()
                .map(|g| HirGenericParam {
                    id: self.alloc_type_param(),
                    name: g.clone(),
                    bounds: vec![],
                })
                .collect();
            self.opaques.insert(
                def_id,
                OpaqueInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: et.name.clone(),
                    vis: Vis::Pub,
                    generics,
                    facts: et.facts.clone(),
                    span: Span::DUMMY,
                },
            );
            self.type_facts.insert(def_id, et.facts.clone());
            scope.types.insert(et.name.clone(), def_id);
            type_defs.insert(et.name.clone(), def_id);
        }

        for etr in &ext.traits {
            let def_id = self.def_gen.next_id();
            self.register_def(
                def_id,
                mid,
                pkg_id,
                &etr.name,
                Vis::Pub,
                DefKind::Trait,
                Span::DUMMY,
            );
            let mut assoc_types = Vec::new();
            for aname in &etr.assoc_types {
                let aid = self.def_gen.next_id();
                self.register_def(
                    aid,
                    mid,
                    pkg_id,
                    aname,
                    Vis::Pub,
                    DefKind::AssocType,
                    Span::DUMMY,
                );
                assoc_types.push(AssocTypeInfo {
                    def_id: aid,
                    name: aname.clone(),
                    bounds: vec![],
                    span: Span::DUMMY,
                });
            }
            let mut method_ids = Vec::new();
            for em in &etr.methods {
                let mdef = self.def_gen.next_id();
                self.register_def(
                    mdef,
                    mid,
                    pkg_id,
                    &em.name,
                    Vis::Pub,
                    DefKind::TraitMethod,
                    Span::DUMMY,
                );
                let params = external_params(&em.params, &def_remap);
                let ret_ty = remap_external_ty(&em.ret_ty, &def_remap);
                let kind = FuncKind::TraitRequirement;
                self.funcs.insert(
                    mdef,
                    FuncSig {
                        vis: Vis::Pub,
                        is_static: em.is_static,
                        owner_def: Some(def_id),
                        owner_ty: Some(Ty::SelfTy),
                        trait_def: Some(def_id),
                        ..FuncSig::new(
                            mdef,
                            (mid, pkg_id),
                            kind,
                            &em.name,
                            params,
                            ret_ty,
                            Span::DUMMY,
                        )
                    },
                );
                if let Some(effects) = &em.ownership_summary {
                    self.ownership_summaries.insert(mdef, effects.clone());
                }
                if !em.callback_summaries.is_empty() {
                    self.callback_summaries
                        .insert(mdef, em.callback_summaries.clone());
                }
                method_ids.push(mdef);
            }
            self.traits.insert(
                def_id,
                TraitInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: etr.name.clone(),
                    vis: Vis::Pub,
                    generics: vec![],
                    supertraits: vec![],
                    assoc_types,
                    methods: method_ids,
                    span: Span::DUMMY,
                },
            );
            scope.types.insert(etr.name.clone(), def_id);
        }

        for ef in &ext.functions {
            let fdef = self.def_gen.next_id();
            let key = ef.callable_key();
            let owner_def = ef
                .owner_type
                .as_ref()
                .and_then(|o| type_defs.get(o).copied());
            let (def_kind, kind) = match (owner_def, ef.is_static) {
                (None, _) => (DefKind::ExternalFunc, FuncKind::Free),
                (Some(_), true) => (DefKind::StaticMethod, FuncKind::StaticMethod),
                (Some(_), false) => (DefKind::ExternalMethod, FuncKind::InherentMethod),
            };
            self.register_def(fdef, mid, pkg_id, &ef.name, Vis::Pub, def_kind, Span::DUMMY);
            let params = external_params(&ef.params, &def_remap);
            let ret_ty = remap_external_ty(&ef.ret_ty, &def_remap);
            self.funcs.insert(
                fdef,
                FuncSig {
                    vis: Vis::Pub,
                    is_static: ef.is_static,
                    owner_def,
                    owner_ty: owner_def.map(|def| Ty::Opaque { def, args: vec![] }),
                    is_external_ffi: ext.is_rust_binding,
                    ffi_c_symbol: ef.c_symbol.clone(),
                    ffi_is_blocking: ef.is_blocking,
                    ..FuncSig::new(
                        fdef,
                        (mid, pkg_id),
                        kind,
                        &ef.name,
                        params,
                        ret_ty,
                        Span::DUMMY,
                    )
                },
            );
            if let Some(effects) = &ef.ownership_summary {
                self.ownership_summaries.insert(fdef, effects.clone());
            } else if !ext.is_rust_binding {
                self.ownership_summaries.insert(
                    fdef,
                    crate::OwnershipSummary::unknown_external(ef.params.len()),
                );
            }
            let callbacks = if ef.callback_summaries.is_empty() {
                vec![ParamSummary::default(); ef.params.len()]
            } else {
                ef.callback_summaries.clone()
            };
            self.callback_summaries.insert(fdef, callbacks);
            let exit_sum = if let Some(es) = &ef.exit_summary {
                es.clone()
            } else if ef.is_audited_exit_safe {
                ExitEffectSummary {
                    audited_safe: true,
                    ..ExitEffectSummary::default()
                }
            } else if ef
                .c_symbol
                .as_ref()
                .and_then(|symbol| self.rust_functions.get(symbol))
                .is_some_and(|call| call.execution.is_async())
            {
                ExitEffectSummary {
                    can_park: true,
                    reasons: vec![ExitViolationReason {
                        kind: ExitViolationKind::Parks,
                        detail: format!(
                            "async Rust call `{}` can suspend and is forbidden in exit actions",
                            ef.name
                        ),
                        call_chain: vec![ef.name.clone()],
                    }],
                    ..ExitEffectSummary::default()
                }
            } else if ext.is_rust_binding {
                ExitEffectSummary {
                    can_block: ef.is_blocking,
                    unknown_call: !ef.is_audited_exit_safe,
                    reasons: vec![ExitViolationReason {
                        kind: if ef.is_blocking {
                            ExitViolationKind::BlocksWorker
                        } else {
                            ExitViolationKind::UnverifiedFfi
                        },
                        detail: format!(
                            "foreign function `{}` lacks an audited exit-safe contract",
                            ef.name
                        ),
                        call_chain: vec![ef.name.clone()],
                    }],
                    ..ExitEffectSummary::default()
                }
            } else {
                ExitEffectSummary::default()
            };
            self.exit_summaries.insert(fdef, exit_sum);

            if let Some(odef) = owner_def {
                self.inherent_methods.entry(odef).or_default().push(fdef);
            } else {
                scope.funcs.entry(key).or_default().push(fdef);
                scope
                    .funcs_by_base
                    .entry(ef.name.clone())
                    .or_default()
                    .push(fdef);
            }
        }

        self.modules.insert(mid, scope);
    }
}

/// Remaps synthetic or source `DefId`s inside an `ExternalModuleSummary` type
/// to the newly allocated `DefId`s in `def_remap` so methods on returned opaque
/// Rust handles resolve identically.
pub(super) fn external_params(
    params: &[crate::module_loader::ExternalParamSummary],
    def_remap: &HashMap<DefId, DefId>,
) -> Vec<ParamSig> {
    params
        .iter()
        .map(|p| ParamSig {
            is_sending: p.is_sending,
            default_const: p.has_default.then_some(ConstValue::Void),
            ..ParamSig::new(
                p.external_label.clone(),
                p.internal_name.clone(),
                remap_external_ty(&p.ty, def_remap),
                Span::DUMMY,
            )
        })
        .collect()
}

pub(super) fn remap_external_ty(ty: &Ty, def_remap: &HashMap<DefId, DefId>) -> Ty {
    if def_remap.is_empty() {
        return ty.clone();
    }
    ty.map_defs(&mut |def| def_remap.get(&def).copied().unwrap_or(def))
}

/// The defs of one `.meta` summary as this context knows them. A def the
/// summary names without declaring it gets a hidden opaque type the first
/// time a declaration names it.
struct MetaRemap {
    module: ModuleId,
    package: PackageId,
    defs: HashMap<DefId, DefId>,
}

/// The type parameters one declaration of a summary can name, by the id and
/// by the name the summary wrote.
#[derive(Clone, Default)]
struct MetaParams {
    ids: HashMap<TypeParamId, TypeParamId>,
    names: HashMap<String, TypeParamId>,
}

impl MetaParams {
    fn rename(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Param { id, name } => Ty::Param {
                id: self
                    .ids
                    .get(id)
                    .or_else(|| self.names.get(name))
                    .copied()
                    .unwrap_or(*id),
                name: name.clone(),
            },
            _ => ty.map_children(|child| self.rename(child)),
        }
    }
}

impl SemaContext {
    fn lookup_known_trait_by_name(
        &self,
        name: &str,
        local_traits: &HashMap<String, DefId>,
    ) -> Option<DefId> {
        if let Some(&id) = local_traits.get(name) {
            return Some(id);
        }
        for (&tid, tr) in &self.traits {
            if tr.name == name {
                return Some(tid);
            }
        }
        None
    }

    fn remap_meta_def(&mut self, remap: &mut MetaRemap, def: DefId) -> DefId {
        if def.raw() < WellKnown::FIRST_USER_DEF {
            return def;
        }
        if let Some(&mapped) = remap.defs.get(&def) {
            return mapped;
        }
        if self.defs.contains_key(&def) {
            return def;
        }
        let fresh = self.def_gen.next_id();
        let hidden_name = format!("__private_{}", fresh.raw());
        self.register_def(
            fresh,
            remap.module,
            remap.package,
            &hidden_name,
            Vis::Private,
            DefKind::Opaque,
            Span::DUMMY,
        );
        self.opaques.insert(
            fresh,
            OpaqueInfo {
                def_id: fresh,
                module_id: remap.module,
                package_id: remap.package,
                name: hidden_name,
                vis: Vis::Private,
                generics: Vec::new(),
                facts: TypeFacts::default(),
                span: Span::DUMMY,
            },
        );
        remap.defs.insert(def, fresh);
        fresh
    }

    fn remap_meta_generics(
        &mut self,
        remap: &mut MetaRemap,
        params: &mut MetaParams,
        generics: &[HirGenericParam],
    ) -> Vec<HirGenericParam> {
        generics
            .iter()
            .map(|g| {
                let id = self.alloc_type_param();
                params.ids.insert(g.id, id);
                params.names.insert(g.name.clone(), id);
                let bounds = g
                    .bounds
                    .iter()
                    .map(|&b| self.remap_meta_def(remap, b))
                    .collect();
                HirGenericParam {
                    id,
                    name: g.name.clone(),
                    bounds,
                }
            })
            .collect()
    }

    /// `Ty::map_defs` fixes the order in which the defs of `ty` are met, and
    /// with it the numbers of the hidden ones.
    fn remap_meta_ty(&mut self, remap: &mut MetaRemap, params: &MetaParams, ty: &Ty) -> Ty {
        params.rename(&ty.map_defs(&mut |def| self.remap_meta_def(remap, def)))
    }

    fn remap_meta_where(
        &mut self,
        remap: &mut MetaRemap,
        params: &MetaParams,
        preds: &[HirWherePredicate],
    ) -> Vec<HirWherePredicate> {
        preds
            .iter()
            .map(|p| match p {
                HirWherePredicate::Bound { ty, trait_def } => HirWherePredicate::Bound {
                    ty: self.remap_meta_ty(remap, params, ty),
                    trait_def: self.remap_meta_def(remap, *trait_def),
                },
                HirWherePredicate::Equal { lhs, rhs } => HirWherePredicate::Equal {
                    lhs: self.remap_meta_ty(remap, params, lhs),
                    rhs: self.remap_meta_ty(remap, params, rhs),
                },
            })
            .collect()
    }

    fn remap_meta_const(
        &mut self,
        remap: &mut MetaRemap,
        params: &MetaParams,
        cv: &ConstValue,
    ) -> ConstValue {
        match cv {
            ConstValue::Tuple(items) => ConstValue::Tuple(
                items
                    .iter()
                    .map(|i| self.remap_meta_const(remap, params, i))
                    .collect(),
            ),
            ConstValue::Array(items) => ConstValue::Array(
                items
                    .iter()
                    .map(|i| self.remap_meta_const(remap, params, i))
                    .collect(),
            ),
            ConstValue::Dict(entries) => ConstValue::Dict(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            self.remap_meta_const(remap, params, k),
                            self.remap_meta_const(remap, params, v),
                        )
                    })
                    .collect(),
            ),
            ConstValue::Struct { struct_def, parts } => {
                let struct_def = self.remap_meta_def(remap, *struct_def);
                let parts = self.remap_meta_parts(remap, params, parts);
                ConstValue::Struct { struct_def, parts }
            }
            ConstValue::EnumUnit { enum_def, tag } => ConstValue::EnumUnit {
                enum_def: self.remap_meta_def(remap, *enum_def),
                tag: *tag,
            },
            ConstValue::EnumCase {
                enum_def,
                tag,
                parts,
            } => {
                let enum_def = self.remap_meta_def(remap, *enum_def);
                let parts = self.remap_meta_parts(remap, params, parts);
                ConstValue::EnumCase {
                    enum_def,
                    tag: *tag,
                    parts,
                }
            }
            ConstValue::ModuleService { state_ty } => ConstValue::ModuleService {
                state_ty: self.remap_meta_ty(remap, params, state_ty),
            },
            ConstValue::OptionalSome(inner) => {
                ConstValue::OptionalSome(Box::new(self.remap_meta_const(remap, params, inner)))
            }
            other => other.clone(),
        }
    }

    fn remap_meta_parts(
        &mut self,
        remap: &mut MetaRemap,
        params: &MetaParams,
        parts: &crate::hir::ConstParts,
    ) -> crate::hir::ConstParts {
        // The parameters of the parts are in scope of their values alone.
        let mut local = params.clone();
        let own: Vec<TypeParamId> = parts
            .params
            .iter()
            .map(|&pid| {
                if let Some(&existing) = local.ids.get(&pid) {
                    existing
                } else {
                    let fresh = self.alloc_type_param();
                    local.ids.insert(pid, fresh);
                    fresh
                }
            })
            .collect();
        let values = parts
            .values
            .iter()
            .map(|(ty, val)| {
                (
                    self.remap_meta_ty(remap, &local, ty),
                    self.remap_meta_const(remap, &local, val),
                )
            })
            .collect();
        crate::hir::ConstParts {
            params: own,
            values,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn seed_finch_meta_module(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        meta: &crate::meta::ModuleSummary,
    ) {
        use crate::meta::MetaTypeKind;

        let mut scope = ModuleScope {
            id: mid,
            package_id: pkg_id,
            name: meta.identity.module_name.clone(),
            ..ModuleScope::default()
        };

        let mut type_defs: HashMap<String, DefId> = HashMap::new();
        let mut trait_defs: HashMap<String, DefId> = HashMap::new();
        let mut remap = MetaRemap {
            module: mid,
            package: pkg_id,
            defs: HashMap::new(),
        };

        // 1. Pre-allocate nominal type and trait DefIds so mutual references remap cleanly.
        for t in &meta.types {
            let def_id = if t.source_def_id.raw() < WellKnown::FIRST_USER_DEF {
                t.source_def_id
            } else {
                self.def_gen.next_id()
            };
            remap.defs.insert(t.source_def_id, def_id);
            let kind = match t.kind {
                MetaTypeKind::Struct => DefKind::Struct,
                MetaTypeKind::Class | MetaTypeKind::Actor => DefKind::Class,
                MetaTypeKind::Enum => DefKind::Enum,
                MetaTypeKind::TypeAlias => DefKind::TypeAlias,
            };
            self.register_def(def_id, mid, pkg_id, &t.name, Vis::Pub, kind, Span::DUMMY);
            self.type_params
                .insert(def_id, t.generics.iter().map(|g| g.name.clone()).collect());
            scope.types.insert(t.name.clone(), def_id);
            type_defs.insert(t.name.clone(), def_id);
        }

        for tr in &meta.traits {
            let def_id = self.def_gen.next_id();
            self.register_def(
                def_id,
                mid,
                pkg_id,
                &tr.name,
                Vis::Pub,
                DefKind::Trait,
                Span::DUMMY,
            );
            scope.types.insert(tr.name.clone(), def_id);
            trait_defs.insert(tr.name.clone(), def_id);
        }

        // 2. Populate nominal type declarations (structs, classes/actors, enums, aliases).
        let mut owner_envs: HashMap<DefId, (Ty, DefId, MetaParams)> = HashMap::new();

        let dummy_expr = || Expr {
            id: ast::NodeId::DUMMY,
            span: Span::DUMMY,
            kind: ast::ExprKind::Error,
        };

        for t in &meta.types {
            let def_id = type_defs[&t.name];
            let mut params = MetaParams::default();
            let generics = self.remap_meta_generics(&mut remap, &mut params, &t.generics);
            let where_predicates = self.remap_meta_where(&mut remap, &params, &t.where_predicates);
            let args = generic_args(&generics);
            let fields: Vec<FieldInfo> = t
                .fields
                .iter()
                .enumerate()
                .map(|(index, f)| FieldInfo {
                    index,
                    name: f.name.clone(),
                    vis: if f.is_pub { Vis::Pub } else { Vis::Private },
                    is_var: f.is_var,
                    is_weak: f.is_weak,
                    ty: self.remap_meta_ty(&mut remap, &params, &f.ty),
                    default_expr: None,
                    default_const: f
                        .default_const
                        .as_ref()
                        .map(|cv| self.remap_meta_const(&mut remap, &params, cv)),
                    span: Span::DUMMY,
                })
                .collect();

            let self_ty = match t.kind {
                MetaTypeKind::Struct => {
                    self.structs.insert(
                        def_id,
                        StructInfo {
                            def_id,
                            module_id: mid,
                            package_id: pkg_id,
                            name: t.name.clone(),
                            vis: Vis::Pub,
                            generics: generics.clone(),
                            where_predicates,
                            fields,
                            computed_props: Vec::new(),
                            synthesized_trait_paths: Vec::new(),
                            synthesized_ops: None,
                            has_explicit_init: !t.synthesized_init_pub,
                            span: Span::DUMMY,
                        },
                    );
                    Ty::Struct { def: def_id, args }
                }
                MetaTypeKind::Class | MetaTypeKind::Actor => {
                    self.classes.insert(
                        def_id,
                        ClassInfo {
                            def_id,
                            is_actor: t.kind == MetaTypeKind::Actor,
                            module_id: mid,
                            package_id: pkg_id,
                            name: t.name.clone(),
                            vis: Vis::Pub,
                            generics: generics.clone(),
                            where_predicates,
                            fields,
                            computed_props: Vec::new(),
                            synthesized_trait_paths: Vec::new(),
                            synthesized_init: None,
                            has_explicit_init: true,
                            span: Span::DUMMY,
                        },
                    );
                    Ty::Class { def: def_id, args }
                }
                MetaTypeKind::Enum => {
                    let cases = t
                        .cases
                        .iter()
                        .map(|c| EnumCaseInfo {
                            labels: c.labels.clone(),
                            data_record: None,
                            tag: c.tag,
                            name: c.name.clone(),
                            payload: c
                                .payload
                                .iter()
                                .map(|p| self.remap_meta_ty(&mut remap, &params, p))
                                .collect(),
                            defaults: c
                                .defaults
                                .iter()
                                .map(|d| {
                                    d.as_ref().map(|cv| PayloadDefault {
                                        expr: dummy_expr(),
                                        value: Some(self.remap_meta_const(&mut remap, &params, cv)),
                                    })
                                })
                                .collect(),
                            span: Span::DUMMY,
                        })
                        .collect();
                    self.enums.insert(
                        def_id,
                        EnumInfo {
                            def_id,
                            module_id: mid,
                            package_id: pkg_id,
                            name: t.name.clone(),
                            vis: Vis::Pub,
                            generics: generics.clone(),
                            where_predicates,
                            cases,
                            synthesized_trait_paths: Vec::new(),
                            span: Span::DUMMY,
                        },
                    );
                    Ty::Enum { def: def_id, args }
                }
                MetaTypeKind::TypeAlias => {
                    let target = t.alias_target.as_ref().map_or(Ty::Error, |target| {
                        self.remap_meta_ty(&mut remap, &params, target)
                    });
                    self.type_aliases.insert(
                        def_id,
                        TypeAliasInfo {
                            def_id,
                            module_id: mid,
                            package_id: pkg_id,
                            name: t.name.clone(),
                            vis: Vis::Pub,
                            generics: generics.clone(),
                            target: target.clone(),
                            span: Span::DUMMY,
                        },
                    );
                    target
                }
            };

            if t.kind != MetaTypeKind::TypeAlias {
                self.type_facts.insert(def_id, t.facts.clone());
                let impl_id = self.def_gen.next_id();
                self.impls.insert(
                    impl_id,
                    ImplInfo {
                        def_id: impl_id,
                        module_id: mid,
                        package_id: pkg_id,
                        generics,
                        trait_def: None,
                        target_ty: self_ty.clone(),
                        target_nominal: Some(def_id),
                        where_predicates: Vec::new(),
                        methods: Vec::new(),
                        inits: Vec::new(),
                        is_synthesized: false,
                        span: Span::DUMMY,
                    },
                );
                owner_envs.insert(def_id, (self_ty, impl_id, params));
            }
        }

        // 3. Populate traits and requirement signatures.
        for tr in &meta.traits {
            let def_id = trait_defs[&tr.name];
            let supertraits = tr
                .supertraits
                .iter()
                .filter_map(|s| self.lookup_known_trait_by_name(s, &trait_defs))
                .collect();
            let mut assoc_types = Vec::new();
            for aname in &tr.assoc_types {
                let aid = self.def_gen.next_id();
                self.register_def(
                    aid,
                    mid,
                    pkg_id,
                    aname,
                    Vis::Pub,
                    DefKind::AssocType,
                    Span::DUMMY,
                );
                assoc_types.push(AssocTypeInfo {
                    def_id: aid,
                    name: aname.clone(),
                    bounds: Vec::new(),
                    span: Span::DUMMY,
                });
            }
            let mut method_ids = Vec::new();
            for m in &tr.methods {
                let mdef = self.def_gen.next_id();
                self.register_def(
                    mdef,
                    mid,
                    pkg_id,
                    &m.name,
                    Vis::Pub,
                    DefKind::TraitMethod,
                    Span::DUMMY,
                );
                let mut scope_params = MetaParams::default();
                let generics = self.remap_meta_generics(&mut remap, &mut scope_params, &m.generics);
                let where_predicates =
                    self.remap_meta_where(&mut remap, &scope_params, &m.where_predicates);
                let params = m
                    .params
                    .iter()
                    .map(|p| ParamSig {
                        is_sending: p.is_sending,
                        is_variadic: p.is_variadic,
                        default_const: p
                            .default_const
                            .as_ref()
                            .map(|cv| self.remap_meta_const(&mut remap, &scope_params, cv))
                            .or_else(|| p.has_default.then_some(ConstValue::Void)),
                        ..ParamSig::new(
                            p.ext_label.clone(),
                            p.int_name.clone(),
                            self.remap_meta_ty(&mut remap, &scope_params, &p.ty),
                            Span::DUMMY,
                        )
                    })
                    .collect();
                let ret_ty = self.remap_meta_ty(&mut remap, &scope_params, &m.ret_ty);
                self.funcs.insert(
                    mdef,
                    FuncSig {
                        vis: Vis::Pub,
                        is_static: m.is_static,
                        callable_key: m.callable_key.clone(),
                        owner_def: Some(def_id),
                        owner_ty: Some(Ty::SelfTy),
                        trait_def: Some(def_id),
                        generics,
                        where_predicates,
                        ..FuncSig::new(
                            mdef,
                            (mid, pkg_id),
                            FuncKind::TraitRequirement,
                            &m.name,
                            params,
                            ret_ty,
                            Span::DUMMY,
                        )
                    },
                );
                if let Some(effects) = &m.ownership_summary {
                    self.ownership_summaries.insert(mdef, effects.clone());
                }
                if !m.callback_summaries.is_empty() {
                    self.callback_summaries
                        .insert(mdef, m.callback_summaries.clone());
                }
                self.exit_summaries.insert(mdef, m.exit_summary.clone());
                method_ids.push(mdef);
            }
            self.traits.insert(
                def_id,
                TraitInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: tr.name.clone(),
                    vis: Vis::Pub,
                    generics: Vec::new(),
                    supertraits,
                    assoc_types,
                    methods: method_ids,
                    span: Span::DUMMY,
                },
            );
        }

        // 4. Populate free functions, inherent/static methods, and explicit `init`s.
        for ef in &meta.functions {
            let fdef = self.def_gen.next_id();
            let owner_def = ef
                .owner_type
                .as_deref()
                .map(|o| o.split('<').next().unwrap_or(o))
                .and_then(|base| type_defs.get(base).copied());
            let is_init = owner_def.is_some() && ef.is_static && ef.name == "init";
            let (def_kind, kind) = match (owner_def, ef.is_static) {
                (None, _) => (DefKind::ExternalFunc, FuncKind::Free),
                (Some(_), true) if is_init => (DefKind::Init, FuncKind::Init),
                (Some(_), true) => (DefKind::StaticMethod, FuncKind::StaticMethod),
                (Some(_), false) => (DefKind::ExternalMethod, FuncKind::InherentMethod),
            };
            self.register_def(fdef, mid, pkg_id, &ef.name, Vis::Pub, def_kind, Span::DUMMY);

            let (owner_ty, impl_id, mut scope_params) = owner_def
                .and_then(|odef| owner_envs.get(&odef).cloned())
                .map_or_else(
                    || (None, None, MetaParams::default()),
                    |(ty, imp, own)| (Some(ty), Some(imp), own),
                );
            let generics = self.remap_meta_generics(&mut remap, &mut scope_params, &ef.generics);
            let where_predicates =
                self.remap_meta_where(&mut remap, &scope_params, &ef.where_predicates);
            let params = ef
                .params
                .iter()
                .map(|p| ParamSig {
                    is_sending: p.is_sending,
                    is_variadic: p.is_variadic,
                    default_const: p
                        .default_const
                        .as_ref()
                        .map(|cv| self.remap_meta_const(&mut remap, &scope_params, cv))
                        .or_else(|| p.has_default.then_some(ConstValue::Void)),
                    ..ParamSig::new(
                        p.ext_label.clone(),
                        p.int_name.clone(),
                        self.remap_meta_ty(&mut remap, &scope_params, &p.ty),
                        Span::DUMMY,
                    )
                })
                .collect();
            let ret_ty = self.remap_meta_ty(&mut remap, &scope_params, &ef.ret_ty);
            let key = ef.callable_key.clone();
            self.funcs.insert(
                fdef,
                FuncSig {
                    vis: Vis::Pub,
                    is_static: ef.is_static,
                    callable_key: key.clone(),
                    owner_def,
                    owner_ty,
                    impl_id,
                    generics,
                    where_predicates,
                    ffi_c_symbol: Some(ef.symbol.clone()),
                    ..FuncSig::new(
                        fdef,
                        (mid, pkg_id),
                        kind,
                        &ef.name,
                        params,
                        ret_ty,
                        Span::DUMMY,
                    )
                },
            );
            if let Some(effects) = &ef.ownership_summary {
                self.ownership_summaries.insert(fdef, effects.clone());
            } else {
                self.ownership_summaries.insert(
                    fdef,
                    crate::OwnershipSummary::unknown_external(ef.params.len()),
                );
            }
            let callbacks = if ef.callback_summaries.is_empty() {
                vec![ParamSummary::default(); ef.params.len()]
            } else {
                ef.callback_summaries.clone()
            };
            self.callback_summaries.insert(fdef, callbacks);
            self.exit_summaries.insert(fdef, ef.exit_summary.clone());

            if let Some(odef) = owner_def {
                if is_init {
                    self.explicit_inits.entry(odef).or_default().push(fdef);
                    if let Some(st) = self.structs.get_mut(&odef) {
                        st.has_explicit_init = true;
                    }
                    if let Some(cl) = self.classes.get_mut(&odef) {
                        cl.has_explicit_init = true;
                    }
                } else {
                    self.inherent_methods.entry(odef).or_default().push(fdef);
                }
            } else {
                scope.funcs.entry(key).or_default().push(fdef);
                scope
                    .funcs_by_base
                    .entry(ef.name.clone())
                    .or_default()
                    .push(fdef);
            }
        }

        // 5. Populate exported module `let` and type `static let` constants.
        for c in &meta.constants {
            let cdef = self.def_gen.next_id();
            self.register_def(
                cdef,
                mid,
                pkg_id,
                &c.name,
                Vis::Pub,
                DefKind::ModuleLet,
                Span::DUMMY,
            );
            let owner_def = c
                .owner_type
                .as_deref()
                .map(|o| o.split('<').next().unwrap_or(o))
                .and_then(|base| type_defs.get(base).copied());
            let (owner, params) = if let Some(odef) = owner_def
                && let Some((_, impl_id, own)) = owner_envs.get(&odef)
            {
                (
                    Some(ConstantOwner {
                        nominal: odef,
                        impl_id: *impl_id,
                    }),
                    own.clone(),
                )
            } else {
                (None, MetaParams::default())
            };
            let ty = self.remap_meta_ty(&mut remap, &params, &c.ty);
            let const_val = c
                .value
                .as_ref()
                .map(|cv| self.remap_meta_const(&mut remap, &params, cv));
            self.module_lets.insert(
                cdef,
                ModuleLetInfo {
                    def_id: cdef,
                    module_id: mid,
                    package_id: pkg_id,
                    name: c.name.clone(),
                    vis: Vis::Pub,
                    owner,
                    is_var: false,
                    annotated_ty: Some(ty.clone()),
                    ty,
                    ast_init: dummy_expr(),
                    const_val,
                    const_error: None,
                    span: Span::DUMMY,
                },
            );
            if let Some(odef) = owner_def {
                self.static_lets.entry(odef).or_default().push(cdef);
            } else {
                scope.values.insert(c.name.clone(), cdef);
            }
        }

        // 6. Populate exported trait conformances (including `is_synthesized` for constant `==` / dict keys).
        for conf in &meta.conformances {
            let Some(trait_def) = self.lookup_known_trait_by_name(&conf.trait_name, &trait_defs)
            else {
                continue;
            };
            let mut params = MetaParams::default();
            if let Some(odef) = conf
                .target_ty
                .nominal_def()
                .map(|d| self.remap_meta_def(&mut remap, d))
                && let Some((_, _, own)) = owner_envs.get(&odef)
            {
                params.clone_from(own);
            }
            let generics = self.remap_meta_generics(&mut remap, &mut params, &conf.generics);
            let target_ty = self.remap_meta_ty(&mut remap, &params, &conf.target_ty);
            let where_predicates =
                self.remap_meta_where(&mut remap, &params, &conf.where_predicates);
            let assoc_bindings = conf
                .assoc_bindings
                .iter()
                .map(|(k, v)| (k.clone(), self.remap_meta_ty(&mut remap, &params, v)))
                .collect();
            self.register_conformance(HirConformance {
                id: crate::ids::ConformanceId::new(0),
                module_id: mid,
                package_id: pkg_id,
                generics,
                trait_def,
                target_ty,
                where_predicates,
                assoc_bindings,
                method_impls: BTreeMap::new(),
                is_synthesized: conf.is_synthesized,
                span: Span::DUMMY,
            });
        }

        self.modules.insert(mid, scope);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{
        COMPILER_VERSION, META_FORMAT_VERSION, MetaFuncEntry, MetaIdentity, MetaParamEntry,
        MetaTypeEntry, MetaTypeKind, ModuleSummary,
    };
    use crate::module_loader::{PackageInput, load_package};

    /// Ids no context holds, so that each one needs an answer from the remap.
    const FOREIGN: u32 = 4_000_000_000;
    /// The one type the summary declares.
    const SHELF: u32 = 100;
    /// How many defs the summary names without declaring them.
    const HIDDEN: u32 = 16;

    struct Probe {
        bound: DefId,
        conditions: Vec<HirWherePredicate>,
        default: ConstValue,
        params: Vec<Ty>,
        ret: Ty,
    }

    /// A signature with every kind of type. `def` numbers the defs in the
    /// order a remap meets them: the head of a nominal type before its
    /// arguments, the base of a projection before its trait, the traits of an
    /// existential from left to right.
    fn probe(def: impl Fn(u32) -> DefId, param: impl Fn(u32) -> TypeParamId) -> Probe {
        let nominal = |n: u32| Ty::Opaque {
            def: def(n),
            args: Vec::new(),
        };
        let item = |id: u32, name: &str| Ty::Param {
            id: param(id),
            name: name.to_string(),
        };
        let conditions = vec![
            HirWherePredicate::Bound {
                ty: item(71, "U"),
                trait_def: def(1),
            },
            HirWherePredicate::Equal {
                lhs: Ty::AssocProj {
                    base: Box::new(item(71, "U")),
                    trait_def: def(1),
                    assoc_name: "Item".to_string(),
                },
                rhs: nominal(2),
            },
        ];
        let default = ConstValue::EnumCase {
            enum_def: def(3),
            tag: 1,
            parts: crate::hir::ConstParts {
                params: vec![param(80)],
                values: vec![
                    (
                        item(80, "V"),
                        ConstValue::Struct {
                            struct_def: def(4),
                            parts: crate::hir::ConstParts {
                                params: Vec::new(),
                                values: Vec::new(),
                            },
                        },
                    ),
                    (
                        Ty::Enum {
                            def: def(5),
                            args: Vec::new(),
                        },
                        ConstValue::EnumUnit {
                            enum_def: def(5),
                            tag: 0,
                        },
                    ),
                ],
            },
        };
        let params = vec![
            Ty::Struct {
                def: def(SHELF),
                args: vec![
                    item(71, "U"),
                    Ty::Opaque {
                        def: def(6),
                        args: vec![Ty::Class {
                            def: def(7),
                            args: Vec::new(),
                        }],
                    },
                ],
            },
            Ty::AssocProj {
                base: Box::new(Ty::Enum {
                    def: def(8),
                    args: Vec::new(),
                }),
                trait_def: def(9),
                assoc_name: "Out".to_string(),
            },
            Ty::Existential {
                traits: vec![def(10), WellKnown::Send.def_id(), def(11)],
                is_send: true,
            },
            Ty::Fn {
                // The second is known by its name alone, the third not at all.
                params: vec![nominal(12), item(999, "U"), item(998, "Z")],
                ret: Box::new(Ty::Tuple(vec![
                    TupleFieldTy {
                        label: Some("first".to_string()),
                        ty: nominal(13),
                    },
                    TupleFieldTy {
                        label: None,
                        ty: Ty::Array(Box::new(Ty::Optional(Box::new(Ty::Result {
                            ok: Box::new(Ty::Dict(
                                Box::new(Ty::Set(Box::new(Ty::Class {
                                    def: def(14),
                                    args: Vec::new(),
                                }))),
                                Box::new(nominal(6)),
                            )),
                            err: Box::new(Ty::Struct {
                                def: def(15),
                                args: Vec::new(),
                            }),
                        })))),
                    },
                ])),
                is_send: true,
            },
        ];
        let ret = Ty::Struct {
            def: def(SHELF),
            args: vec![Ty::int(), nominal(2), Ty::SelfTy],
        };
        Probe {
            bound: def(0),
            conditions,
            default,
            params,
            ret,
        }
    }

    fn summary() -> ModuleSummary {
        let written = probe(|n| DefId::new(FOREIGN + n), TypeParamId::new);
        let param = |ty: &Ty, default_const: Option<ConstValue>| MetaParamEntry {
            ext_label: None,
            int_name: "value".to_string(),
            ty: ty.clone(),
            is_sending: false,
            is_variadic: false,
            has_default: default_const.is_some(),
            default_const,
        };
        let mut params = Vec::new();
        for (index, ty) in written.params.iter().enumerate() {
            let default = (index == 0).then(|| written.default.clone());
            params.push(param(ty, default));
        }
        ModuleSummary {
            identity: MetaIdentity {
                format_version: META_FORMAT_VERSION,
                compiler_version: COMPILER_VERSION.to_string(),
                abi_version: 0,
                package_name: "shelves".to_string(),
                module_name: "shelves".to_string(),
                target: String::new(),
                fingerprint: 0,
                dependency_fingerprints: BTreeMap::new(),
                consulted_prelude_names: Vec::new(),
            },
            types: vec![MetaTypeEntry {
                source_def_id: DefId::new(FOREIGN + SHELF),
                name: "Shelf".to_string(),
                kind: MetaTypeKind::Struct,
                generics: vec![
                    HirGenericParam {
                        id: TypeParamId::new(70),
                        name: "A".to_string(),
                        bounds: Vec::new(),
                    },
                    HirGenericParam {
                        id: TypeParamId::new(72),
                        name: "B".to_string(),
                        bounds: Vec::new(),
                    },
                    HirGenericParam {
                        id: TypeParamId::new(73),
                        name: "C".to_string(),
                        bounds: Vec::new(),
                    },
                ],
                where_predicates: Vec::new(),
                fields: Vec::new(),
                cases: Vec::new(),
                alias_target: None,
                synthesized_init_pub: false,
                synthesized_copy_pub: false,
                facts: TypeFacts::default(),
            }],
            traits: Vec::new(),
            functions: vec![MetaFuncEntry {
                name: "probe".to_string(),
                callable_key: CallableKey::new("probe", vec![None; params.len()]),
                owner_type: None,
                is_static: false,
                generics: vec![HirGenericParam {
                    id: TypeParamId::new(71),
                    name: "U".to_string(),
                    bounds: vec![written.bound],
                }],
                where_predicates: written.conditions,
                params,
                ret_ty: written.ret,
                callback_summaries: Vec::new(),
                ownership_summary: None,
                exit_summary: ExitEffectSummary::default(),
                symbol: "probe".to_string(),
            }],
            constants: Vec::new(),
            conformances: Vec::new(),
            templates: Vec::new(),
        }
    }

    fn context() -> SemaContext {
        let input = PackageInput::single_file("main.finch", "func main() {}\n");
        let mut bag = DiagnosticBag::new();
        let target = finch_syntax::TargetEnv {
            os: "macOS",
            arch: "arm64",
        };
        SemaContext::new(&load_package(&input, target, &mut bag))
    }

    /// A summary names the defs of its own compilation. Each one becomes a
    /// def of this context, and one the summary does not declare becomes a
    /// hidden opaque type, numbered in the order the signature names them.
    #[test]
    fn a_summary_gets_new_defs_in_the_order_its_types_name_them() {
        let mut ctx = context();
        let module = ModuleId::new(4_000);
        let package = ctx.package_id;
        ctx.seed_finch_meta_module(module, package, &summary());

        let shelf = ctx.modules.get(&module).and_then(|m| m.types.get("Shelf"));
        let shelf = shelf.copied().unwrap_or(DefId::new(0));
        let found: Vec<&FuncSig> = ctx.funcs.values().filter(|f| f.name == "probe").collect();
        assert_eq!(found.len(), 1);
        for sig in found {
            // The function takes the next id, and the hidden defs follow it.
            let first = sig.def_id.raw() + 1;
            assert_eq!(sig.generics.len(), 1);
            let own = sig.generics.first().map_or(0, |g| g.id.raw());
            let wanted = probe(
                |n| match n {
                    SHELF => shelf,
                    n => DefId::new(first + n),
                },
                |id| match id {
                    71 | 999 => TypeParamId::new(own),
                    // The parameter of the constant's parts is new as well.
                    80 => TypeParamId::new(own + 1),
                    id => TypeParamId::new(id),
                },
            );
            let bounds: Vec<_> = sig.generics.iter().map(|g| g.bounds.clone()).collect();
            assert_eq!(bounds, [vec![wanted.bound]]);
            assert_eq!(sig.where_predicates, wanted.conditions);
            let params: Vec<Ty> = sig.params.iter().map(|p| p.ty.clone()).collect();
            assert_eq!(params, wanted.params);
            let default = sig.params.first().and_then(|p| p.default_const.clone());
            assert_eq!(default, Some(wanted.default));
            assert_eq!(sig.ret_ty, wanted.ret);

            let mut hidden: Vec<(u32, &str)> = ctx
                .opaques
                .values()
                .filter(|o| o.module_id == module)
                .map(|o| (o.def_id.raw(), o.name.as_str()))
                .collect();
            hidden.sort_unstable();
            let names: Vec<String> = (first..first + HIDDEN)
                .map(|raw| format!("__private_{raw}"))
                .collect();
            let wanted: Vec<(u32, &str)> =
                (first..).zip(names.iter().map(String::as_str)).collect();
            assert_eq!(hidden, wanted);
        }
    }

    /// A Rust binding maps the defs it lists and keeps every other one.
    #[test]
    fn a_binding_maps_the_defs_it_lists_wherever_a_type_names_them() {
        let source = |n: u32| DefId::new(FOREIGN + n);
        let moved = |n: u32| {
            if n.is_multiple_of(2) {
                DefId::new(50_000 + n)
            } else {
                source(n)
            }
        };
        let listed: HashMap<DefId, DefId> = (0..=SHELF)
            .filter(|n| n.is_multiple_of(2))
            .map(|n| (source(n), moved(n)))
            .collect();
        let written = probe(source, TypeParamId::new);
        let wanted = probe(moved, TypeParamId::new);
        let remapped: Vec<Ty> = written
            .params
            .iter()
            .chain([&written.ret])
            .map(|ty| remap_external_ty(ty, &listed))
            .collect();
        let wanted: Vec<Ty> = wanted.params.into_iter().chain([wanted.ret]).collect();
        assert_eq!(remapped, wanted);
        let kept: Vec<Ty> = written
            .params
            .iter()
            .map(|ty| remap_external_ty(ty, &HashMap::new()))
            .collect();
        assert_eq!(kept, written.params);
    }
}
