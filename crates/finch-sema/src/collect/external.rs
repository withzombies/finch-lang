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
    match ty {
        Ty::Opaque { def, args } => Ty::Opaque {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Struct { def, args } => Ty::Struct {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Class { def, args } => Ty::Class {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Enum { def, args } => Ty::Enum {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Array(inner) => Ty::Array(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Dict(k, v) => Ty::Dict(
            Box::new(remap_external_ty(k, def_remap)),
            Box::new(remap_external_ty(v, def_remap)),
        ),
        Ty::Set(inner) => Ty::Set(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Optional(inner) => Ty::Optional(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(remap_external_ty(ok, def_remap)),
            err: Box::new(remap_external_ty(err, def_remap)),
        },
        Ty::Tuple(fields) => Ty::Tuple(
            fields
                .iter()
                .map(|f| TupleFieldTy {
                    label: f.label.clone(),
                    ty: remap_external_ty(&f.ty, def_remap),
                })
                .collect(),
        ),
        Ty::AssocProj {
            base,
            trait_def,
            assoc_name,
        } => Ty::AssocProj {
            base: Box::new(remap_external_ty(base, def_remap)),
            trait_def: def_remap.get(trait_def).copied().unwrap_or(*trait_def),
            assoc_name: assoc_name.clone(),
        },
        Ty::Fn {
            params,
            ret,
            is_send,
        } => Ty::Fn {
            params: params
                .iter()
                .map(|p| remap_external_ty(p, def_remap))
                .collect(),
            ret: Box::new(remap_external_ty(ret, def_remap)),
            is_send: *is_send,
        },
        Ty::Existential { traits, is_send } => Ty::Existential {
            traits: traits
                .iter()
                .map(|t| def_remap.get(t).copied().unwrap_or(*t))
                .collect(),
            is_send: *is_send,
        },
        other => other.clone(),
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

    fn remap_meta_def(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        def: DefId,
        def_remap: &mut HashMap<DefId, DefId>,
    ) -> DefId {
        if def.raw() < WellKnown::FIRST_USER_DEF {
            return def;
        }
        if let Some(&mapped) = def_remap.get(&def) {
            return mapped;
        }
        if self.defs.contains_key(&def) {
            return def;
        }
        let fresh = self.def_gen.next_id();
        let hidden_name = format!("__private_{}", fresh.raw());
        self.register_def(
            fresh,
            mid,
            pkg_id,
            &hidden_name,
            Vis::Private,
            DefKind::Opaque,
            Span::DUMMY,
        );
        self.opaques.insert(
            fresh,
            OpaqueInfo {
                def_id: fresh,
                module_id: mid,
                package_id: pkg_id,
                name: hidden_name,
                vis: Vis::Private,
                generics: Vec::new(),
                facts: TypeFacts::default(),
                span: Span::DUMMY,
            },
        );
        def_remap.insert(def, fresh);
        fresh
    }

    fn remap_meta_generics(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        generics: &[HirGenericParam],
        def_remap: &mut HashMap<DefId, DefId>,
        param_remap: &mut HashMap<TypeParamId, TypeParamId>,
        name_remap: &mut HashMap<String, TypeParamId>,
    ) -> Vec<HirGenericParam> {
        generics
            .iter()
            .map(|g| {
                let id = self.alloc_type_param();
                param_remap.insert(g.id, id);
                name_remap.insert(g.name.clone(), id);
                let bounds = g
                    .bounds
                    .iter()
                    .map(|&b| self.remap_meta_def(mid, pkg_id, b, def_remap))
                    .collect();
                HirGenericParam {
                    id,
                    name: g.name.clone(),
                    bounds,
                }
            })
            .collect()
    }

    fn remap_meta_ty(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        ty: &Ty,
        def_remap: &mut HashMap<DefId, DefId>,
        param_remap: &HashMap<TypeParamId, TypeParamId>,
        name_remap: &HashMap<String, TypeParamId>,
    ) -> Ty {
        match ty {
            Ty::Param { id, name } => {
                let mapped = param_remap
                    .get(id)
                    .or_else(|| name_remap.get(name))
                    .copied()
                    .unwrap_or(*id);
                Ty::Param {
                    id: mapped,
                    name: name.clone(),
                }
            }
            Ty::Opaque { def, args } => Ty::Opaque {
                def: self.remap_meta_def(mid, pkg_id, *def, def_remap),
                args: args
                    .iter()
                    .map(|a| self.remap_meta_ty(mid, pkg_id, a, def_remap, param_remap, name_remap))
                    .collect(),
            },
            Ty::Struct { def, args } => Ty::Struct {
                def: self.remap_meta_def(mid, pkg_id, *def, def_remap),
                args: args
                    .iter()
                    .map(|a| self.remap_meta_ty(mid, pkg_id, a, def_remap, param_remap, name_remap))
                    .collect(),
            },
            Ty::Class { def, args } => Ty::Class {
                def: self.remap_meta_def(mid, pkg_id, *def, def_remap),
                args: args
                    .iter()
                    .map(|a| self.remap_meta_ty(mid, pkg_id, a, def_remap, param_remap, name_remap))
                    .collect(),
            },
            Ty::Enum { def, args } => Ty::Enum {
                def: self.remap_meta_def(mid, pkg_id, *def, def_remap),
                args: args
                    .iter()
                    .map(|a| self.remap_meta_ty(mid, pkg_id, a, def_remap, param_remap, name_remap))
                    .collect(),
            },
            Ty::Array(inner) => Ty::Array(Box::new(self.remap_meta_ty(
                mid,
                pkg_id,
                inner,
                def_remap,
                param_remap,
                name_remap,
            ))),
            Ty::Dict(k, v) => Ty::Dict(
                Box::new(self.remap_meta_ty(mid, pkg_id, k, def_remap, param_remap, name_remap)),
                Box::new(self.remap_meta_ty(mid, pkg_id, v, def_remap, param_remap, name_remap)),
            ),
            Ty::Set(inner) => Ty::Set(Box::new(self.remap_meta_ty(
                mid,
                pkg_id,
                inner,
                def_remap,
                param_remap,
                name_remap,
            ))),
            Ty::Optional(inner) => Ty::Optional(Box::new(self.remap_meta_ty(
                mid,
                pkg_id,
                inner,
                def_remap,
                param_remap,
                name_remap,
            ))),
            Ty::Result { ok, err } => Ty::Result {
                ok: Box::new(self.remap_meta_ty(
                    mid,
                    pkg_id,
                    ok,
                    def_remap,
                    param_remap,
                    name_remap,
                )),
                err: Box::new(self.remap_meta_ty(
                    mid,
                    pkg_id,
                    err,
                    def_remap,
                    param_remap,
                    name_remap,
                )),
            },
            Ty::Tuple(fields) => Ty::Tuple(
                fields
                    .iter()
                    .map(|f| TupleFieldTy {
                        label: f.label.clone(),
                        ty: self.remap_meta_ty(
                            mid,
                            pkg_id,
                            &f.ty,
                            def_remap,
                            param_remap,
                            name_remap,
                        ),
                    })
                    .collect(),
            ),
            Ty::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => Ty::AssocProj {
                base: Box::new(self.remap_meta_ty(
                    mid,
                    pkg_id,
                    base,
                    def_remap,
                    param_remap,
                    name_remap,
                )),
                trait_def: self.remap_meta_def(mid, pkg_id, *trait_def, def_remap),
                assoc_name: assoc_name.clone(),
            },
            Ty::Fn {
                params,
                ret,
                is_send,
            } => Ty::Fn {
                params: params
                    .iter()
                    .map(|p| self.remap_meta_ty(mid, pkg_id, p, def_remap, param_remap, name_remap))
                    .collect(),
                ret: Box::new(self.remap_meta_ty(
                    mid,
                    pkg_id,
                    ret,
                    def_remap,
                    param_remap,
                    name_remap,
                )),
                is_send: *is_send,
            },
            Ty::Existential { traits, is_send } => Ty::Existential {
                traits: traits
                    .iter()
                    .map(|&t| self.remap_meta_def(mid, pkg_id, t, def_remap))
                    .collect(),
                is_send: *is_send,
            },
            other => other.clone(),
        }
    }

    fn remap_meta_where(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        preds: &[HirWherePredicate],
        def_remap: &mut HashMap<DefId, DefId>,
        param_remap: &HashMap<TypeParamId, TypeParamId>,
        name_remap: &HashMap<String, TypeParamId>,
    ) -> Vec<HirWherePredicate> {
        preds
            .iter()
            .map(|p| match p {
                HirWherePredicate::Bound { ty, trait_def } => HirWherePredicate::Bound {
                    ty: self.remap_meta_ty(mid, pkg_id, ty, def_remap, param_remap, name_remap),
                    trait_def: self.remap_meta_def(mid, pkg_id, *trait_def, def_remap),
                },
                HirWherePredicate::Equal { lhs, rhs } => HirWherePredicate::Equal {
                    lhs: self.remap_meta_ty(mid, pkg_id, lhs, def_remap, param_remap, name_remap),
                    rhs: self.remap_meta_ty(mid, pkg_id, rhs, def_remap, param_remap, name_remap),
                },
            })
            .collect()
    }

    fn remap_meta_const(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        cv: &ConstValue,
        def_remap: &mut HashMap<DefId, DefId>,
        param_remap: &HashMap<TypeParamId, TypeParamId>,
        name_remap: &HashMap<String, TypeParamId>,
    ) -> ConstValue {
        match cv {
            ConstValue::Tuple(items) => ConstValue::Tuple(
                items
                    .iter()
                    .map(|i| {
                        self.remap_meta_const(mid, pkg_id, i, def_remap, param_remap, name_remap)
                    })
                    .collect(),
            ),
            ConstValue::Array(items) => ConstValue::Array(
                items
                    .iter()
                    .map(|i| {
                        self.remap_meta_const(mid, pkg_id, i, def_remap, param_remap, name_remap)
                    })
                    .collect(),
            ),
            ConstValue::Dict(entries) => ConstValue::Dict(
                entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            self.remap_meta_const(
                                mid,
                                pkg_id,
                                k,
                                def_remap,
                                param_remap,
                                name_remap,
                            ),
                            self.remap_meta_const(
                                mid,
                                pkg_id,
                                v,
                                def_remap,
                                param_remap,
                                name_remap,
                            ),
                        )
                    })
                    .collect(),
            ),
            ConstValue::Struct { struct_def, parts } => {
                let struct_def = self.remap_meta_def(mid, pkg_id, *struct_def, def_remap);
                let parts =
                    self.remap_meta_parts(mid, pkg_id, parts, def_remap, param_remap, name_remap);
                ConstValue::Struct { struct_def, parts }
            }
            ConstValue::EnumUnit { enum_def, tag } => ConstValue::EnumUnit {
                enum_def: self.remap_meta_def(mid, pkg_id, *enum_def, def_remap),
                tag: *tag,
            },
            ConstValue::EnumCase {
                enum_def,
                tag,
                parts,
            } => {
                let enum_def = self.remap_meta_def(mid, pkg_id, *enum_def, def_remap);
                let parts =
                    self.remap_meta_parts(mid, pkg_id, parts, def_remap, param_remap, name_remap);
                ConstValue::EnumCase {
                    enum_def,
                    tag: *tag,
                    parts,
                }
            }
            ConstValue::ModuleService { state_ty } => ConstValue::ModuleService {
                state_ty: self.remap_meta_ty(
                    mid,
                    pkg_id,
                    state_ty,
                    def_remap,
                    param_remap,
                    name_remap,
                ),
            },
            ConstValue::OptionalSome(inner) => ConstValue::OptionalSome(Box::new(
                self.remap_meta_const(mid, pkg_id, inner, def_remap, param_remap, name_remap),
            )),
            other => other.clone(),
        }
    }

    fn remap_meta_parts(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        parts: &crate::hir::ConstParts,
        def_remap: &mut HashMap<DefId, DefId>,
        param_remap: &HashMap<TypeParamId, TypeParamId>,
        name_remap: &HashMap<String, TypeParamId>,
    ) -> crate::hir::ConstParts {
        let mut local_params = param_remap.clone();
        let params: Vec<TypeParamId> = parts
            .params
            .iter()
            .map(|&pid| {
                if let Some(&existing) = local_params.get(&pid) {
                    existing
                } else {
                    let fresh = self.alloc_type_param();
                    local_params.insert(pid, fresh);
                    fresh
                }
            })
            .collect();
        let values = parts
            .values
            .iter()
            .map(|(ty, val)| {
                (
                    self.remap_meta_ty(mid, pkg_id, ty, def_remap, &local_params, name_remap),
                    self.remap_meta_const(mid, pkg_id, val, def_remap, &local_params, name_remap),
                )
            })
            .collect();
        crate::hir::ConstParts { params, values }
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
        let mut def_remap: HashMap<DefId, DefId> = HashMap::new();

        // 1. Pre-allocate nominal type and trait DefIds so mutual references remap cleanly.
        for t in &meta.types {
            let def_id = if t.source_def_id.raw() < WellKnown::FIRST_USER_DEF {
                t.source_def_id
            } else {
                self.def_gen.next_id()
            };
            def_remap.insert(t.source_def_id, def_id);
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
        #[allow(clippy::type_complexity)]
        let mut owner_envs: HashMap<
            DefId,
            (
                Ty,
                DefId,
                HashMap<TypeParamId, TypeParamId>,
                HashMap<String, TypeParamId>,
            ),
        > = HashMap::new();

        let dummy_expr = || Expr {
            id: ast::NodeId::DUMMY,
            span: Span::DUMMY,
            kind: ast::ExprKind::Error,
        };

        for t in &meta.types {
            let def_id = type_defs[&t.name];
            let mut param_remap = HashMap::new();
            let mut name_remap = HashMap::new();
            let generics = self.remap_meta_generics(
                mid,
                pkg_id,
                &t.generics,
                &mut def_remap,
                &mut param_remap,
                &mut name_remap,
            );
            let where_predicates = self.remap_meta_where(
                mid,
                pkg_id,
                &t.where_predicates,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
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
                    ty: self.remap_meta_ty(
                        mid,
                        pkg_id,
                        &f.ty,
                        &mut def_remap,
                        &param_remap,
                        &name_remap,
                    ),
                    default_expr: None,
                    default_const: f.default_const.as_ref().map(|cv| {
                        self.remap_meta_const(
                            mid,
                            pkg_id,
                            cv,
                            &mut def_remap,
                            &param_remap,
                            &name_remap,
                        )
                    }),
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
                                .map(|p| {
                                    self.remap_meta_ty(
                                        mid,
                                        pkg_id,
                                        p,
                                        &mut def_remap,
                                        &param_remap,
                                        &name_remap,
                                    )
                                })
                                .collect(),
                            defaults: c
                                .defaults
                                .iter()
                                .map(|d| {
                                    d.as_ref().map(|cv| PayloadDefault {
                                        expr: dummy_expr(),
                                        value: Some(self.remap_meta_const(
                                            mid,
                                            pkg_id,
                                            cv,
                                            &mut def_remap,
                                            &param_remap,
                                            &name_remap,
                                        )),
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
                        self.remap_meta_ty(
                            mid,
                            pkg_id,
                            target,
                            &mut def_remap,
                            &param_remap,
                            &name_remap,
                        )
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
                owner_envs.insert(def_id, (self_ty, impl_id, param_remap, name_remap));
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
                let mut param_remap = HashMap::new();
                let mut name_remap = HashMap::new();
                let generics = self.remap_meta_generics(
                    mid,
                    pkg_id,
                    &m.generics,
                    &mut def_remap,
                    &mut param_remap,
                    &mut name_remap,
                );
                let where_predicates = self.remap_meta_where(
                    mid,
                    pkg_id,
                    &m.where_predicates,
                    &mut def_remap,
                    &param_remap,
                    &name_remap,
                );
                let params = m
                    .params
                    .iter()
                    .map(|p| ParamSig {
                        is_sending: p.is_sending,
                        is_variadic: p.is_variadic,
                        default_const: p
                            .default_const
                            .as_ref()
                            .map(|cv| {
                                self.remap_meta_const(
                                    mid,
                                    pkg_id,
                                    cv,
                                    &mut def_remap,
                                    &param_remap,
                                    &name_remap,
                                )
                            })
                            .or_else(|| p.has_default.then_some(ConstValue::Void)),
                        ..ParamSig::new(
                            p.ext_label.clone(),
                            p.int_name.clone(),
                            self.remap_meta_ty(
                                mid,
                                pkg_id,
                                &p.ty,
                                &mut def_remap,
                                &param_remap,
                                &name_remap,
                            ),
                            Span::DUMMY,
                        )
                    })
                    .collect();
                let ret_ty = self.remap_meta_ty(
                    mid,
                    pkg_id,
                    &m.ret_ty,
                    &mut def_remap,
                    &param_remap,
                    &name_remap,
                );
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

            let (owner_ty, impl_id, mut param_remap, mut name_remap) = owner_def
                .and_then(|odef| owner_envs.get(&odef).cloned())
                .map_or_else(
                    || (None, None, HashMap::new(), HashMap::new()),
                    |(ty, imp, pm, nm)| (Some(ty), Some(imp), pm, nm),
                );
            let generics = self.remap_meta_generics(
                mid,
                pkg_id,
                &ef.generics,
                &mut def_remap,
                &mut param_remap,
                &mut name_remap,
            );
            let where_predicates = self.remap_meta_where(
                mid,
                pkg_id,
                &ef.where_predicates,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
            let params = ef
                .params
                .iter()
                .map(|p| ParamSig {
                    is_sending: p.is_sending,
                    is_variadic: p.is_variadic,
                    default_const: p
                        .default_const
                        .as_ref()
                        .map(|cv| {
                            self.remap_meta_const(
                                mid,
                                pkg_id,
                                cv,
                                &mut def_remap,
                                &param_remap,
                                &name_remap,
                            )
                        })
                        .or_else(|| p.has_default.then_some(ConstValue::Void)),
                    ..ParamSig::new(
                        p.ext_label.clone(),
                        p.int_name.clone(),
                        self.remap_meta_ty(
                            mid,
                            pkg_id,
                            &p.ty,
                            &mut def_remap,
                            &param_remap,
                            &name_remap,
                        ),
                        Span::DUMMY,
                    )
                })
                .collect();
            let ret_ty = self.remap_meta_ty(
                mid,
                pkg_id,
                &ef.ret_ty,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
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
            let (owner, param_remap, name_remap) = if let Some(odef) = owner_def
                && let Some((_, impl_id, pm, nm)) = owner_envs.get(&odef)
            {
                (
                    Some(ConstantOwner {
                        nominal: odef,
                        impl_id: *impl_id,
                    }),
                    pm.clone(),
                    nm.clone(),
                )
            } else {
                (None, HashMap::new(), HashMap::new())
            };
            let ty = self.remap_meta_ty(
                mid,
                pkg_id,
                &c.ty,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
            let const_val = c.value.as_ref().map(|cv| {
                self.remap_meta_const(mid, pkg_id, cv, &mut def_remap, &param_remap, &name_remap)
            });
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
            let mut param_remap = HashMap::new();
            let mut name_remap = HashMap::new();
            if let Some(odef) = conf
                .target_ty
                .nominal_def()
                .map(|d| self.remap_meta_def(mid, pkg_id, d, &mut def_remap))
                && let Some((_, _, pm, nm)) = owner_envs.get(&odef)
            {
                param_remap.clone_from(pm);
                name_remap.clone_from(nm);
            }
            let generics = self.remap_meta_generics(
                mid,
                pkg_id,
                &conf.generics,
                &mut def_remap,
                &mut param_remap,
                &mut name_remap,
            );
            let target_ty = self.remap_meta_ty(
                mid,
                pkg_id,
                &conf.target_ty,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
            let where_predicates = self.remap_meta_where(
                mid,
                pkg_id,
                &conf.where_predicates,
                &mut def_remap,
                &param_remap,
                &name_remap,
            );
            let assoc_bindings = conf
                .assoc_bindings
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        self.remap_meta_ty(
                            mid,
                            pkg_id,
                            v,
                            &mut def_remap,
                            &param_remap,
                            &name_remap,
                        ),
                    )
                })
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
