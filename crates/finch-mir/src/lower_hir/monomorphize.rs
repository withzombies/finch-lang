//! Concrete monomorphization worklist, root discovery (`finch_main` / `@Test` harness),
//! synthesized trait method generation (`Encode`, `Decode`, `Debug`, `Equatable`, `Hashable`),
//! and `WitnessTableDef` emission for `any Trait` existentials.

use std::collections::HashMap;

use finch_abi::{TypeFlags, symbols};
use finch_diagnostics::Span;
use finch_sema::{DefId, FuncKind, HirFunction, Ty, TypeParamId, WellKnown};

use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, FuncId, LocalId, MirCallee, MirConst, MirType, Operand,
    Place, Rvalue, TraitId, WitnessTableId,
};

use super::LowerCtx;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG, unify_pattern};

type MirParamDef = (Option<String>, MirType, Span);

/// Unique monomorphization cache key for a compiled [`MirFunction`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MonoKey {
    /// Ordinary user function, inherent method, static method, init, trait impl method, or trait default.
    UserFunc {
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    },
    /// Computed property getter on a struct or class.
    ComputedProp { prop_def: DefId, owner_ty: Ty },
    /// Compiler-synthesized trait method (`: Encode`, `: Decode`, `: Debug`, `: Equatable`, `: Hashable`).
    SynthesizedTrait {
        trait_def: DefId,
        target_ty: Ty,
        method_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Closure-ABI adapter wrapping a direct function `(env_ptr, params...) -> ret`.
    FuncRefWrapper {
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    },
}

/// Pending monomorphization item in [`LowerCtx::worklist`].
#[derive(Debug, Clone)]
pub struct PendingMono {
    pub func_id: FuncId,
    pub key: MonoKey,
}

impl<'pkg> LowerCtx<'pkg> {
    /// Enqueues compilation roots:
    /// - `options.test_mode == true`: discovers all `@Test` functions and emits a `finch_main` test harness.
    /// - `options.test_mode == false`: compiles `main` as `finch_main` (if present), or all concrete root-module functions for library compilation.
    pub fn lower_roots(&mut self) {
        if self.options.test_mode {
            self.lower_test_harness();
            return;
        }

        // Find `main` in root module (or any user module).
        let main_def = self
            .package
            .modules
            .get(&self.package.root_module)
            .and_then(|m| {
                m.functions
                    .iter()
                    .find(|f| f.name == "main")
                    .map(|f| f.def_id)
            })
            .or_else(|| {
                self.package.modules.values().find_map(|m| {
                    m.functions
                        .iter()
                        .find(|f| f.name == "main")
                        .map(|f| f.def_id)
                })
            });

        if let Some(mdef) = main_def {
            let main_fid = self.request_function_with_symbol(
                mdef,
                None,
                Vec::new(),
                Some("finch_main".to_string()),
            );
            self.module.entry_fn = Some(main_fid);
        } else {
            // Library / unit-test package without `main`: monomorphize all concrete
            // (non-generic) functions and inherent/trait methods in user modules.
            let mut root_fns: Vec<(DefId, Option<Ty>)> = Vec::new();
            for hmod in self.package.modules.values() {
                for f in &hmod.functions {
                    if f.generics.is_empty() && f.body.is_some() {
                        root_fns.push((f.def_id, None));
                    }
                }
                for imp in &hmod.impls {
                    if imp.generics.is_empty() {
                        for m in &imp.methods {
                            if m.generics.is_empty() && m.body.is_some() {
                                root_fns.push((m.def_id, Some(imp.target_ty.clone())));
                            }
                        }
                    }
                }
            }
            for (def_id, owner_ty) in root_fns {
                let _ = self.request_function(def_id, owner_ty, Vec::new());
            }
        }
    }

    /// Generates a `finch_main` test harness executing every `@Test` function in the package,
    /// printing each test name and total pass count (`#expect(expr)` traps on failure).
    fn lower_test_harness(&mut self) {
        let mut test_fns: Vec<(DefId, String, Span)> = Vec::new();
        for hmod in self.package.modules.values() {
            for f in &hmod.functions {
                if f.is_test && f.generics.is_empty() {
                    test_fns.push((f.def_id, f.name.clone(), f.span));
                }
            }
        }
        test_fns.sort_by_key(|(def_id, _, _)| *def_id);

        let harness_id = self.reserve_func("finch_main", Vec::new(), MirType::Void, Span::DUMMY);
        self.module.entry_fn = Some(harness_id);

        let mut b = MirBuilder::new_function(
            harness_id,
            "finch_main",
            Vec::new(),
            MirType::Void,
            Span::DUMMY,
        );
        b.func_mut().is_cancellable = true;

        let passed_count = b.new_local(MirType::i64(), true, Some("passed".into()), Span::DUMMY);
        b.assign(
            passed_count,
            Rvalue::Use(Operand::const_i64(0)),
            Span::DUMMY,
        );

        for (def_id, name, span) in test_fns {
            let test_fid = self.request_function(def_id, None, Vec::new());
            let bb_after_print = b.new_block();
            let bb_after_test = b.new_block();
            let bb_cancel = b.new_block();

            // Print test name banner.
            let banner = b.new_temp(MirType::String, Some("test_name".into()), span);
            b.assign(
                banner,
                Rvalue::Use(Operand::const_str(format!("test {name} ..."))),
                span,
            );
            b.call(
                MirCallee::runtime(symbols::RT_PRINT_STR),
                vec![Operand::move_local(banner)],
                None,
                bb_after_print,
                None,
                None,
                false,
                span,
            );

            // Execute @Test function.
            b.switch_to_block(bb_after_print);
            b.call(
                MirCallee::Direct(test_fid),
                Vec::new(),
                None,
                bb_after_test,
                None,
                Some(bb_cancel),
                false,
                span,
            );

            b.switch_to_block(bb_cancel);
            b.propagate_cancel(span);

            // Increment passed count.
            b.switch_to_block(bb_after_test);
            let next_cnt = b.new_temp(MirType::i64(), None, span);
            b.assign(
                next_cnt,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(passed_count),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            b.assign(
                passed_count,
                Rvalue::Use(Operand::move_local(next_cnt)),
                span,
            );
        }

        // Print summary count.
        let bb_done = b.new_block();
        let summary_hdr = b.new_temp(MirType::String, None, Span::DUMMY);
        b.assign(
            summary_hdr,
            Rvalue::Use(Operand::const_str("tests passed:")),
            Span::DUMMY,
        );
        let bb_print_cnt = b.new_block();
        b.call(
            MirCallee::runtime(symbols::RT_PRINT_STR),
            vec![Operand::move_local(summary_hdr)],
            None,
            bb_print_cnt,
            None,
            None,
            false,
            Span::DUMMY,
        );

        b.switch_to_block(bb_print_cnt);
        b.call(
            MirCallee::runtime(symbols::RT_PRINT_I64),
            vec![Operand::move_local(passed_count)],
            None,
            bb_done,
            None,
            None,
            false,
            Span::DUMMY,
        );

        b.switch_to_block(bb_done);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_void()),
            Span::DUMMY,
        );
        b.ret(Span::DUMMY);

        self.module.functions[harness_id.index()] = b.finish();
    }

    /// Requests monomorphization of a user/trait/inherent function, returning its [`FuncId`].
    pub fn request_function(
        &mut self,
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    ) -> FuncId {
        self.request_function_with_symbol(def_id, owner_ty, type_args, None)
    }

    /// Requests monomorphization of a function with an optional explicit symbol name (e.g. `"finch_main"`).
    pub fn request_function_with_symbol(
        &mut self,
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
        explicit_symbol: Option<String>,
    ) -> FuncId {
        // Check if this is a compiler-synthesized trait method (`: Encode`, `: Decode`, `: Debug`, `: Equatable`, `: Hashable`).
        if let Some(hf) = self.functions.get(&def_id).copied()
            && hf.kind == FuncKind::SynthesizedTraitMethod
            && let (Some(tdef), Some(target)) = (
                hf.trait_def,
                owner_ty.clone().or_else(|| hf.owner_ty.clone()),
            )
        {
            return self.request_synthesized_trait_method(tdef, target, def_id, type_args);
        }

        let key = MonoKey::UserFunc {
            def_id,
            owner_ty: owner_ty.clone(),
            type_args: type_args.clone(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }

        let symbol = explicit_symbol.unwrap_or_else(|| {
            let base = self.package.def_name(def_id);
            let mut parts = vec![base];
            if let Some(ot) = &owner_ty {
                parts.push(self.mangle_ty(ot));
            }
            for ta in &type_args {
                parts.push(self.mangle_ty(ta));
            }
            let raw = parts.join("$");
            // Ensure unique symbol if overloaded by distinct label sequences.
            format!("{raw}$d{}", def_id.raw())
        });

        let (param_defs, ret_ty, span) =
            self.compute_mir_sig_for_user_fn(def_id, owner_ty.as_ref(), &type_args);
        let fid = self.reserve_func(symbol, param_defs, ret_ty, span);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// Requests monomorphization of a computed property getter.
    pub fn request_computed_prop(&mut self, prop_def: DefId, owner_ty: Ty) -> FuncId {
        let key = MonoKey::ComputedProp {
            prop_def,
            owner_ty: owner_ty.clone(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }
        let mowner = self.lower_ty(&owner_ty);
        let (name, ret_ty, span) =
            if let Some(&(prop, owner_def, is_class)) = self.computed_props.get(&prop_def) {
                let subst = self.build_owner_subst(owner_def, is_class, &owner_ty);
                let rty = self.resolve_ty(&prop.ty, &subst, Some(&owner_ty));
                let mrty = self.lower_ty(&rty);
                (prop.name.clone(), mrty, prop.span)
            } else {
                ("prop".to_string(), MirType::Void, Span::DUMMY)
            };
        let symbol = format!(
            "{}$get_{}$d{}",
            self.mangle_ty(&owner_ty),
            name,
            prop_def.raw()
        );
        let fid = self.reserve_func(
            symbol,
            vec![(Some("self".into()), mowner, span)],
            ret_ty,
            span,
        );
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// Requests monomorphization of a compiler-synthesized trait method (`Equatable`, `Hashable`, `Debug`, `Encode`, `Decode`).
    pub fn request_synthesized_trait_method(
        &mut self,
        trait_def: DefId,
        target_ty: Ty,
        method_def: DefId,
        type_args: Vec<Ty>,
    ) -> FuncId {
        let key = MonoKey::SynthesizedTrait {
            trait_def,
            target_ty: target_ty.clone(),
            method_def,
            type_args: type_args.clone(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }

        let mtarget = self.lower_ty(&target_ty);
        let tname = self.package.def_name(trait_def);
        let mname = self.package.def_name(method_def);
        let symbol = format!(
            "synth${}${}${}${}",
            self.mangle_ty(&target_ty),
            tname,
            mname,
            self.fresh_synthetic_id()
        );

        let (params, ret_ty) = match WellKnown::from_def_id(trait_def) {
            Some(WellKnown::Equatable) => (
                vec![
                    (Some("self".into()), mtarget.clone(), Span::DUMMY),
                    (Some("other".into()), mtarget, Span::DUMMY),
                ],
                MirType::Bool,
            ),
            Some(WellKnown::Hashable) => {
                let hasher_ty = self.lower_ty(&Ty::well_known_opaque(WellKnown::Hasher, vec![]));
                (
                    vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("hasher".into()), hasher_ty, Span::DUMMY),
                    ],
                    MirType::Void,
                )
            }
            Some(WellKnown::Debug) => (
                vec![(Some("self".into()), mtarget, Span::DUMMY)],
                MirType::String,
            ),
            Some(WellKnown::Encode) => {
                let enc_ty = type_args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::RawPtr);
                let res_eid = self.ensure_result_enum(
                    &Ty::Void,
                    &Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                );
                (
                    vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("encoder".into()), enc_ty, Span::DUMMY),
                    ],
                    MirType::Enum(res_eid),
                )
            }
            Some(WellKnown::Decode) => {
                let dec_ty = type_args
                    .first()
                    .map(|t| self.lower_ty(t))
                    .unwrap_or(MirType::RawPtr);
                let res_eid = self.ensure_result_enum(
                    &target_ty,
                    &Ty::well_known_enum(WellKnown::DecodeError, vec![]),
                );
                (
                    vec![(Some("decoder".into()), dec_ty, Span::DUMMY)],
                    MirType::Enum(res_eid),
                )
            }
            Some(WellKnown::Encoder) => {
                let enc_res_eid = self.ensure_result_enum(
                    &Ty::Void,
                    &Ty::well_known_enum(WellKnown::EncodeError, vec![]),
                );
                let params = match WellKnown::from_def_id(method_def) {
                    Some(WellKnown::EncoderBeginRecordMethod) => vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("name".into()), MirType::String, Span::DUMMY),
                    ],
                    Some(WellKnown::EncoderFieldMethod) => {
                        let val_mty = type_args
                            .first()
                            .map(|t| self.lower_ty(t))
                            .unwrap_or(MirType::Void);
                        vec![
                            (Some("self".into()), mtarget, Span::DUMMY),
                            (Some("name".into()), MirType::String, Span::DUMMY),
                            (Some("value".into()), val_mty, Span::DUMMY),
                        ]
                    }
                    Some(WellKnown::EncoderIntegerMethod) => vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("value".into()), MirType::i64(), Span::DUMMY),
                    ],
                    Some(WellKnown::EncoderStringMethod) => vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("value".into()), MirType::String, Span::DUMMY),
                    ],
                    Some(WellKnown::EncoderBooleanMethod) => vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("value".into()), MirType::Bool, Span::DUMMY),
                    ],
                    _ => vec![(Some("self".into()), mtarget, Span::DUMMY)],
                };
                (params, MirType::Enum(enc_res_eid))
            }
            Some(WellKnown::Decoder) => {
                let dec_err = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
                match WellKnown::from_def_id(method_def) {
                    Some(WellKnown::DecoderRecordMethod) => {
                        let rec_ty = Ty::well_known_opaque(WellKnown::RecordDecoder, vec![]);
                        let res_eid = self.ensure_result_enum(&rec_ty, &dec_err);
                        (
                            vec![
                                (Some("self".into()), mtarget, Span::DUMMY),
                                (Some("name".into()), MirType::String, Span::DUMMY),
                            ],
                            MirType::Enum(res_eid),
                        )
                    }
                    Some(WellKnown::DecoderIntegerMethod) => {
                        let res_eid = self.ensure_result_enum(&Ty::int(), &dec_err);
                        (
                            vec![(Some("self".into()), mtarget, Span::DUMMY)],
                            MirType::Enum(res_eid),
                        )
                    }
                    Some(WellKnown::DecoderStringMethod) => {
                        let res_eid = self.ensure_result_enum(&Ty::String, &dec_err);
                        (
                            vec![(Some("self".into()), mtarget, Span::DUMMY)],
                            MirType::Enum(res_eid),
                        )
                    }
                    Some(WellKnown::DecoderBooleanMethod) => {
                        let res_eid = self.ensure_result_enum(&Ty::Bool, &dec_err);
                        (
                            vec![(Some("self".into()), mtarget, Span::DUMMY)],
                            MirType::Enum(res_eid),
                        )
                    }
                    Some(WellKnown::DecoderOptionalMethod) => {
                        let inner = type_args.first().cloned().unwrap_or(Ty::Void);
                        let opt_ty = Ty::Optional(Box::new(inner));
                        let res_eid = self.ensure_result_enum(&opt_ty, &dec_err);
                        (
                            vec![(Some("self".into()), mtarget, Span::DUMMY)],
                            MirType::Enum(res_eid),
                        )
                    }
                    _ => (
                        vec![(Some("self".into()), mtarget, Span::DUMMY)],
                        MirType::Void,
                    ),
                }
            }
            Some(WellKnown::RecordDecoder) => {
                let dec_err = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
                let inner = type_args.first().cloned().unwrap_or(Ty::Void);
                let ok_ty = match WellKnown::from_def_id(method_def) {
                    Some(WellKnown::RecordDecoderRequiredMethod) => inner,
                    _ => Ty::well_known_enum(WellKnown::Field, vec![inner]),
                };
                let res_eid = self.ensure_result_enum(&ok_ty, &dec_err);
                (
                    vec![
                        (Some("self".into()), mtarget, Span::DUMMY),
                        (Some("name".into()), MirType::String, Span::DUMMY),
                    ],
                    MirType::Enum(res_eid),
                )
            }
            _ => (
                vec![(Some("self".into()), mtarget, Span::DUMMY)],
                MirType::Void,
            ),
        };

        let fid = self.reserve_func(symbol, params, ret_ty, Span::DUMMY);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// Requests a closure-ABI wrapper `(env: RawPtr, params...) -> ret` calling a direct function.
    pub fn request_func_ref_wrapper(
        &mut self,
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    ) -> FuncId {
        let key = MonoKey::FuncRefWrapper {
            def_id,
            owner_ty: owner_ty.clone(),
            type_args: type_args.clone(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }
        let target_fid = self.request_function(def_id, owner_ty.clone(), type_args.clone());
        let target_fn = self.module.functions[target_fid.index()].clone();
        let mut params = vec![(Some("_env".into()), MirType::RawPtr, target_fn.span)];
        for &p in &target_fn.params {
            let decl = &target_fn.locals[p.index()];
            params.push((decl.name.clone(), decl.ty.clone(), decl.span));
        }
        let symbol = format!("{}$fnref_wrap", target_fn.symbol);
        let fid = self.reserve_func(symbol, params, target_fn.return_ty.clone(), target_fn.span);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// Ensures a static [`WitnessTableDef`] for `(trait_def, concrete_ty)` used by `BoxExistential`.
    pub fn ensure_witness_table(&mut self, trait_def: DefId, concrete_ty: &Ty) -> WitnessTableId {
        let key = (trait_def, concrete_ty.clone());
        if let Some(&wt_id) = self.witness_cache.get(&key) {
            return wt_id;
        }

        let mconcrete = self.lower_ty(concrete_ty);
        let trait_methods: Vec<DefId> = self
            .traits
            .get(&trait_def)
            .map(|t| t.methods.iter().map(|m| m.def_id).collect())
            .unwrap_or_default();

        let conf = self.find_conformance(concrete_ty, trait_def);
        let mut method_fids = Vec::with_capacity(trait_methods.len());
        for req_mdef in trait_methods {
            let impl_mdef = conf
                .and_then(|c| {
                    let req_key = self.functions.get(&req_mdef).map(|f| &f.callable_key)?;
                    c.method_impls.get(req_key).copied()
                })
                .unwrap_or(req_mdef);
            let fid = self.request_function(impl_mdef, Some(concrete_ty.clone()), Vec::new());
            method_fids.push(fid);
        }

        let mut flags_bits = 0u32;
        if mconcrete.is_send(&self.module) {
            flags_bits |= TypeFlags::SHAREABLE.bits();
        }
        if mconcrete.can_cycle(&self.module) {
            flags_bits |= TypeFlags::CAN_CYCLE.bits();
        }
        if mconcrete.reaches_cycle(&self.module) {
            flags_bits |= TypeFlags::REACHES_CYCLE.bits();
        }
        let name = format!(
            "witness${}${}",
            self.mangle_ty(concrete_ty),
            self.package.def_name(trait_def)
        );
        let wt_id = self.module.add_witness_table(
            name,
            TraitId::new(trait_def.raw()),
            mconcrete,
            method_fids,
            TypeFlags::from_bits(flags_bits),
        );
        self.witness_cache.insert(key, wt_id);
        wt_id
    }

    /// Resolves a `GenericTrait` or `TraitConformance` call to its concrete implementation `FuncId`.
    pub fn resolve_trait_method_func(
        &mut self,
        trait_def: DefId,
        method_def: DefId,
        concrete_self: &Ty,
        type_args: &[Ty],
    ) -> Option<FuncId> {
        // Look up the conformance for `(concrete_self, trait_def)`.
        if let Some(conf) = self.find_conformance(concrete_self, trait_def) {
            let req_key = self.functions.get(&method_def).map(|f| &f.callable_key);
            let chosen_mdef = req_key
                .and_then(|k| conf.method_impls.get(k).copied())
                .or_else(|| {
                    let mname = self.package.def_name(method_def);
                    conf.method_impls
                        .iter()
                        .find(|(k, _)| k.base_name == mname)
                        .map(|(_, &d)| d)
                })
                .unwrap_or(method_def);

            if conf.is_synthesized {
                return Some(self.request_synthesized_trait_method(
                    trait_def,
                    concrete_self.clone(),
                    chosen_mdef,
                    type_args.to_vec(),
                ));
            }
            if self.functions.contains_key(&chosen_mdef) {
                return Some(self.request_function(
                    chosen_mdef,
                    Some(concrete_self.clone()),
                    type_args.to_vec(),
                ));
            }
        }

        // Built-in runtime `Encoder` / `Decoder` / `RecordDecoder` handles (`Json` / `Tiny`).
        if matches!(
            (WellKnown::from_def_id(trait_def), concrete_self),
            (
                Some(WellKnown::Encoder),
                Ty::Opaque { def, .. }
            ) if *def == WellKnown::Encoder.def_id()
        ) || matches!(
            (WellKnown::from_def_id(trait_def), concrete_self),
            (
                Some(WellKnown::Decoder),
                Ty::Opaque { def, .. }
            ) if *def == WellKnown::Decoder.def_id()
        ) || matches!(
            (WellKnown::from_def_id(trait_def), concrete_self),
            (
                Some(WellKnown::RecordDecoder),
                Ty::Opaque { def, .. }
            ) if *def == WellKnown::RecordDecoder.def_id()
        ) {
            return Some(self.request_synthesized_trait_method(
                trait_def,
                concrete_self.clone(),
                method_def,
                type_args.to_vec(),
            ));
        }

        // Built-in `Encode` / `Decode` for primitives, `Optional<T>`, `[T]`, and `[String: V]`.
        if matches!(
            WellKnown::from_def_id(trait_def),
            Some(WellKnown::Encode | WellKnown::Decode)
        ) && matches!(
            concrete_self,
            Ty::Int(_)
                | Ty::Bool
                | Ty::String
                | Ty::Float64
                | Ty::Optional(_)
                | Ty::Array(_)
                | Ty::Dict(_, _)
        ) {
            return Some(self.request_synthesized_trait_method(
                trait_def,
                concrete_self.clone(),
                method_def,
                type_args.to_vec(),
            ));
        }

        // Check synthesized / built-in fallback for primitive types on `Equatable`, `Debug`, `Display`, `Encode`, `Decode`, `Hashable`.
        if self.functions.contains_key(&method_def) {
            return Some(self.request_function(
                method_def,
                Some(concrete_self.clone()),
                type_args.to_vec(),
            ));
        }
        None
    }

    /// Drains the monomorphization worklist until all reachable functions are lowered.
    pub fn drain_worklist(&mut self) {
        while let Some(item) = self.worklist.pop_front() {
            match item.key {
                MonoKey::UserFunc {
                    def_id,
                    owner_ty,
                    type_args,
                } => {
                    self.lower_user_function(item.func_id, def_id, owner_ty, type_args);
                }
                MonoKey::ComputedProp { prop_def, owner_ty } => {
                    self.lower_computed_prop(item.func_id, prop_def, owner_ty);
                }
                MonoKey::SynthesizedTrait {
                    trait_def,
                    target_ty,
                    method_def,
                    type_args,
                } => {
                    self.lower_synthesized_trait_method(
                        item.func_id,
                        trait_def,
                        target_ty,
                        method_def,
                        type_args,
                    );
                }
                MonoKey::FuncRefWrapper {
                    def_id,
                    owner_ty,
                    type_args,
                } => {
                    self.lower_func_ref_wrapper(item.func_id, def_id, owner_ty, type_args);
                }
            }
        }
    }

    pub fn build_owner_subst(
        &self,
        owner_def: DefId,
        is_class: bool,
        owner_ty: &Ty,
    ) -> HashMap<TypeParamId, Ty> {
        let mut subst = HashMap::new();
        let type_args = match owner_ty {
            Ty::Struct { args, .. }
            | Ty::Class { args, .. }
            | Ty::Enum { args, .. }
            | Ty::Opaque { args, .. } => args.as_slice(),
            _ => &[],
        };
        if is_class {
            if let Some(c) = self.classes.get(&owner_def) {
                for (gp, a) in c.generics.iter().zip(type_args.iter()) {
                    subst.insert(gp.id, a.clone());
                }
            }
        } else if let Some(s) = self.structs.get(&owner_def) {
            for (gp, a) in s.generics.iter().zip(type_args.iter()) {
                subst.insert(gp.id, a.clone());
            }
        } else if let Some(e) = self.enums.get(&owner_def) {
            for (gp, a) in e.generics.iter().zip(type_args.iter()) {
                subst.insert(gp.id, a.clone());
            }
        }
        subst
    }

    /// Builds the full `TypeParamId -> Ty` substitution map for a `HirFunction`.
    pub fn build_fn_subst(
        &self,
        hf: &HirFunction,
        owner_ty: Option<&Ty>,
        type_args: &[Ty],
    ) -> HashMap<TypeParamId, Ty> {
        let mut subst = HashMap::new();

        // 1. Impl / trait / nominal owner generics from `owner_ty`.
        if let Some(ot) = owner_ty {
            if let Some(imp) = self.func_owner_impl.get(&hf.def_id) {
                unify_pattern(&imp.target_ty, ot, &mut subst);
            }
            if let Some(nom) = ot.nominal_def() {
                if let Some(s) = self.structs.get(&nom)
                    && let Ty::Struct { args, .. } = ot
                {
                    for (gp, a) in s.generics.iter().zip(args.iter()) {
                        subst.insert(gp.id, a.clone());
                    }
                }
                if let Some(c) = self.classes.get(&nom)
                    && let Ty::Class { args, .. } = ot
                {
                    for (gp, a) in c.generics.iter().zip(args.iter()) {
                        subst.insert(gp.id, a.clone());
                    }
                }
                if let Some(e) = self.enums.get(&nom)
                    && let Ty::Enum { args, .. } = ot
                {
                    for (gp, a) in e.generics.iter().zip(args.iter()) {
                        subst.insert(gp.id, a.clone());
                    }
                }
            }
        }

        // 2. Function's own generic parameters from `type_args`.
        for (gp, arg) in hf.generics.iter().zip(type_args.iter()) {
            subst.insert(gp.id, arg.clone());
        }

        subst
    }

    fn compute_mir_sig_for_user_fn(
        &mut self,
        def_id: DefId,
        owner_ty: Option<&Ty>,
        type_args: &[Ty],
    ) -> (Vec<MirParamDef>, MirType, Span) {
        let Some(hf) = self.functions.get(&def_id).copied() else {
            return (Vec::new(), MirType::Void, Span::DUMMY);
        };
        let eff_owner = owner_ty.cloned().or_else(|| hf.owner_ty.clone());
        let subst = self.build_fn_subst(hf, eff_owner.as_ref(), type_args);

        let mut param_defs = Vec::new();
        // Instance methods take `self` as `_1`, EXCEPT explicit `init` (which constructs `self` internally).
        if let Some(ot) = &eff_owner
            && !hf.is_static
            && hf.kind != FuncKind::Init
        {
            let mot = self.lower_ty(ot);
            param_defs.push((Some("self".into()), mot, hf.span));
        }
        for p in &hf.params {
            let pty = self.resolve_ty(&p.ty, &subst, eff_owner.as_ref());
            let mpty = self.lower_ty(&pty);
            param_defs.push((Some(p.int_name.clone()), mpty, p.span));
        }

        let rty = if hf.kind == FuncKind::Init {
            eff_owner.unwrap_or_else(|| self.resolve_ty(&hf.ret_ty, &subst, None))
        } else {
            self.resolve_ty(&hf.ret_ty, &subst, eff_owner.as_ref())
        };
        let mrty = self.lower_ty(&rty);
        (param_defs, mrty, hf.span)
    }

    fn lower_func_ref_wrapper(
        &mut self,
        wrap_fid: FuncId,
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    ) {
        let target_fid = self.request_function(def_id, owner_ty, type_args);
        let template = self.module.functions[wrap_fid.index()].clone();
        let span = template.span;
        let mut b = MirBuilder::new(template);
        b.func_mut().is_cancellable = true;

        // Forward `_2..` to `target_fid`.
        let forward_args: Vec<Operand> = b
            .func()
            .params
            .iter()
            .skip(1)
            .map(|&p| Operand::copy_local(p))
            .collect();
        let bb_ok = b.new_block();
        let bb_cancel = b.new_block();
        let dest = if b.func().return_ty.is_void() {
            None
        } else {
            Some(Place::local(LocalId::RETURN_PLACE))
        };
        b.call(
            MirCallee::Direct(target_fid),
            forward_args,
            dest,
            bb_ok,
            None,
            Some(bb_cancel),
            false,
            span,
        );

        b.switch_to_block(bb_ok);
        if b.func().return_ty.is_void() {
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::const_void()),
                span,
            );
        }
        b.ret(span);

        b.switch_to_block(bb_cancel);
        b.propagate_cancel(span);

        self.module.functions[wrap_fid.index()] = b.finish();
    }

    /// Generates MIR body for compiler-synthesized `: Equatable`, `: Hashable`, `: Debug`, `: Encode`, `: Decode`,
    /// and runtime `Encoder` / `Decoder` / `RecordDecoder` handle methods.
    fn lower_synthesized_trait_method(
        &mut self,
        func_id: FuncId,
        trait_def: DefId,
        target_ty: Ty,
        method_def: DefId,
        type_args: Vec<Ty>,
    ) {
        let template = self.module.functions[func_id.index()].clone();
        let span = template.span;
        let mut b = MirBuilder::new(template);
        b.func_mut().is_cancellable = true;

        match WellKnown::from_def_id(trait_def) {
            Some(WellKnown::Equatable) => {
                self.emit_synth_equatable(&mut b, &target_ty, span);
            }
            Some(WellKnown::Hashable) => {
                self.emit_synth_hashable(&mut b, &target_ty, span);
            }
            Some(WellKnown::Debug) => {
                self.emit_synth_debug(&mut b, &target_ty, span);
            }
            Some(WellKnown::Encode) => {
                let enc_ty = type_args.first().cloned().unwrap_or(Ty::Void);
                self.emit_synth_encode(&mut b, &target_ty, &enc_ty, span);
            }
            Some(WellKnown::Decode) => {
                let dec_ty = type_args.first().cloned().unwrap_or(Ty::Void);
                self.emit_synth_decode(&mut b, &target_ty, &dec_ty, span);
            }
            Some(WellKnown::Encoder) => {
                self.emit_rt_encoder_method(&mut b, method_def, &type_args, span);
            }
            Some(WellKnown::Decoder) => {
                self.emit_rt_decoder_method(&mut b, method_def, &type_args, span);
            }
            Some(WellKnown::RecordDecoder) => {
                self.emit_rt_record_decoder_method(&mut b, method_def, &type_args, span);
            }
            _ => {
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::const_void()),
                    span,
                );
                b.ret(span);
            }
        }

        self.module.functions[func_id.index()] = b.finish();
    }

    fn emit_synth_equatable(&mut self, b: &mut MirBuilder, target_ty: &Ty, span: Span) {
        let lhs_local = LocalId::new(1);
        let rhs_local = LocalId::new(2);

        let bb_false = b.new_block();
        let bb_true = b.new_block();

        match target_ty {
            Ty::Struct { def, args } => {
                let fields: Vec<(usize, Ty)> = if let Some(hs) = self.structs.get(def).copied() {
                    let subst = self.build_owner_subst(*def, false, target_ty);
                    hs.fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| (i, self.resolve_ty(&f.ty, &subst, Some(target_ty))))
                        .collect()
                } else {
                    Vec::new()
                };
                let _ = args;
                for (i, fty) in fields {
                    let bb_next = b.new_block();
                    let lf = Place::local(lhs_local).field(i);
                    let rf = Place::local(rhs_local).field(i);
                    let eq_tmp = self.emit_value_equals(b, lf, rf, &fty, span);
                    b.switch_int(
                        Operand::move_local(eq_tmp),
                        vec![(1, bb_next)],
                        bb_false,
                        span,
                    );
                    b.switch_to_block(bb_next);
                }
                b.goto(bb_true, span);
            }
            Ty::Enum { def, .. } => {
                let ltag = b.new_temp(MirType::i64(), None, span);
                let rtag = b.new_temp(MirType::i64(), None, span);
                b.assign(ltag, Rvalue::Discriminant(Place::local(lhs_local)), span);
                b.assign(rtag, Rvalue::Discriminant(Place::local(rhs_local)), span);
                let tag_eq = b.new_temp(MirType::Bool, None, span);
                b.assign(
                    tag_eq,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::copy_local(ltag),
                        rhs: Operand::move_local(rtag),
                    },
                    span,
                );
                let bb_payloads = b.new_block();
                b.switch_int(
                    Operand::move_local(tag_eq),
                    vec![(1, bb_payloads)],
                    bb_false,
                    span,
                );

                b.switch_to_block(bb_payloads);
                let cases: Vec<(u32, Vec<Ty>)> = if let Some(he) = self.enums.get(def).copied() {
                    let subst = self.build_owner_subst(*def, false, target_ty);
                    he.cases
                        .iter()
                        .map(|c| {
                            let pts = c
                                .payload
                                .iter()
                                .map(|p| self.resolve_ty(p, &subst, Some(target_ty)))
                                .collect();
                            (c.tag, pts)
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                if cases.is_empty() {
                    b.goto(bb_true, span);
                } else {
                    let mut targets = Vec::new();
                    let mut case_blocks = Vec::new();
                    for (tag, pts) in cases {
                        let cb = b.new_block();
                        targets.push((i128::from(tag), cb));
                        case_blocks.push((cb, tag, pts));
                    }
                    b.switch_int(Operand::move_local(ltag), targets, bb_false, span);

                    for (cb, tag, pts) in case_blocks {
                        b.switch_to_block(cb);
                        for (fi, pty) in pts.iter().enumerate() {
                            let bb_next = b.new_block();
                            let lp = Place::local(lhs_local).variant_payload(tag, fi);
                            let rp = Place::local(rhs_local).variant_payload(tag, fi);
                            let eq_tmp = self.emit_value_equals(b, lp, rp, pty, span);
                            b.switch_int(
                                Operand::move_local(eq_tmp),
                                vec![(1, bb_next)],
                                bb_false,
                                span,
                            );
                            b.switch_to_block(bb_next);
                        }
                        b.goto(bb_true, span);
                    }
                }
            }
            _ => {
                b.goto(bb_true, span);
            }
        }

        b.switch_to_block(bb_true);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_bool(true)),
            span,
        );
        b.ret(span);

        b.switch_to_block(bb_false);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_bool(false)),
            span,
        );
        b.ret(span);
    }

    /// Emits equality check between two places of semantic type `ty`, returning a `Bool` temp local.
    pub fn emit_value_equals(
        &mut self,
        b: &mut MirBuilder,
        lhs: Place,
        rhs: Place,
        ty: &Ty,
        span: Span,
    ) -> LocalId {
        let out = b.new_temp(MirType::Bool, Some("eq".into()), span);
        match ty {
            Ty::Void => {
                b.assign(out, Rvalue::Use(Operand::const_bool(true)), span);
            }
            Ty::Bool | Ty::Int(_) | Ty::Float64 => {
                b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::Copy(lhs),
                        rhs: Operand::Copy(rhs),
                    },
                    span,
                );
            }
            Ty::String => {
                let bb_after = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_STRING_EQ),
                    vec![Operand::Copy(lhs), Operand::Copy(rhs)],
                    Some(Place::local(out)),
                    bb_after,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_after);
            }
            _ => {
                if let Some(eq_fid) = self.resolve_trait_method_func(
                    WellKnown::Equatable.def_id(),
                    WellKnown::EquatableEqualsMethod.def_id(),
                    ty,
                    &[],
                ) {
                    let bb_after = b.new_block();
                    let bb_cancel = b.new_block();
                    b.call(
                        MirCallee::Direct(eq_fid),
                        vec![Operand::Copy(lhs), Operand::Copy(rhs)],
                        Some(Place::local(out)),
                        bb_after,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_cancel);
                    b.propagate_cancel(span);
                    b.switch_to_block(bb_after);
                } else if let Ty::Optional(inner) = ty {
                    let ltag = b.new_temp(MirType::i64(), None, span);
                    let rtag = b.new_temp(MirType::i64(), None, span);
                    b.assign(ltag, Rvalue::Discriminant(lhs.clone()), span);
                    b.assign(rtag, Rvalue::Discriminant(rhs.clone()), span);
                    let tag_eq = b.new_temp(MirType::Bool, None, span);
                    b.assign(
                        tag_eq,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(ltag),
                            rhs: Operand::move_local(rtag),
                        },
                        span,
                    );
                    let bb_same = b.new_block();
                    let bb_some = b.new_block();
                    let bb_true = b.new_block();
                    let bb_false = b.new_block();
                    let bb_join = b.new_block();
                    b.switch_int(
                        Operand::move_local(tag_eq),
                        vec![(1, bb_same)],
                        bb_false,
                        span,
                    );
                    b.switch_to_block(bb_same);
                    b.switch_int(
                        Operand::move_local(ltag),
                        vec![(i128::from(OPT_SOME_TAG), bb_some)],
                        bb_true,
                        span,
                    );
                    b.switch_to_block(bb_some);
                    let inner_eq = self.emit_value_equals(
                        b,
                        lhs.variant_payload(OPT_SOME_TAG, 0),
                        rhs.variant_payload(OPT_SOME_TAG, 0),
                        inner,
                        span,
                    );
                    b.assign(out, Rvalue::Use(Operand::move_local(inner_eq)), span);
                    b.goto(bb_join, span);

                    b.switch_to_block(bb_true);
                    b.assign(out, Rvalue::Use(Operand::const_bool(true)), span);
                    b.goto(bb_join, span);

                    b.switch_to_block(bb_false);
                    b.assign(out, Rvalue::Use(Operand::const_bool(false)), span);
                    b.goto(bb_join, span);

                    b.switch_to_block(bb_join);
                } else {
                    b.assign(out, Rvalue::Use(Operand::const_bool(true)), span);
                }
            }
        }
        out
    }

    /// Mixes a `UInt64` word into `hasher` (1-field `Hasher { var state: UInt64 }`) using FNV-1a.
    pub fn emit_hasher_mix_u64(
        &mut self,
        b: &mut MirBuilder,
        hasher_local: LocalId,
        word: Operand,
        span: Span,
    ) {
        let cur = b.new_temp(MirType::u64(), None, span);
        b.assign(
            cur,
            Rvalue::Use(Operand::Copy(Place::local(hasher_local).class_field(0))),
            span,
        );
        let xored = b.new_temp(MirType::u64(), None, span);
        b.assign(
            xored,
            Rvalue::BinaryOp {
                op: BinaryOp::BitXor,
                lhs: Operand::move_local(cur),
                rhs: word,
            },
            span,
        );
        let prime = Operand::Const(MirConst::Int {
            value: 0x0000_0100_0000_01b3,
            bits: 64,
            signed: false,
        });
        let next = b.new_temp(MirType::u64(), None, span);
        b.assign(
            next,
            Rvalue::BinaryOp {
                op: BinaryOp::WrapMul,
                lhs: Operand::move_local(xored),
                rhs: prime,
            },
            span,
        );
        b.assign(
            Place::local(hasher_local).class_field(0),
            Rvalue::Use(Operand::move_local(next)),
            span,
        );
    }

    /// Mixes a value of concrete type `val_ty` into `hasher_local`.
    pub fn emit_hash_value(
        &mut self,
        b: &mut MirBuilder,
        hasher_local: LocalId,
        val: Operand,
        val_ty: &Ty,
        span: Span,
    ) {
        match val_ty {
            Ty::Void | Ty::Never => {}
            Ty::Bool => {
                let w = b.new_temp(MirType::u64(), None, span);
                let bt = b.new_temp(MirType::Bool, None, span);
                b.assign(bt, Rvalue::Use(val), span);
                let bb_t = b.new_block();
                let bb_f = b.new_block();
                let bb_j = b.new_block();
                b.switch_int(Operand::move_local(bt), vec![(1, bb_t)], bb_f, span);
                b.switch_to_block(bb_t);
                b.assign(
                    w,
                    Rvalue::Use(Operand::Const(MirConst::Int {
                        value: 1,
                        bits: 64,
                        signed: false,
                    })),
                    span,
                );
                b.goto(bb_j, span);
                b.switch_to_block(bb_f);
                b.assign(
                    w,
                    Rvalue::Use(Operand::Const(MirConst::Int {
                        value: 0,
                        bits: 64,
                        signed: false,
                    })),
                    span,
                );
                b.goto(bb_j, span);
                b.switch_to_block(bb_j);
                self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(w), span);
            }
            Ty::Int(_) => {
                let w = b.new_temp(MirType::u64(), None, span);
                b.assign(
                    w,
                    Rvalue::UnaryOp {
                        op: crate::ir::UnaryOp::IntCast {
                            to_bits: 64,
                            to_signed: false,
                        },
                        operand: val,
                    },
                    span,
                );
                self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(w), span);
            }
            Ty::Float64 => {
                let w = b.new_temp(MirType::u64(), None, span);
                b.assign(
                    w,
                    Rvalue::UnaryOp {
                        op: crate::ir::UnaryOp::FloatToBits,
                        operand: val,
                    },
                    span,
                );
                self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(w), span);
            }
            Ty::String => {
                let h = b.new_temp(MirType::u64(), None, span);
                let bb_next = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_STRING_HASH),
                    vec![
                        val,
                        Operand::Const(MirConst::Int {
                            value: 0x0706_0504_0302_0100,
                            bits: 64,
                            signed: false,
                        }),
                        Operand::Const(MirConst::Int {
                            value: 0x0f0e_0d0c_0b0a_0908,
                            bits: 64,
                            signed: false,
                        }),
                    ],
                    Some(Place::local(h)),
                    bb_next,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_next);
                self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(h), span);
            }
            Ty::Tuple(fields) => {
                let mty = self.lower_ty(val_ty);
                let tmp = b.new_temp(mty, None, span);
                b.assign(tmp, Rvalue::Use(val), span);
                for (i, f) in fields.iter().enumerate() {
                    self.emit_hash_value(
                        b,
                        hasher_local,
                        Operand::Copy(Place::local(tmp).field(i)),
                        &f.ty,
                        span,
                    );
                }
            }
            Ty::Array(elem_ty) => {
                let mty = self.lower_ty(val_ty);
                let arr_tmp = b.new_temp(mty, None, span);
                b.assign(arr_tmp, Rvalue::Use(val), span);
                let len = b.new_temp(MirType::i64(), None, span);
                let bb_len = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_ARRAY_LEN),
                    vec![Operand::copy_local(arr_tmp)],
                    Some(Place::local(len)),
                    bb_len,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_len);
                let len_u = b.new_temp(MirType::u64(), None, span);
                b.assign(
                    len_u,
                    Rvalue::UnaryOp {
                        op: crate::ir::UnaryOp::IntCast {
                            to_bits: 64,
                            to_signed: false,
                        },
                        operand: Operand::copy_local(len),
                    },
                    span,
                );
                self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(len_u), span);
                let idx = b.new_local(MirType::i64(), true, None, span);
                b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);
                let bb_hdr = b.new_block();
                let bb_body = b.new_block();
                let bb_done = b.new_block();
                b.goto(bb_hdr, span);
                b.switch_to_block(bb_hdr);
                let cond = b.new_temp(MirType::Bool, None, span);
                b.assign(
                    cond,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(idx),
                        rhs: Operand::copy_local(len),
                    },
                    span,
                );
                b.switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);
                b.switch_to_block(bb_body);
                self.emit_hash_value(
                    b,
                    hasher_local,
                    Operand::Copy(Place::local(arr_tmp).index(idx)),
                    elem_ty,
                    span,
                );
                let next_i = b.new_temp(MirType::i64(), None, span);
                b.assign(
                    next_i,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapAdd,
                        lhs: Operand::copy_local(idx),
                        rhs: Operand::const_i64(1),
                    },
                    span,
                );
                b.assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
                b.goto(bb_hdr, span);
                b.switch_to_block(bb_done);
            }
            Ty::Optional(inner_ty) => {
                let mty = self.lower_ty(val_ty);
                let tmp = b.new_temp(mty, None, span);
                b.assign(tmp, Rvalue::Use(val), span);
                let discr = b.new_temp(MirType::i64(), None, span);
                b.assign(discr, Rvalue::Discriminant(Place::local(tmp)), span);
                let bb_some = b.new_block();
                let bb_none = b.new_block();
                let bb_done = b.new_block();
                b.switch_int(
                    Operand::move_local(discr),
                    vec![(i128::from(super::types::OPT_SOME_TAG), bb_some)],
                    bb_none,
                    span,
                );
                b.switch_to_block(bb_some);
                self.emit_hasher_mix_u64(
                    b,
                    hasher_local,
                    Operand::Const(MirConst::Int {
                        value: 1,
                        bits: 64,
                        signed: false,
                    }),
                    span,
                );
                self.emit_hash_value(
                    b,
                    hasher_local,
                    Operand::Copy(Place::local(tmp).variant_payload(super::types::OPT_SOME_TAG, 0)),
                    inner_ty,
                    span,
                );
                b.goto(bb_done, span);
                b.switch_to_block(bb_none);
                self.emit_hasher_mix_u64(
                    b,
                    hasher_local,
                    Operand::Const(MirConst::Int {
                        value: 0,
                        bits: 64,
                        signed: false,
                    }),
                    span,
                );
                b.goto(bb_done, span);
                b.switch_to_block(bb_done);
            }
            _ => {
                if let Some(hfid) = self.resolve_trait_method_func(
                    WellKnown::Hashable.def_id(),
                    WellKnown::HashableHashMethod.def_id(),
                    val_ty,
                    &[],
                ) {
                    let bb_next = b.new_block();
                    let bb_cancel = b.new_block();
                    b.call(
                        MirCallee::Direct(hfid),
                        vec![val, Operand::copy_local(hasher_local)],
                        None,
                        bb_next,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_cancel);
                    b.propagate_cancel(span);
                    b.switch_to_block(bb_next);
                }
            }
        }
    }

    fn emit_synth_hashable(&mut self, b: &mut MirBuilder, target_ty: &Ty, span: Span) {
        let self_local = LocalId::new(1);
        let hasher_local = LocalId::new(2);
        match target_ty {
            Ty::Struct { def, .. } => {
                let fields: Vec<(usize, Ty)> = if let Some(hs) = self.structs.get(def).copied() {
                    let subst = self.build_owner_subst(*def, false, target_ty);
                    hs.fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| (i, self.resolve_ty(&f.ty, &subst, Some(target_ty))))
                        .collect()
                } else {
                    Vec::new()
                };
                for (i, fty) in fields {
                    self.emit_hash_value(
                        b,
                        hasher_local,
                        Operand::Copy(Place::local(self_local).field(i)),
                        &fty,
                        span,
                    );
                }
            }
            Ty::Enum { def, .. } => {
                let variants: Vec<(u32, Vec<Ty>)> = if let Some(he) = self.enums.get(def).copied() {
                    let mut subst = HashMap::new();
                    if let Ty::Enum { args, .. } = target_ty {
                        for (gp, a) in he.generics.iter().zip(args.iter()) {
                            subst.insert(gp.id, a.clone());
                        }
                    }
                    he.cases
                        .iter()
                        .map(|v| {
                            let ptys = v
                                .payload
                                .iter()
                                .map(|pt| self.resolve_ty(pt, &subst, Some(target_ty)))
                                .collect();
                            (v.tag, ptys)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let discr = b.new_temp(MirType::i64(), None, span);
                b.assign(discr, Rvalue::Discriminant(Place::local(self_local)), span);
                let bb_done = b.new_block();
                let mut targets = Vec::with_capacity(variants.len());
                let mut arm_blocks = Vec::with_capacity(variants.len());
                for (tag, _) in &variants {
                    let bb = b.new_block();
                    targets.push((i128::from(*tag), bb));
                    arm_blocks.push(bb);
                }
                b.switch_int(Operand::move_local(discr), targets, bb_done, span);
                for ((tag, ptys), bb) in variants.into_iter().zip(arm_blocks) {
                    b.switch_to_block(bb);
                    self.emit_hasher_mix_u64(
                        b,
                        hasher_local,
                        Operand::Const(MirConst::Int {
                            value: i128::from(tag),
                            bits: 64,
                            signed: false,
                        }),
                        span,
                    );
                    for (fi, pty) in ptys.iter().enumerate() {
                        self.emit_hash_value(
                            b,
                            hasher_local,
                            Operand::Copy(Place::local(self_local).variant_payload(tag, fi)),
                            pty,
                            span,
                        );
                    }
                    b.goto(bb_done, span);
                }
                b.switch_to_block(bb_done);
            }
            _ => {}
        }
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_void()),
            span,
        );
        b.ret(span);
    }

    fn emit_synth_debug(&mut self, b: &mut MirBuilder, target_ty: &Ty, span: Span) {
        let self_local = LocalId::new(1);
        let acc = b.new_local(MirType::String, true, Some("dbg".into()), span);

        match target_ty {
            Ty::Struct { def, .. } => {
                let sname = self.package.def_name(*def);
                b.assign(
                    acc,
                    Rvalue::Use(Operand::const_str(format!("{sname}("))),
                    span,
                );
                let fields: Vec<(usize, String, Ty)> =
                    if let Some(hs) = self.structs.get(def).copied() {
                        let subst = self.build_owner_subst(*def, false, target_ty);
                        hs.fields
                            .iter()
                            .enumerate()
                            .map(|(i, f)| {
                                (
                                    i,
                                    f.name.clone(),
                                    self.resolve_ty(&f.ty, &subst, Some(target_ty)),
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                for (idx, (fi, fname, fty)) in fields.iter().enumerate() {
                    let prefix = if idx == 0 {
                        format!("{fname}: ")
                    } else {
                        format!(", {fname}: ")
                    };
                    self.append_str_const(b, acc, prefix, span);
                    let fstr = self.emit_to_string(
                        b,
                        Operand::Copy(Place::local(self_local).field(*fi)),
                        fty,
                        span,
                    );
                    self.append_str_local(b, acc, fstr, span);
                }
                self.append_str_const(b, acc, ")".to_string(), span);
            }
            Ty::Enum { def, .. } => {
                let ename = self.package.def_name(*def);
                let tag = b.new_temp(MirType::i64(), None, span);
                b.assign(tag, Rvalue::Discriminant(Place::local(self_local)), span);
                let cases: Vec<(u32, String, Vec<Ty>)> =
                    if let Some(he) = self.enums.get(def).copied() {
                        let subst = self.build_owner_subst(*def, false, target_ty);
                        he.cases
                            .iter()
                            .map(|c| {
                                let pts = c
                                    .payload
                                    .iter()
                                    .map(|p| self.resolve_ty(p, &subst, Some(target_ty)))
                                    .collect();
                                (c.tag, c.name.clone(), pts)
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                if cases.is_empty() {
                    b.assign(acc, Rvalue::Use(Operand::const_str(ename)), span);
                } else {
                    let bb_join = b.new_block();
                    let bb_other = b.new_block();
                    let mut targets = Vec::new();
                    let mut blocks = Vec::new();
                    for (ctag, cname, pts) in cases {
                        let cb = b.new_block();
                        targets.push((i128::from(ctag), cb));
                        blocks.push((cb, ctag, cname, pts));
                    }
                    b.switch_int(Operand::move_local(tag), targets, bb_other, span);

                    b.switch_to_block(bb_other);
                    b.assign(acc, Rvalue::Use(Operand::const_str(ename.clone())), span);
                    b.goto(bb_join, span);

                    for (cb, ctag, cname, pts) in blocks {
                        b.switch_to_block(cb);
                        if pts.is_empty() {
                            b.assign(
                                acc,
                                Rvalue::Use(Operand::const_str(format!("{ename}.{cname}"))),
                                span,
                            );
                        } else {
                            b.assign(
                                acc,
                                Rvalue::Use(Operand::const_str(format!("{ename}.{cname}("))),
                                span,
                            );
                            for (pi, pty) in pts.iter().enumerate() {
                                if pi > 0 {
                                    self.append_str_const(b, acc, ", ".to_string(), span);
                                }
                                let pstr = self.emit_to_string(
                                    b,
                                    Operand::Copy(
                                        Place::local(self_local).variant_payload(ctag, pi),
                                    ),
                                    pty,
                                    span,
                                );
                                self.append_str_local(b, acc, pstr, span);
                            }
                            self.append_str_const(b, acc, ")".to_string(), span);
                        }
                        b.goto(bb_join, span);
                    }
                    b.switch_to_block(bb_join);
                }
            }
            _ => {
                b.assign(
                    acc,
                    Rvalue::Use(Operand::const_str(self.package.display_ty(target_ty))),
                    span,
                );
            }
        }

        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(acc)),
            span,
        );
        b.ret(span);
    }

    fn emit_synth_encode(&mut self, b: &mut MirBuilder, target_ty: &Ty, enc_ty: &Ty, span: Span) {
        let self_local = LocalId::new(1);
        let enc_local = LocalId::new(2);
        let res_eid = self.ensure_result_enum(
            &Ty::Void,
            &Ty::well_known_enum(WellKnown::EncodeError, vec![]),
        );

        // Primitives: Int, String, Bool
        let prim_method = match target_ty {
            Ty::Int(_) => Some(WellKnown::EncoderIntegerMethod.def_id()),
            Ty::String => Some(WellKnown::EncoderStringMethod.def_id()),
            Ty::Bool => Some(WellKnown::EncoderBooleanMethod.def_id()),
            _ => None,
        };
        if let Some(mdef) = prim_method
            && let Some(mfid) =
                self.resolve_trait_method_func(WellKnown::Encoder.def_id(), mdef, enc_ty, &[])
        {
            let bb_after = b.new_block();
            let bb_cancel = b.new_block();
            b.call(
                MirCallee::Direct(mfid),
                vec![
                    Operand::copy_local(enc_local),
                    Operand::copy_local(self_local),
                ],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_after,
                None,
                Some(bb_cancel),
                false,
                span,
            );
            b.switch_to_block(bb_cancel);
            b.propagate_cancel(span);
            b.switch_to_block(bb_after);
            b.ret(span);
            return;
        }

        let is_rt_enc = matches!(
            enc_ty,
            Ty::Opaque { def, .. } if *def == WellKnown::Encoder.def_id()
        );

        // `Float64` on the runtime JSON/Tiny encoder.
        if *target_ty == Ty::Float64 && is_rt_enc {
            let bb_ok = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_float"),
                vec![
                    Operand::copy_local(enc_local),
                    Operand::copy_local(self_local),
                ],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_ok,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_ok);
            b.ret(span);
            return;
        }

        // `[T]` on the runtime JSON/Tiny encoder.
        if let Ty::Array(elem_ty) = target_ty
            && is_rt_enc
        {
            let begin_res = b.new_temp(MirType::Enum(res_eid), None, span);
            let bb_after_begin = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_begin_list"),
                vec![Operand::copy_local(enc_local)],
                Some(Place::local(begin_res)),
                bb_after_begin,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_begin);
            self.check_res_or_return_err(b, begin_res, res_eid, span);

            let len = b.new_temp(MirType::i64(), Some("list_len".into()), span);
            let bb_after_len = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_ARRAY_LEN),
                vec![Operand::copy_local(self_local)],
                Some(Place::local(len)),
                bb_after_len,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_len);

            let idx = b.new_local(MirType::i64(), true, Some("idx".into()), span);
            b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);
            let bb_hdr = b.new_block();
            let bb_body = b.new_block();
            let bb_end = b.new_block();
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_hdr);
            let has_next = b.new_temp(MirType::Bool, None, span);
            b.assign(
                has_next,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::copy_local(len),
                },
                span,
            );
            b.switch_int(
                Operand::move_local(has_next),
                vec![(1, bb_body)],
                bb_end,
                span,
            );

            b.switch_to_block(bb_body);
            let bb_after_sep = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_list_elem"),
                vec![Operand::copy_local(enc_local)],
                None,
                bb_after_sep,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_sep);

            let elem_mty = self.lower_ty(elem_ty);
            let elem_val = b.new_temp(elem_mty, None, span);
            b.assign(
                elem_val,
                Rvalue::Use(Operand::Copy(Place::local(self_local).index(idx))),
                span,
            );
            if let Some(elem_enc_fid) = self.resolve_trait_method_func(
                WellKnown::Encode.def_id(),
                WellKnown::EncodeMethod.def_id(),
                elem_ty,
                std::slice::from_ref(enc_ty),
            ) {
                let elem_res = b.new_temp(MirType::Enum(res_eid), None, span);
                let bb_after_elem = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(elem_enc_fid),
                    vec![
                        Operand::move_local(elem_val),
                        Operand::copy_local(enc_local),
                    ],
                    Some(Place::local(elem_res)),
                    bb_after_elem,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after_elem);
                self.check_res_or_return_err(b, elem_res, res_eid, span);
            }
            let next_idx = b.new_temp(MirType::i64(), None, span);
            b.assign(
                next_idx,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            b.assign(idx, Rvalue::Use(Operand::move_local(next_idx)), span);
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_end);
            let bb_ok = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_end_list"),
                vec![Operand::copy_local(enc_local)],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_ok,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_ok);
            b.ret(span);
            return;
        }

        // `[String: V]` on the runtime JSON/Tiny encoder.
        if let Ty::Dict(k_ty, v_ty) = target_ty
            && **k_ty == Ty::String
            && is_rt_enc
        {
            let map_name = b.new_temp(MirType::String, None, span);
            b.assign(map_name, Rvalue::Use(Operand::const_str("Map")), span);
            let begin_res = b.new_temp(MirType::Enum(res_eid), None, span);
            let bb_after_begin = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_begin_record"),
                vec![
                    Operand::copy_local(enc_local),
                    Operand::move_local(map_name),
                ],
                Some(Place::local(begin_res)),
                bb_after_begin,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_begin);
            self.check_res_or_return_err(b, begin_res, res_eid, span);

            let v_mty = self.lower_ty(v_ty);
            let keys = b.new_temp(MirType::array(MirType::String), Some("mkeys".into()), span);
            let bb_after_keys = b.new_block();
            b.call(
                MirCallee::runtime("rt_dict_keys_array"),
                vec![Operand::copy_local(self_local)],
                Some(Place::local(keys)),
                bb_after_keys,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_keys);

            let vals = b.new_temp(MirType::array(v_mty.clone()), Some("mvals".into()), span);
            let bb_after_vals = b.new_block();
            b.call(
                MirCallee::runtime("rt_dict_values_array"),
                vec![Operand::copy_local(self_local)],
                Some(Place::local(vals)),
                bb_after_vals,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_vals);

            let len = b.new_temp(MirType::i64(), Some("map_len".into()), span);
            let bb_after_len = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_ARRAY_LEN),
                vec![Operand::copy_local(keys)],
                Some(Place::local(len)),
                bb_after_len,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_len);

            let idx = b.new_local(MirType::i64(), true, Some("idx".into()), span);
            b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);
            let bb_hdr = b.new_block();
            let bb_body = b.new_block();
            let bb_end = b.new_block();
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_hdr);
            let has_next = b.new_temp(MirType::Bool, None, span);
            b.assign(
                has_next,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::copy_local(len),
                },
                span,
            );
            b.switch_int(
                Operand::move_local(has_next),
                vec![(1, bb_body)],
                bb_end,
                span,
            );

            b.switch_to_block(bb_body);
            let k_val = b.new_temp(MirType::String, None, span);
            b.assign(
                k_val,
                Rvalue::Use(Operand::Copy(Place::local(keys).index(idx))),
                span,
            );
            let key_res = b.new_temp(MirType::Enum(res_eid), None, span);
            let bb_after_key = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_field_key"),
                vec![Operand::copy_local(enc_local), Operand::move_local(k_val)],
                Some(Place::local(key_res)),
                bb_after_key,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_key);
            self.check_res_or_return_err(b, key_res, res_eid, span);

            let v_val = b.new_temp(v_mty, None, span);
            b.assign(
                v_val,
                Rvalue::Use(Operand::Copy(Place::local(vals).index(idx))),
                span,
            );
            if let Some(v_enc_fid) = self.resolve_trait_method_func(
                WellKnown::Encode.def_id(),
                WellKnown::EncodeMethod.def_id(),
                v_ty,
                std::slice::from_ref(enc_ty),
            ) {
                let v_res = b.new_temp(MirType::Enum(res_eid), None, span);
                let bb_after_v = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(v_enc_fid),
                    vec![Operand::move_local(v_val), Operand::copy_local(enc_local)],
                    Some(Place::local(v_res)),
                    bb_after_v,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after_v);
                self.check_res_or_return_err(b, v_res, res_eid, span);
            }
            let bb_after_fend = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_field_end"),
                vec![Operand::copy_local(enc_local)],
                None,
                bb_after_fend,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_fend);

            let next_idx = b.new_temp(MirType::i64(), None, span);
            b.assign(
                next_idx,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            b.assign(idx, Rvalue::Use(Operand::move_local(next_idx)), span);
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_end);
            let bb_ok = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_enc_end_record"),
                vec![Operand::copy_local(enc_local)],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_ok,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_ok);
            b.ret(span);
            return;
        }

        // Optional<Inner> (including nested Optional<Optional<Leaf>> -> .ambiguousNull on .some(nil))
        if let Ty::Optional(inner_ty) = target_ty {
            let tag = b.new_temp(MirType::i64(), None, span);
            b.assign(tag, Rvalue::Discriminant(Place::local(self_local)), span);
            let bb_none = b.new_block();
            let bb_some = b.new_block();
            b.switch_int(
                Operand::move_local(tag),
                vec![(i128::from(OPT_NONE_TAG), bb_none)],
                bb_some,
                span,
            );

            // `.none` -> `encoder.null()`
            b.switch_to_block(bb_none);
            if let Some(null_fid) = self.resolve_trait_method_func(
                WellKnown::Encoder.def_id(),
                WellKnown::EncoderNullMethod.def_id(),
                enc_ty,
                &[],
            ) {
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(null_fid),
                    vec![Operand::copy_local(enc_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                b.ret(span);
            } else {
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::const_void()],
                    },
                    span,
                );
                b.ret(span);
            }

            // `.some(inner)`
            b.switch_to_block(bb_some);
            let inner_mty = self.lower_ty(inner_ty);
            let inner_val = b.new_temp(inner_mty, None, span);
            b.assign(
                inner_val,
                Rvalue::Use(Operand::Copy(
                    Place::local(self_local).variant_payload(OPT_SOME_TAG, 0),
                )),
                span,
            );
            if let Ty::Optional(leaf_ty) = inner_ty.as_ref() {
                let itag = b.new_temp(MirType::i64(), None, span);
                b.assign(itag, Rvalue::Discriminant(Place::local(inner_val)), span);
                let bb_ambig = b.new_block();
                let bb_leaf = b.new_block();
                b.switch_int(
                    Operand::move_local(itag),
                    vec![(i128::from(OPT_NONE_TAG), bb_ambig)],
                    bb_leaf,
                    span,
                );

                b.switch_to_block(bb_ambig);
                let enc_err_eid = self.ensure_enum(WellKnown::EncodeError.def_id(), &[]);
                let ambig_tag = self.find_enum_tag(enc_err_eid, &["ambiguousNull"], 1);
                let err_val = b.new_temp(MirType::Enum(enc_err_eid), None, span);
                b.assign(
                    err_val,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: enc_err_eid,
                            tag: ambig_tag,
                        },
                        operands: Vec::new(),
                    },
                    span,
                );
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_ERR_TAG,
                        },
                        operands: vec![Operand::move_local(err_val)],
                    },
                    span,
                );
                b.ret(span);

                b.switch_to_block(bb_leaf);
                let leaf_mty = self.lower_ty(leaf_ty);
                let leaf_val = b.new_temp(leaf_mty, None, span);
                b.assign(
                    leaf_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(inner_val).variant_payload(OPT_SOME_TAG, 0),
                    )),
                    span,
                );
                if let Some(enc_fid) = self.resolve_trait_method_func(
                    WellKnown::Encode.def_id(),
                    WellKnown::EncodeMethod.def_id(),
                    leaf_ty,
                    std::slice::from_ref(enc_ty),
                ) {
                    let bb_after = b.new_block();
                    let bb_cancel = b.new_block();
                    b.call(
                        MirCallee::Direct(enc_fid),
                        vec![
                            Operand::move_local(leaf_val),
                            Operand::copy_local(enc_local),
                        ],
                        Some(Place::local(LocalId::RETURN_PLACE)),
                        bb_after,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_cancel);
                    b.propagate_cancel(span);
                    b.switch_to_block(bb_after);
                    b.ret(span);
                    return;
                }
            } else if let Some(enc_fid) = self.resolve_trait_method_func(
                WellKnown::Encode.def_id(),
                WellKnown::EncodeMethod.def_id(),
                inner_ty,
                std::slice::from_ref(enc_ty),
            ) {
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(enc_fid),
                    vec![
                        Operand::move_local(inner_val),
                        Operand::copy_local(enc_local),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                b.ret(span);
                return;
            }
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::const_void()],
                },
                span,
            );
            b.ret(span);
            return;
        }

        // If `enc_ty` has `Encoder` methods (`beginRecord`, `field`, `endRecord`), invoke them.
        if let Ty::Struct { def, .. } = target_ty {
            let sname = self.package.def_name(*def);
            if let Some(begin_fid) = self.resolve_trait_method_func(
                WellKnown::Encoder.def_id(),
                WellKnown::EncoderBeginRecordMethod.def_id(),
                enc_ty,
                &[],
            ) {
                let sname_tmp = b.new_temp(MirType::String, None, span);
                b.assign(sname_tmp, Rvalue::Use(Operand::const_str(sname)), span);
                let step_res = b.new_temp(MirType::Enum(res_eid), None, span);
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(begin_fid),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::move_local(sname_tmp),
                    ],
                    Some(Place::local(step_res)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                self.check_res_or_return_err(b, step_res, res_eid, span);
            }

            let fields: Vec<(usize, String, Ty)> = if let Some(hs) = self.structs.get(def).copied()
            {
                let subst = self.build_owner_subst(*def, false, target_ty);
                hs.fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        (
                            i,
                            f.name.clone(),
                            self.resolve_ty(&f.ty, &subst, Some(target_ty)),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

            for (fi, fname, fty) in fields {
                if let Some(field_fid) = self.resolve_trait_method_func(
                    WellKnown::Encoder.def_id(),
                    WellKnown::EncoderFieldMethod.def_id(),
                    enc_ty,
                    &[fty],
                ) {
                    let fname_tmp = b.new_temp(MirType::String, None, span);
                    b.assign(fname_tmp, Rvalue::Use(Operand::const_str(fname)), span);
                    let step_res = b.new_temp(MirType::Enum(res_eid), None, span);
                    let bb_after = b.new_block();
                    let bb_cancel = b.new_block();
                    b.call(
                        MirCallee::Direct(field_fid),
                        vec![
                            Operand::copy_local(enc_local),
                            Operand::move_local(fname_tmp),
                            Operand::Copy(Place::local(self_local).field(fi)),
                        ],
                        Some(Place::local(step_res)),
                        bb_after,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_cancel);
                    b.propagate_cancel(span);
                    b.switch_to_block(bb_after);
                    self.check_res_or_return_err(b, step_res, res_eid, span);
                }
            }

            if let Some(end_fid) = self.resolve_trait_method_func(
                WellKnown::Encoder.def_id(),
                WellKnown::EncoderEndRecordMethod.def_id(),
                enc_ty,
                &[],
            ) {
                let step_res = b.new_temp(MirType::Enum(res_eid), None, span);
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(end_fid),
                    vec![Operand::copy_local(enc_local)],
                    Some(Place::local(step_res)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::move_local(step_res)),
                    span,
                );
                b.ret(span);
                return;
            }
        }

        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_OK_TAG,
                },
                operands: vec![Operand::const_void()],
            },
            span,
        );
        b.ret(span);
    }

    fn emit_synth_decode(&mut self, b: &mut MirBuilder, target_ty: &Ty, dec_ty: &Ty, span: Span) {
        let dec_local = LocalId::new(1);
        let dec_err_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let res_eid = self.ensure_result_enum(target_ty, &dec_err_ty);

        // Primitives: Int, String, Bool
        let prim_method = match target_ty {
            Ty::Int(_) => Some(WellKnown::DecoderIntegerMethod.def_id()),
            Ty::String => Some(WellKnown::DecoderStringMethod.def_id()),
            Ty::Bool => Some(WellKnown::DecoderBooleanMethod.def_id()),
            _ => None,
        };
        if let Some(mdef) = prim_method
            && let Some(mfid) =
                self.resolve_trait_method_func(WellKnown::Decoder.def_id(), mdef, dec_ty, &[])
        {
            let bb_after = b.new_block();
            let bb_cancel = b.new_block();
            b.call(
                MirCallee::Direct(mfid),
                vec![Operand::copy_local(dec_local)],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_after,
                None,
                Some(bb_cancel),
                false,
                span,
            );
            b.switch_to_block(bb_cancel);
            b.propagate_cancel(span);
            b.switch_to_block(bb_after);
            b.ret(span);
            return;
        }

        let is_rt_dec = matches!(
            dec_ty,
            Ty::Opaque { def, .. } if *def == WellKnown::Decoder.def_id()
        );

        // `Float64` on the runtime JSON/Tiny decoder.
        if *target_ty == Ty::Float64 && is_rt_dec {
            let bb_ok = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_float"),
                vec![Operand::copy_local(dec_local)],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_ok,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_ok);
            b.ret(span);
            return;
        }

        // `[T]` on the runtime JSON/Tiny decoder.
        if let Ty::Array(elem_ty) = target_ty
            && is_rt_dec
        {
            let len_res_eid = self.ensure_result_enum(&Ty::int(), &dec_err_ty);
            let len_res = b.new_temp(MirType::Enum(len_res_eid), None, span);
            let bb_after_len = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_list_len"),
                vec![Operand::copy_local(dec_local)],
                Some(Place::local(len_res)),
                bb_after_len,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_len);
            self.check_res_or_return_err_into(b, len_res, len_res_eid, res_eid, span);

            let len = b.new_temp(MirType::i64(), Some("list_len".into()), span);
            b.assign(
                len,
                Rvalue::Use(Operand::Copy(
                    Place::local(len_res).variant_payload(RES_OK_TAG, 0),
                )),
                span,
            );
            let arr_mty = self.lower_ty(target_ty);
            let out_arr = b.new_local(arr_mty.clone(), true, Some("dec_arr".into()), span);
            b.assign(
                out_arr,
                Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(arr_mty.clone()))),
                span,
            );
            let idx = b.new_local(MirType::i64(), true, Some("idx".into()), span);
            b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

            let bb_hdr = b.new_block();
            let bb_body = b.new_block();
            let bb_end = b.new_block();
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_hdr);
            let has_next = b.new_temp(MirType::Bool, None, span);
            b.assign(
                has_next,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::copy_local(len),
                },
                span,
            );
            b.switch_int(
                Operand::move_local(has_next),
                vec![(1, bb_body)],
                bb_end,
                span,
            );

            b.switch_to_block(bb_body);
            let rt_dec_mty = self.lower_ty(dec_ty);
            let child_dec = b.new_temp(rt_dec_mty, Some("elem_dec".into()), span);
            let bb_after_child = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_list_elem"),
                vec![Operand::copy_local(dec_local), Operand::copy_local(idx)],
                Some(Place::local(child_dec)),
                bb_after_child,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_child);

            if let Some(elem_dec_fid) = self.resolve_trait_method_func(
                WellKnown::Decode.def_id(),
                WellKnown::DecodeMethod.def_id(),
                elem_ty,
                std::slice::from_ref(dec_ty),
            ) {
                let elem_res_eid = self.ensure_result_enum(elem_ty, &dec_err_ty);
                let elem_res = b.new_temp(MirType::Enum(elem_res_eid), None, span);
                let bb_after_elem = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(elem_dec_fid),
                    vec![Operand::move_local(child_dec)],
                    Some(Place::local(elem_res)),
                    bb_after_elem,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after_elem);
                self.check_res_or_return_err_into(b, elem_res, elem_res_eid, res_eid, span);

                let elem_mty = self.lower_ty(elem_ty);
                let elem_val = b.new_temp(elem_mty, None, span);
                b.assign(
                    elem_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(elem_res).variant_payload(RES_OK_TAG, 0),
                    )),
                    span,
                );
                let next_arr = b.new_temp(arr_mty.clone(), None, span);
                let bb_after_push = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_ARRAY_PUSH),
                    vec![
                        Operand::copy_local(out_arr),
                        Operand::move_local(elem_val),
                        Operand::Const(MirConst::NullPtr),
                    ],
                    Some(Place::local(next_arr)),
                    bb_after_push,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_after_push);
                b.assign(out_arr, Rvalue::Use(Operand::move_local(next_arr)), span);
            }
            let next_idx = b.new_temp(MirType::i64(), None, span);
            b.assign(
                next_idx,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            b.assign(idx, Rvalue::Use(Operand::move_local(next_idx)), span);
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_end);
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::move_local(out_arr)],
                },
                span,
            );
            b.ret(span);
            return;
        }

        // `[String: V]` on the runtime JSON/Tiny decoder.
        if let Ty::Dict(k_ty, v_ty) = target_ty
            && **k_ty == Ty::String
            && is_rt_dec
        {
            let len_res_eid = self.ensure_result_enum(&Ty::int(), &dec_err_ty);
            let len_res = b.new_temp(MirType::Enum(len_res_eid), None, span);
            let bb_after_len = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_map_len"),
                vec![Operand::copy_local(dec_local)],
                Some(Place::local(len_res)),
                bb_after_len,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_len);
            self.check_res_or_return_err_into(b, len_res, len_res_eid, res_eid, span);

            let len = b.new_temp(MirType::i64(), Some("map_len".into()), span);
            b.assign(
                len,
                Rvalue::Use(Operand::Copy(
                    Place::local(len_res).variant_payload(RES_OK_TAG, 0),
                )),
                span,
            );
            let dict_mty = self.lower_ty(target_ty);
            let out_dict = b.new_local(dict_mty.clone(), true, Some("dec_dict".into()), span);
            b.assign(
                out_dict,
                Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(dict_mty.clone()))),
                span,
            );
            let idx = b.new_local(MirType::i64(), true, Some("idx".into()), span);
            b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

            let bb_hdr = b.new_block();
            let bb_body = b.new_block();
            let bb_end = b.new_block();
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_hdr);
            let has_next = b.new_temp(MirType::Bool, None, span);
            b.assign(
                has_next,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::copy_local(len),
                },
                span,
            );
            b.switch_int(
                Operand::move_local(has_next),
                vec![(1, bb_body)],
                bb_end,
                span,
            );

            b.switch_to_block(bb_body);
            let k_val = b.new_temp(MirType::String, Some("map_k".into()), span);
            let bb_after_k = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_map_key"),
                vec![Operand::copy_local(dec_local), Operand::copy_local(idx)],
                Some(Place::local(k_val)),
                bb_after_k,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_k);

            let rt_dec_mty = self.lower_ty(dec_ty);
            let v_dec = b.new_temp(rt_dec_mty, Some("map_vdec".into()), span);
            let bb_after_vdec = b.new_block();
            b.call(
                MirCallee::runtime("rt_codec_dec_map_val"),
                vec![Operand::copy_local(dec_local), Operand::copy_local(idx)],
                Some(Place::local(v_dec)),
                bb_after_vdec,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(bb_after_vdec);

            if let Some(v_dec_fid) = self.resolve_trait_method_func(
                WellKnown::Decode.def_id(),
                WellKnown::DecodeMethod.def_id(),
                v_ty,
                std::slice::from_ref(dec_ty),
            ) {
                let v_res_eid = self.ensure_result_enum(v_ty, &dec_err_ty);
                let v_res = b.new_temp(MirType::Enum(v_res_eid), None, span);
                let bb_after_v = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(v_dec_fid),
                    vec![Operand::move_local(v_dec)],
                    Some(Place::local(v_res)),
                    bb_after_v,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after_v);
                self.check_res_or_return_err_into(b, v_res, v_res_eid, res_eid, span);

                let v_mty = self.lower_ty(v_ty);
                let v_val = b.new_temp(v_mty, None, span);
                b.assign(
                    v_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(v_res).variant_payload(RES_OK_TAG, 0),
                    )),
                    span,
                );
                let next_dict = b.new_temp(dict_mty.clone(), None, span);
                let bb_after_ins = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_DICT_INSERT),
                    vec![
                        Operand::copy_local(out_dict),
                        Operand::move_local(k_val),
                        Operand::move_local(v_val),
                        Operand::Const(MirConst::NullPtr),
                    ],
                    Some(Place::local(next_dict)),
                    bb_after_ins,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_after_ins);
                b.assign(out_dict, Rvalue::Use(Operand::move_local(next_dict)), span);
            }
            let next_idx = b.new_temp(MirType::i64(), None, span);
            b.assign(
                next_idx,
                Rvalue::BinaryOp {
                    op: BinaryOp::Add,
                    lhs: Operand::copy_local(idx),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            b.assign(idx, Rvalue::Use(Operand::move_local(next_idx)), span);
            b.goto(bb_hdr, span);

            b.switch_to_block(bb_end);
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::move_local(out_dict)],
                },
                span,
            );
            b.ret(span);
            return;
        }

        // Optional<Inner> -> `decoder.optional<Inner>()`
        if let Ty::Optional(inner_ty) = target_ty
            && let Some(opt_fid) = self.resolve_trait_method_func(
                WellKnown::Decoder.def_id(),
                WellKnown::DecoderOptionalMethod.def_id(),
                dec_ty,
                std::slice::from_ref(inner_ty.as_ref()),
            )
        {
            let bb_after = b.new_block();
            let bb_cancel = b.new_block();
            b.call(
                MirCallee::Direct(opt_fid),
                vec![Operand::copy_local(dec_local)],
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_after,
                None,
                Some(bb_cancel),
                false,
                span,
            );
            b.switch_to_block(bb_cancel);
            b.propagate_cancel(span);
            b.switch_to_block(bb_after);
            b.ret(span);
            return;
        }

        // Struct: `let rec = decoder.record("S")?;` then decode every stored field via `rec.field(fname)?`.
        if let Ty::Struct { def, .. } = target_ty {
            let sname = self.package.def_name(*def);
            let sid = self.ensure_struct(
                *def,
                match target_ty {
                    Ty::Struct { args, .. } => args,
                    _ => &[],
                },
            );
            let rec_ty = match dec_ty {
                Ty::Opaque { def: d, .. } if *d == WellKnown::Decoder.def_id() => {
                    Some(Ty::well_known_opaque(WellKnown::RecordDecoder, vec![]))
                }
                _ => self
                    .find_conformance(dec_ty, WellKnown::Decoder.def_id())
                    .and_then(|c| c.assoc_bindings.get("Record").cloned()),
            };
            if let (Some(rec_ty), Some(rec_fid)) = (
                rec_ty,
                self.resolve_trait_method_func(
                    WellKnown::Decoder.def_id(),
                    WellKnown::DecoderRecordMethod.def_id(),
                    dec_ty,
                    &[],
                ),
            ) {
                let rec_res_eid = self.ensure_result_enum(&rec_ty, &dec_err_ty);
                let rec_res = b.new_temp(MirType::Enum(rec_res_eid), None, span);
                let sname_tmp = b.new_temp(MirType::String, None, span);
                b.assign(sname_tmp, Rvalue::Use(Operand::const_str(sname)), span);
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(rec_fid),
                    vec![
                        Operand::copy_local(dec_local),
                        Operand::move_local(sname_tmp),
                    ],
                    Some(Place::local(rec_res)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                self.check_res_or_return_err_into(b, rec_res, rec_res_eid, res_eid, span);

                let rec_mty = self.lower_ty(&rec_ty);
                let rec_local = b.new_temp(rec_mty, Some("dec_rec".into()), span);
                b.assign(
                    rec_local,
                    Rvalue::Use(Operand::Copy(
                        Place::local(rec_res).variant_payload(RES_OK_TAG, 0),
                    )),
                    span,
                );

                let fields_info: Vec<(String, Ty, MirType, bool, Option<finch_sema::ConstValue>)> =
                    if let Some(hs) = self.structs.get(def).copied() {
                        let subst = self.build_owner_subst(*def, false, target_ty);
                        hs.fields
                            .iter()
                            .map(|f| {
                                let rty = self.resolve_ty(&f.ty, &subst, Some(target_ty));
                                let mty = self.lower_ty(&rty);
                                (
                                    f.name.clone(),
                                    rty,
                                    mty,
                                    f.has_default,
                                    f.default_const.clone(),
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                let dec_err_eid = self.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
                let missing_tag = self.find_enum_tag(dec_err_eid, &["missingKey"], 0);
                let mut field_ops = Vec::with_capacity(fields_info.len());

                for (fname, fty, fmty, has_default, dconst) in fields_info {
                    let field_enum_ty = Ty::well_known_enum(WellKnown::Field, vec![fty.clone()]);
                    let fres_eid = self.ensure_result_enum(&field_enum_ty, &dec_err_ty);
                    let fval_local = b.new_temp(fmty.clone(), Some(format!("f_{fname}")), span);

                    if let Some(rfid) = self.resolve_trait_method_func(
                        WellKnown::RecordDecoder.def_id(),
                        WellKnown::RecordDecoderFieldMethod.def_id(),
                        &rec_ty,
                        &[fty],
                    ) {
                        let fname_tmp = b.new_temp(MirType::String, None, span);
                        b.assign(
                            fname_tmp,
                            Rvalue::Use(Operand::const_str(fname.clone())),
                            span,
                        );
                        let fres = b.new_temp(MirType::Enum(fres_eid), None, span);
                        let bb_after_f = b.new_block();
                        let bb_cancel_f = b.new_block();
                        b.call(
                            MirCallee::Direct(rfid),
                            vec![
                                Operand::copy_local(rec_local),
                                Operand::move_local(fname_tmp),
                            ],
                            Some(Place::local(fres)),
                            bb_after_f,
                            None,
                            Some(bb_cancel_f),
                            false,
                            span,
                        );
                        b.switch_to_block(bb_cancel_f);
                        b.propagate_cancel(span);
                        b.switch_to_block(bb_after_f);
                        self.check_res_or_return_err_into(b, fres, fres_eid, res_eid, span);

                        let field_enum_mty = self.lower_ty(&field_enum_ty);
                        let fenum = b.new_temp(field_enum_mty, None, span);
                        b.assign(
                            fenum,
                            Rvalue::Use(Operand::Copy(
                                Place::local(fres).variant_payload(RES_OK_TAG, 0),
                            )),
                            span,
                        );
                        let ftag = b.new_temp(MirType::i64(), None, span);
                        b.assign(ftag, Rvalue::Discriminant(Place::local(fenum)), span);

                        let bb_missing = b.new_block();
                        let bb_present = b.new_block();
                        let bb_done_f = b.new_block();
                        b.switch_int(
                            Operand::move_local(ftag),
                            vec![(0, bb_missing)],
                            bb_present,
                            span,
                        );

                        b.switch_to_block(bb_present);
                        b.assign(
                            fval_local,
                            Rvalue::Use(Operand::Copy(Place::local(fenum).variant_payload(1, 0))),
                            span,
                        );
                        b.goto(bb_done_f, span);

                        b.switch_to_block(bb_missing);
                        if has_default {
                            let def_op = if let Some(cv) = dconst {
                                self.lower_const_value(&cv, &fmty)
                            } else {
                                self.default_const_operand(&fmty)
                            };
                            b.assign(fval_local, Rvalue::Use(def_op), span);
                            b.goto(bb_done_f, span);
                        } else {
                            let mstr = b.new_temp(MirType::String, None, span);
                            b.assign(mstr, Rvalue::Use(Operand::const_str(fname)), span);
                            let err_v = b.new_temp(MirType::Enum(dec_err_eid), None, span);
                            b.assign(
                                err_v,
                                Rvalue::Aggregate {
                                    kind: AggregateKind::Enum {
                                        enum_id: dec_err_eid,
                                        tag: missing_tag,
                                    },
                                    operands: vec![Operand::move_local(mstr)],
                                },
                                span,
                            );
                            b.assign(
                                LocalId::RETURN_PLACE,
                                Rvalue::Aggregate {
                                    kind: AggregateKind::Enum {
                                        enum_id: res_eid,
                                        tag: RES_ERR_TAG,
                                    },
                                    operands: vec![Operand::move_local(err_v)],
                                },
                                span,
                            );
                            b.ret(span);
                        }

                        b.switch_to_block(bb_done_f);
                    } else {
                        let def_op = if let Some(cv) = dconst {
                            self.lower_const_value(&cv, &fmty)
                        } else {
                            self.default_const_operand(&fmty)
                        };
                        b.assign(fval_local, Rvalue::Use(def_op), span);
                    }
                    field_ops.push(Operand::move_local(fval_local));
                }

                let val_tmp = b.new_temp(MirType::Struct(sid), None, span);
                b.assign(
                    val_tmp,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Struct(sid),
                        operands: field_ops,
                    },
                    span,
                );
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::move_local(val_tmp)],
                    },
                    span,
                );
                b.ret(span);
                return;
            }
        }

        let dec_err_eid = self.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
        let inv_tag = self.find_enum_tag(dec_err_eid, &["invalidValue"], 3);
        let msg = b.new_temp(MirType::String, None, span);
        b.assign(
            msg,
            Rvalue::Use(Operand::const_str("cannot decode value")),
            span,
        );
        let err_val = b.new_temp(MirType::Enum(dec_err_eid), None, span);
        b.assign(
            err_val,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: dec_err_eid,
                    tag: inv_tag,
                },
                operands: vec![Operand::move_local(msg)],
            },
            span,
        );
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_ERR_TAG,
                },
                operands: vec![Operand::move_local(err_val)],
            },
            span,
        );
        b.ret(span);
    }

    fn emit_rt_encoder_method(
        &mut self,
        b: &mut MirBuilder,
        method_def: DefId,
        type_args: &[Ty],
        span: Span,
    ) {
        let enc_local = LocalId::new(1);
        let res_eid = self.ensure_result_enum(
            &Ty::Void,
            &Ty::well_known_enum(WellKnown::EncodeError, vec![]),
        );

        match WellKnown::from_def_id(method_def) {
            Some(WellKnown::EncoderBeginRecordMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_begin_record"),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::copy_local(LocalId::new(2)),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::EncoderFieldMethod) => {
                let name_local = LocalId::new(2);
                let val_local = LocalId::new(3);
                let key_res = b.new_temp(MirType::Enum(res_eid), None, span);
                let bb_after_key = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_field_key"),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::copy_local(name_local),
                    ],
                    Some(Place::local(key_res)),
                    bb_after_key,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_after_key);
                self.check_res_or_return_err(b, key_res, res_eid, span);

                if let Some(val_ty) = type_args.first() {
                    let rt_enc_ty = Ty::well_known_opaque(WellKnown::Encoder, vec![]);
                    if let Some(enc_fid) = self.resolve_trait_method_func(
                        WellKnown::Encode.def_id(),
                        WellKnown::EncodeMethod.def_id(),
                        val_ty,
                        &[rt_enc_ty],
                    ) {
                        let val_res = b.new_temp(MirType::Enum(res_eid), None, span);
                        let bb_after_val = b.new_block();
                        let bb_cancel = b.new_block();
                        b.call(
                            MirCallee::Direct(enc_fid),
                            vec![
                                Operand::copy_local(val_local),
                                Operand::copy_local(enc_local),
                            ],
                            Some(Place::local(val_res)),
                            bb_after_val,
                            None,
                            Some(bb_cancel),
                            false,
                            span,
                        );
                        b.switch_to_block(bb_cancel);
                        b.propagate_cancel(span);
                        b.switch_to_block(bb_after_val);
                        self.check_res_or_return_err(b, val_res, res_eid, span);
                    }
                }

                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_field_end"),
                    vec![Operand::copy_local(enc_local)],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::const_void()],
                    },
                    span,
                );
                b.ret(span);
            }
            Some(WellKnown::EncoderEndRecordMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_end_record"),
                    vec![Operand::copy_local(enc_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::EncoderIntegerMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_integer"),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::copy_local(LocalId::new(2)),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::EncoderStringMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_string"),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::copy_local(LocalId::new(2)),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::EncoderBooleanMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_boolean"),
                    vec![
                        Operand::copy_local(enc_local),
                        Operand::copy_local(LocalId::new(2)),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::EncoderNullMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_null"),
                    vec![Operand::copy_local(enc_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            _ => {
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::const_void()],
                    },
                    span,
                );
                b.ret(span);
            }
        }
    }

    fn emit_rt_decoder_method(
        &mut self,
        b: &mut MirBuilder,
        method_def: DefId,
        type_args: &[Ty],
        span: Span,
    ) {
        let dec_local = LocalId::new(1);
        match WellKnown::from_def_id(method_def) {
            Some(WellKnown::DecoderRecordMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_dec_record"),
                    vec![
                        Operand::copy_local(dec_local),
                        Operand::copy_local(LocalId::new(2)),
                    ],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::DecoderIntegerMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_dec_integer"),
                    vec![Operand::copy_local(dec_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::DecoderStringMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_dec_string"),
                    vec![Operand::copy_local(dec_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::DecoderBooleanMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_dec_boolean"),
                    vec![Operand::copy_local(dec_local)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_ok,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_ok);
                b.ret(span);
            }
            Some(WellKnown::DecoderOptionalMethod) => {
                let inner_ty = type_args.first().cloned().unwrap_or(Ty::Void);
                let opt_ty = Ty::Optional(Box::new(inner_ty.clone()));
                let dec_err_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
                let opt_eid = self.ensure_optional_enum(&inner_ty);
                let ret_res_eid = self.ensure_result_enum(&opt_ty, &dec_err_ty);

                let is_null = b.new_temp(MirType::Bool, None, span);
                let bb_check = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_dec_is_null"),
                    vec![Operand::copy_local(dec_local)],
                    Some(Place::local(is_null)),
                    bb_check,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_check);
                let bb_null = b.new_block();
                let bb_non_null = b.new_block();
                b.switch_int(
                    Operand::move_local(is_null),
                    vec![(1, bb_null)],
                    bb_non_null,
                    span,
                );

                // `null` -> `.ok(nil)`
                b.switch_to_block(bb_null);
                let none_v = b.new_temp(MirType::Enum(opt_eid), None, span);
                b.assign(
                    none_v,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: opt_eid,
                            tag: OPT_NONE_TAG,
                        },
                        operands: Vec::new(),
                    },
                    span,
                );
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: ret_res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::move_local(none_v)],
                    },
                    span,
                );
                b.ret(span);

                // Non-null -> `Inner.decode(from: self)` -> `.ok(.some(v))`
                b.switch_to_block(bb_non_null);
                let rt_dec_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
                if let Some(inner_dec_fid) = self.resolve_trait_method_func(
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    &inner_ty,
                    &[rt_dec_ty],
                ) {
                    let inner_res_eid = self.ensure_result_enum(&inner_ty, &dec_err_ty);
                    let inner_res = b.new_temp(MirType::Enum(inner_res_eid), None, span);
                    let bb_after = b.new_block();
                    let bb_cancel = b.new_block();
                    b.call(
                        MirCallee::Direct(inner_dec_fid),
                        vec![Operand::copy_local(dec_local)],
                        Some(Place::local(inner_res)),
                        bb_after,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_cancel);
                    b.propagate_cancel(span);
                    b.switch_to_block(bb_after);
                    self.check_res_or_return_err_into(
                        b,
                        inner_res,
                        inner_res_eid,
                        ret_res_eid,
                        span,
                    );

                    let some_v = b.new_temp(MirType::Enum(opt_eid), None, span);
                    b.assign(
                        some_v,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: opt_eid,
                                tag: OPT_SOME_TAG,
                            },
                            operands: vec![Operand::Copy(
                                Place::local(inner_res).variant_payload(RES_OK_TAG, 0),
                            )],
                        },
                        span,
                    );
                    b.assign(
                        LocalId::RETURN_PLACE,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: ret_res_eid,
                                tag: RES_OK_TAG,
                            },
                            operands: vec![Operand::move_local(some_v)],
                        },
                        span,
                    );
                    b.ret(span);
                } else {
                    b.terminate(crate::ir::TerminatorKind::Unreachable, span);
                }
            }
            _ => {
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::const_void()),
                    span,
                );
                b.ret(span);
            }
        }
    }

    fn emit_rt_record_decoder_method(
        &mut self,
        b: &mut MirBuilder,
        method_def: DefId,
        type_args: &[Ty],
        span: Span,
    ) {
        let rec_local = LocalId::new(1);
        let name_local = LocalId::new(2);
        let inner_ty = type_args.first().cloned().unwrap_or(Ty::Void);
        let dec_err_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let rt_dec_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let rt_dec_mty = self.lower_ty(&rt_dec_ty);
        let is_required =
            WellKnown::from_def_id(method_def) == Some(WellKnown::RecordDecoderRequiredMethod);

        let child_dec = b.new_temp(rt_dec_mty, Some("child_dec".into()), span);
        let bb_check = b.new_block();
        b.call(
            MirCallee::runtime("rt_codec_rec_field_decoder"),
            vec![
                Operand::copy_local(rec_local),
                Operand::copy_local(name_local),
            ],
            Some(Place::local(child_dec)),
            bb_check,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(bb_check);
        let is_null = b.new_temp(MirType::Bool, None, span);
        b.assign(
            is_null,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::copy_local(child_dec),
                rhs: Operand::Const(crate::ir::MirConst::NullPtr),
            },
            span,
        );
        let bb_missing = b.new_block();
        let bb_present = b.new_block();
        b.switch_int(
            Operand::move_local(is_null),
            vec![(1, bb_missing)],
            bb_present,
            span,
        );

        if is_required {
            let ret_res_eid = self.ensure_result_enum(&inner_ty, &dec_err_ty);
            let dec_err_eid = self.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
            let missing_tag = self.find_enum_tag(dec_err_eid, &["missingKey"], 0);

            b.switch_to_block(bb_missing);
            let err_v = b.new_temp(MirType::Enum(dec_err_eid), None, span);
            b.assign(
                err_v,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: dec_err_eid,
                        tag: missing_tag,
                    },
                    operands: vec![Operand::copy_local(name_local)],
                },
                span,
            );
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: ret_res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![Operand::move_local(err_v)],
                },
                span,
            );
            b.ret(span);

            b.switch_to_block(bb_present);
            if let Some(inner_dec_fid) = self.resolve_trait_method_func(
                WellKnown::Decode.def_id(),
                WellKnown::DecodeMethod.def_id(),
                &inner_ty,
                &[rt_dec_ty],
            ) {
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(inner_dec_fid),
                    vec![Operand::copy_local(child_dec)],
                    Some(Place::local(LocalId::RETURN_PLACE)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                b.ret(span);
            } else {
                b.terminate(crate::ir::TerminatorKind::Unreachable, span);
            }
        } else {
            let field_ty = Ty::well_known_enum(WellKnown::Field, vec![inner_ty.clone()]);
            let field_eid =
                self.ensure_enum(WellKnown::Field.def_id(), std::slice::from_ref(&inner_ty));
            let ret_res_eid = self.ensure_result_enum(&field_ty, &dec_err_ty);

            b.switch_to_block(bb_missing);
            let miss_v = b.new_temp(MirType::Enum(field_eid), None, span);
            b.assign(
                miss_v,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: field_eid,
                        tag: 0,
                    },
                    operands: Vec::new(),
                },
                span,
            );
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: ret_res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::move_local(miss_v)],
                },
                span,
            );
            b.ret(span);

            b.switch_to_block(bb_present);
            if let Some(inner_dec_fid) = self.resolve_trait_method_func(
                WellKnown::Decode.def_id(),
                WellKnown::DecodeMethod.def_id(),
                &inner_ty,
                &[rt_dec_ty],
            ) {
                let inner_res_eid = self.ensure_result_enum(&inner_ty, &dec_err_ty);
                let inner_res = b.new_temp(MirType::Enum(inner_res_eid), None, span);
                let bb_after = b.new_block();
                let bb_cancel = b.new_block();
                b.call(
                    MirCallee::Direct(inner_dec_fid),
                    vec![Operand::copy_local(child_dec)],
                    Some(Place::local(inner_res)),
                    bb_after,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_cancel);
                b.propagate_cancel(span);
                b.switch_to_block(bb_after);
                self.check_res_or_return_err_into(b, inner_res, inner_res_eid, ret_res_eid, span);

                let pres_v = b.new_temp(MirType::Enum(field_eid), None, span);
                b.assign(
                    pres_v,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: field_eid,
                            tag: 1,
                        },
                        operands: vec![Operand::Copy(
                            Place::local(inner_res).variant_payload(RES_OK_TAG, 0),
                        )],
                    },
                    span,
                );
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: ret_res_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::move_local(pres_v)],
                    },
                    span,
                );
                b.ret(span);
            } else {
                b.terminate(crate::ir::TerminatorKind::Unreachable, span);
            }
        }
    }

    fn check_res_or_return_err(
        &self,
        b: &mut MirBuilder,
        res_local: LocalId,
        res_eid: crate::ir::EnumId,
        span: Span,
    ) {
        self.check_res_or_return_err_into(b, res_local, res_eid, res_eid, span);
    }

    fn check_res_or_return_err_into(
        &self,
        b: &mut MirBuilder,
        res_local: LocalId,
        src_res_eid: crate::ir::EnumId,
        dst_res_eid: crate::ir::EnumId,
        span: Span,
    ) {
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(Place::local(res_local)), span);
        let bb_ok = b.new_block();
        let bb_err = b.new_block();
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(RES_OK_TAG), bb_ok)],
            bb_err,
            span,
        );

        b.switch_to_block(bb_err);
        let err_val = b.new_temp(
            self.module
                .enum_def(src_res_eid)
                .and_then(|e| e.variant_by_tag(RES_ERR_TAG))
                .and_then(|v| v.fields.first())
                .cloned()
                .unwrap_or(MirType::Void),
            None,
            span,
        );
        b.assign(
            err_val,
            Rvalue::Use(Operand::Copy(
                Place::local(res_local).variant_payload(RES_ERR_TAG, 0),
            )),
            span,
        );
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: dst_res_eid,
                    tag: RES_ERR_TAG,
                },
                operands: vec![Operand::move_local(err_val)],
            },
            span,
        );
        b.ret(span);

        b.switch_to_block(bb_ok);
    }

    pub fn append_str_const(&self, b: &mut MirBuilder, acc: LocalId, s: String, span: Span) {
        let lit = b.new_temp(MirType::String, None, span);
        b.assign(lit, Rvalue::Use(Operand::const_str(s)), span);
        self.append_str_local(b, acc, lit, span);
    }

    pub fn append_str_local(&self, b: &mut MirBuilder, acc: LocalId, rhs: LocalId, span: Span) {
        let combined = b.new_temp(MirType::String, None, span);
        let bb_next = b.new_block();
        b.call(
            MirCallee::runtime(symbols::RT_STRING_CONCAT),
            vec![Operand::copy_local(acc), Operand::move_local(rhs)],
            Some(Place::local(combined)),
            bb_next,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(bb_next);
        b.assign(acc, Rvalue::Use(Operand::move_local(combined)), span);
    }

    /// Converts an operand of type `ty` into a `MirType::String` temporary local.
    pub fn emit_to_string(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        span: Span,
    ) -> LocalId {
        self.emit_to_string_with_cancel(b, op, ty, None, span)
    }

    pub fn emit_to_string_with_cancel(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel_block: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let out = b.new_temp(MirType::String, Some("str_val".into()), span);
        match ty {
            Ty::String => {
                b.assign(out, Rvalue::Use(op), span);
            }
            Ty::Int(kind) => {
                let i64_op = if kind.bits() == 64 && kind.is_signed() {
                    op
                } else {
                    let cast = b.new_temp(MirType::i64(), None, span);
                    b.assign(
                        cast,
                        Rvalue::UnaryOp {
                            op: crate::ir::UnaryOp::IntCast {
                                to_bits: 64,
                                to_signed: true,
                            },
                            operand: op,
                        },
                        span,
                    );
                    Operand::move_local(cast)
                };
                let bb_next = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_STRING_FROM_I64),
                    vec![i64_op],
                    Some(Place::local(out)),
                    bb_next,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_next);
            }
            Ty::Bool => {
                let bb_next = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_STRING_FROM_BOOL),
                    vec![op],
                    Some(Place::local(out)),
                    bb_next,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_next);
            }
            Ty::Optional(inner) => {
                let mty = self.lower_ty(ty);
                let opt_tmp = b.new_temp(mty, None, span);
                b.assign(opt_tmp, Rvalue::Use(op), span);
                let tag = b.new_temp(MirType::i64(), None, span);
                b.assign(tag, Rvalue::Discriminant(Place::local(opt_tmp)), span);
                let bb_some = b.new_block();
                let bb_none = b.new_block();
                let bb_join = b.new_block();
                b.switch_int(
                    Operand::move_local(tag),
                    vec![(i128::from(OPT_NONE_TAG), bb_none)],
                    bb_some,
                    span,
                );
                b.switch_to_block(bb_none);
                b.assign(out, Rvalue::Use(Operand::const_str("nil")), span);
                b.goto(bb_join, span);

                b.switch_to_block(bb_some);
                let inner_s = self.emit_to_string_with_cancel(
                    b,
                    Operand::Copy(Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0)),
                    inner,
                    cancel_block,
                    span,
                );
                b.assign(out, Rvalue::Use(Operand::move_local(inner_s)), span);
                b.goto(bb_join, span);
                b.switch_to_block(bb_join);
            }
            _ => {
                // Try Display.description(), then Debug.debugDescription(), else type display fallback.
                let display_fid = self
                    .resolve_trait_method_func(
                        WellKnown::Display.def_id(),
                        WellKnown::DisplayDescriptionMethod.def_id(),
                        ty,
                        &[],
                    )
                    .or_else(|| {
                        self.resolve_trait_method_func(
                            WellKnown::Debug.def_id(),
                            WellKnown::DebugDescriptionMethod.def_id(),
                            ty,
                            &[],
                        )
                    });
                if let Some(fid) = display_fid {
                    let bb_next = b.new_block();
                    let bb_cancel = cancel_block.unwrap_or_else(|| {
                        let cur = b.current_block();
                        let c = b.new_block();
                        b.switch_to_block(c);
                        b.propagate_cancel(span);
                        b.switch_to_block(cur);
                        c
                    });
                    b.call(
                        MirCallee::Direct(fid),
                        vec![op],
                        Some(Place::local(out)),
                        bb_next,
                        None,
                        Some(bb_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_next);
                } else {
                    b.assign(
                        out,
                        Rvalue::Use(Operand::const_str(self.package.display_ty(ty))),
                        span,
                    );
                }
            }
        }
        out
    }
}
