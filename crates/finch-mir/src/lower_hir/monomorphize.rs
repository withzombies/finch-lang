//! Concrete monomorphization worklist, root discovery (`finch_main` / `@Test` harness),
//! synthesized trait method generation (`Encode`, `Decode`, `Debug`, `Equatable`, `Hashable`),
//! and forwarding adapters for function references and existential witnesses.

use std::collections::{HashMap, HashSet};

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{DefId, FuncKind, HirFunction, Ty, TypeParamId, WellKnown};

use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, ClassId, ClassKind, FuncId, LocalId, MirCallee, MirConst,
    MirType, Operand, Place, Rvalue,
};

use super::LowerCtx;
use super::codec_methods;
use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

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
    /// Compiler-synthesized trait method (`: Encode`, `: Decode`, `: Debug`, `: Equatable`, `: Hashable`).
    SynthesizedTrait {
        trait_def: DefId,
        target_ty: Ty,
        method_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Re-expose an existing existential method with its source slot.
    WitnessAdapter {
        source: Ty,
        slot: usize,
        requirement: u32,
    },
    /// Closure-ABI adapter wrapping a direct function `(env_ptr, params...) -> ret`.
    FuncRefWrapper {
        target: FuncId,
        receiver_env: Option<ClassId>,
        actor_site: Option<Span>,
    },
    /// A built-in has a signature in the checker but no ordinary Finch
    /// function body. Its closure must perform the operation itself.
    BuiltinRef {
        builtin: WellKnown,
        receiver: Option<Ty>,
        type_args: Vec<Ty>,
        params: Vec<Ty>,
        ret: Ty,
    },
}

/// Where a forwarding adapter obtains its first argument.
enum Receiver {
    Witness,
    Captured,
    FreeFunction,
}

/// Pending monomorphization item in [`LowerCtx::worklist`].
#[derive(Debug, Clone)]
pub struct PendingMono {
    pub func_id: FuncId,
    pub key: MonoKey,
}

/// No case can run after losing the progress log. On a write error the
/// parent sees a successful exit without a final record and stops the suite.
fn record_progress(b: &mut MirBuilder, index: usize, next: BlockId, done: BlockId, span: Span) {
    let written = b.new_temp(MirType::Bool, None, span);
    let check = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_TEST_CASE_PROGRESS),
        vec![Operand::const_i64(index as i64)],
        Some(Place::local(written)),
        check,
        None,
        None,
        false,
        span,
    );
    b.switch_to_block(check);
    b.switch_int(Operand::move_local(written), vec![(1, next)], done, span);
}

impl<'pkg> LowerCtx<'pkg> {
    /// Linker symbols use short type names for readable dumps. Two distinct
    /// specializations can both print as `total$Ticket_Item_$d42` when the two
    /// Item types come from different modules. Calls already use FuncId, so
    /// assign unique names once, after emitting every adapter and closure.
    /// Reserve names in function order to keep the result stable.
    pub(super) fn disambiguate_symbols(&mut self) {
        let mut seen = HashSet::with_capacity(self.module.functions.len());
        for function in &mut self.module.functions {
            while seen.contains(function.symbol.as_str()) {
                function
                    .symbol
                    .push_str(&format!("$f{}", function.id.index()));
            }
            seen.insert(function.symbol.as_str());
        }
    }

    /// Enqueues compilation roots:
    /// - `options.test_mode == true`: discovers all `@Test` functions and emits a `finch_main` test harness.
    /// - `options.test_mode == false`: compiles `main` as `finch_main` (if present), or all concrete root-module functions for library compilation.
    pub fn lower_roots(&mut self) {
        if self.options.test_mode {
            self.lower_test_harness();
            return;
        }

        if let Some(function) = self.package.entry_point() {
            let mdef = function.def_id;
            // The native entry stub handles unit and 32/64-bit exit codes.
            // Keep all other return values inside Finch for normal cleanup.
            match &function.ret_ty {
                Ty::Void | Ty::Never => {}
                Ty::Int(kind) if kind.bits() >= 32 => {}
                Ty::Result { err, .. } => {
                    return self.lower_main_adapter(mdef, Some(err), function.span);
                }
                _ => return self.lower_main_adapter(mdef, None, function.span),
            }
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

    /// Keep ordinary calls to `main` at their declared type. Only the process
    /// entry converts the return value into a status. In either case the ARC
    /// pass sees the owned local, including any Result payload with a Drop hook.
    fn lower_main_adapter(&mut self, def: DefId, error_ty: Option<&Ty>, span: Span) {
        let main = self.request_function(def, None, Vec::new());
        let result_ty = self.module.functions[main.index()].return_ty.clone();
        let entry = self.reserve_func("finch_main", Vec::new(), MirType::i64(), span);
        self.module.entry_fn = Some(entry);
        let mut b = MirBuilder::new(self.module.functions[entry.index()].clone());
        b.func_mut().is_cancellable = true;
        let result = b.new_temp(result_ty, Some("result".into()), span);
        let inspect = b.new_block();
        let cancelled = b.new_block();
        b.call(
            MirCallee::Direct(main),
            Vec::new(),
            Some(Place::local(result)),
            inspect,
            None,
            Some(cancelled),
            false,
            span,
        );
        b.switch_to_block(cancelled);
        b.propagate_cancel(span);

        b.switch_to_block(inspect);
        let Some(error_ty) = error_ty else {
            b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::const_i64(0)),
                span,
            );
            b.ret(span);
            self.module.functions[entry.index()] = b.finish();
            return;
        };
        let success = b.new_block();
        let failure = b.new_block();
        let reported = b.new_block();
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(Place::local(result)), span);
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(RES_OK_TAG), success)],
            failure,
            span,
        );

        b.switch_to_block(success);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_i64(0)),
            span,
        );
        b.ret(span);

        b.switch_to_block(failure);
        let text = self.emit_to_string_with_cancel(
            &mut b,
            Operand::Copy(Place::local(result).variant_payload(RES_ERR_TAG, 0)),
            error_ty,
            Some(cancelled),
            span,
        );
        // A closed stderr must not change the status back to success.
        let written = b.new_temp(MirType::Bool, None, span);
        b.call(
            MirCallee::Builtin(finch_abi::builtins::BuiltinId::rt_term_write),
            vec![Operand::move_local(text), Operand::const_bool(true)],
            Some(Place::local(written)),
            reported,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(reported);
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_i64(1)),
            span,
        );
        b.ret(span);
        self.module.functions[entry.index()] = b.finish();
    }

    /// Generates a `finch_main` test harness executing every `@Test` function in the package,
    /// printing each test name and total pass count (`#expect(expr)` traps on failure).
    fn lower_test_harness(&mut self) {
        let test_fns = self.package.test_cases();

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

        // A direct invocation prints its own banners and summary. A worker
        // runs one case. The serial runner consumes private progress records
        // and can resume a fresh process at the first untouched case.
        let count = test_fns.len();
        let serial = b.new_temp(MirType::Bool, Some("serial".into()), Span::DUMMY);
        let selected = b.new_temp(MirType::i64(), Some("selected".into()), Span::DUMMY);
        let dispatch = b.new_block();
        let done = b.new_block();
        let finished = b.new_block();
        let summary = b.new_block();
        let starts: Vec<_> = test_fns.iter().map(|_| b.new_block()).collect();
        b.call(
            MirCallee::runtime(symbols::RT_TEST_CASE_INDEX),
            vec![Operand::const_i64((count * 2) as i64)],
            Some(Place::local(selected)),
            dispatch,
            None,
            None,
            false,
            Span::DUMMY,
        );
        b.switch_to_block(dispatch);
        b.assign(
            serial,
            Rvalue::BinaryOp {
                op: BinaryOp::Gt,
                lhs: Operand::copy_local(selected),
                rhs: Operand::const_i64(count as i64),
            },
            Span::DUMMY,
        );
        b.switch_int(
            Operand::copy_local(selected),
            starts
                .iter()
                .enumerate()
                .flat_map(|(i, &start)| {
                    [
                        (i as i128 + 1, start),
                        (super::serial_test_selector(count, i) as i128, start),
                    ]
                })
                .collect(),
            starts.first().copied().unwrap_or(summary),
            Span::DUMMY,
        );
        for (index, (def_id, name, span)) in test_fns.into_iter().enumerate() {
            b.switch_to_block(starts[index]);
            let test_fid = self.request_function(def_id, None, Vec::new());
            let bb_after_print = b.new_block();
            let bb_after_test = b.new_block();
            let bb_cancel = b.new_block();

            let bb_banner = b.new_block();
            let bb_record = b.new_block();
            b.switch_int(
                Operand::copy_local(serial),
                vec![(1, bb_record)],
                bb_banner,
                span,
            );
            b.switch_to_block(bb_record);
            record_progress(&mut b, index, bb_banner, done, span);

            b.switch_to_block(bb_banner);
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
            let next = starts.get(index + 1).copied().unwrap_or(finished);
            // Only a worker selecting this exact case exits early.
            b.switch_int(
                Operand::copy_local(selected),
                vec![(index as i128 + 1, done)],
                next,
                span,
            );
        }

        b.switch_to_block(finished);
        let bb_record = b.new_block();
        b.switch_int(
            Operand::copy_local(serial),
            vec![(1, bb_record)],
            summary,
            Span::DUMMY,
        );
        b.switch_to_block(bb_record);
        record_progress(&mut b, count, done, done, Span::DUMMY);

        // Print summary count.
        b.switch_to_block(summary);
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
            done,
            None,
            None,
            false,
            Span::DUMMY,
        );

        b.switch_to_block(done);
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

        // Trait selection can introduce a recursive call that has no direct
        // edge in generic HIR. Also bound nonrecursive chains that double an
        // argument at each call. Never queue or mangle an oversized instance.
        if let Some(hf) = self.functions.get(&def_id).copied()
            && (!type_args.is_empty() || owner_ty.is_some())
        {
            let owner = owner_ty.as_ref();
            let subst = self.build_fn_subst(hf, owner, &type_args);
            if owner
                .into_iter()
                .chain(&type_args)
                .any(|t| !t.fits_expansion(None, None))
                || hf
                    .params
                    .iter()
                    .map(|p| &p.ty)
                    .chain([&hf.ret_ty])
                    .chain(hf.locals.iter().map(|l| &l.ty))
                    .any(|t| !t.fits_expansion(Some(&subst), owner))
            {
                self.diagnostics
                    .emit(finch_sema::ty::expansion_error(hf.span));
                // Reserve an ID for the current caller. The diagnostic stops
                // this module before verification or object emission.
                return self.reserve_func("oversized", Vec::new(), MirType::Void, hf.span);
            }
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
        let symbol = format!(
            "{}$get_{}$d{}",
            self.mangle_ty(&owner_ty),
            self.package.def_name(prop_def),
            prop_def.raw()
        );
        self.request_function_with_symbol(prop_def, Some(owner_ty), Vec::new(), Some(symbol))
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
            Some(WellKnown::Debug | WellKnown::Display) => (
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
                    Some(WellKnown::EncoderFloatMethod) => {
                        let value = self.lower_ty(&Ty::Float64);
                        vec![
                            (Some("self".into()), mtarget, Span::DUMMY),
                            (Some("value".into()), value, Span::DUMMY),
                        ]
                    }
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
                    Some(WellKnown::DecoderFloatMethod) => {
                        let res_eid = self.ensure_result_enum(&Ty::Float64, &dec_err);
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

    /// One adapter per concrete function and closure layout. An actor
    /// also reports its call site in wait diagnostics, so preserve that span.
    pub fn request_func_ref_wrapper(
        &mut self,
        target: FuncId,
        receiver: Option<MirType>,
        site: Span,
    ) -> FuncId {
        let actor_site = match &receiver {
            Some(MirType::Class(id))
                if self
                    .module
                    .class_def(*id)
                    .is_some_and(|class| class.kind == ClassKind::Actor) =>
            {
                Some(site)
            }
            _ => None,
        };
        let receiver_env = receiver.map(|ty| self.ensure_closure_env_class(&[ty]));
        let key = MonoKey::FuncRefWrapper {
            target,
            receiver_env,
            actor_site,
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }
        let source = &self.module.functions[target.index()];
        let span = actor_site.unwrap_or(source.span);
        let env = receiver_env.map_or(MirType::RawPtr, MirType::Class);
        let mut params = vec![(Some("_env".into()), env, span)];
        for &p in source
            .params
            .iter()
            .skip(usize::from(receiver_env.is_some()))
        {
            let decl = &source.locals[p.index()];
            params.push((decl.name.clone(), decl.ty.clone(), decl.span));
        }
        let symbol = if receiver_env.is_some() {
            format!(
                "{}$bound_{}",
                source.symbol,
                self.module.next_func_id().index()
            )
        } else {
            format!("{}$fnref_wrap", source.symbol)
        };
        let fid = self.reserve_func(symbol, params, source.return_ty.clone(), span);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// Resolves a `GenericTrait` or `TraitConformance` call to its concrete implementation `FuncId`.
    pub fn resolve_trait_method_func(
        &mut self,
        trait_def: DefId,
        method_def: DefId,
        concrete_self: &Ty,
        type_args: &[Ty],
    ) -> Option<FuncId> {
        self.resolve_trait_call(None, trait_def, method_def, concrete_self, type_args)
    }

    /// A concrete call carries the exact witness selected by the checker.
    /// Only generic and compiler-generated calls need a fresh lookup.
    pub(super) fn resolve_trait_call(
        &mut self,
        selected: Option<finch_sema::ConformanceId>,
        trait_def: DefId,
        method_def: DefId,
        concrete_self: &Ty,
        type_args: &[Ty],
    ) -> Option<FuncId> {
        // Each generic codec operation carries one checked type argument.
        // A malformed call cannot be specialized using a guessed layout.
        if matches!(
            WellKnown::from_def_id(method_def),
            Some(
                WellKnown::EncodeMethod
                    | WellKnown::DecodeMethod
                    | WellKnown::EncoderFieldMethod
                    | WellKnown::DecoderOptionalMethod
                    | WellKnown::RecordDecoderFieldMethod
                    | WellKnown::RecordDecoderRequiredMethod
            )
        ) && type_args.len() != 1
        {
            return None;
        }
        if matches!(concrete_self, Ty::Existential { .. }) {
            return self.request_witness_adapter(concrete_self, trait_def, method_def);
        }
        let witness = match selected {
            Some(id) => {
                let conf = self.package.conformances.get(id.index())?;
                if conf.id != id || conf.trait_def != trait_def {
                    return None;
                }
                finch_sema::traits::match_conformance_head(&conf.target_ty, concrete_self)?;
                Some(conf)
            }
            None => self
                .find_conformance(concrete_self, trait_def)
                .map(|(conf, _)| conf),
        };
        if let Some(conf) = witness {
            let chosen_mdef = self.implementation(conf, method_def).unwrap_or(method_def);

            if conf.is_synthesized
                || (chosen_mdef == method_def
                    && codec_methods::default_method(method_def).is_some())
            {
                return Some(self.request_synthesized_trait_method(
                    trait_def,
                    concrete_self.clone(),
                    chosen_mdef,
                    type_args.to_vec(),
                ));
            }
            if self.has_trait_method_body(chosen_mdef) {
                return Some(self.request_function(
                    chosen_mdef,
                    Some(concrete_self.clone()),
                    type_args.to_vec(),
                ));
            }
        }

        if method_def == WellKnown::EquatableEqualsMethod.def_id()
            && trait_def == WellKnown::Equatable.def_id()
            && concrete_self.is_prelude_enum()
        {
            return Some(self.request_synthesized_trait_method(
                trait_def,
                concrete_self.clone(),
                method_def,
                vec![],
            ));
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

        // A default implementation is callable. A bare requirement has no
        // code and must never turn into a function containing `unreachable`.
        if self.has_trait_method_body(method_def) {
            return Some(self.request_function(
                method_def,
                Some(concrete_self.clone()),
                type_args.to_vec(),
            ));
        }
        None
    }

    fn has_trait_method_body(&self, def: DefId) -> bool {
        self.functions.get(&def).is_some_and(|method| {
            method.body.is_some() || method.kind == FuncKind::SynthesizedTraitMethod
        })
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
                MonoKey::WitnessAdapter {
                    slot, requirement, ..
                } => {
                    self.lower_forwarding_call(
                        item.func_id,
                        MirCallee::DynamicWitness { slot, requirement },
                        Receiver::Witness,
                    );
                }
                MonoKey::FuncRefWrapper {
                    target,
                    receiver_env,
                    ..
                } => {
                    let receiver = if receiver_env.is_some() {
                        Receiver::Captured
                    } else {
                        Receiver::FreeFunction
                    };
                    self.lower_forwarding_call(item.func_id, MirCallee::Direct(target), receiver);
                }
                MonoKey::BuiltinRef {
                    builtin,
                    receiver,
                    type_args,
                    params,
                    ret,
                } => self.lower_builtin_adapter(
                    item.func_id,
                    builtin,
                    receiver,
                    &type_args,
                    params,
                    ret,
                ),
            }
        }
    }

    pub(super) fn build_owner_subst(&self, ty: &Ty) -> HashMap<TypeParamId, Ty> {
        let Some(id) = ty.nominal_def() else {
            return HashMap::new();
        };
        let params = match ty {
            Ty::Struct { .. } => self.structs.get(&id).map(|s| &s.generics),
            Ty::Class { .. } => self.classes.get(&id).map(|c| &c.generics),
            _ => self.enums.get(&id).map(|e| &e.generics),
        };
        let Some(params) = params else {
            return HashMap::new();
        };
        let mut subst = HashMap::with_capacity(params.len());
        let mut bind = |index: usize, arg: &Ty| {
            if let Some(param) = params.get(index) {
                subst.insert(param.id, arg.clone());
            }
        };
        match ty {
            Ty::Struct { args, .. } | Ty::Class { args, .. } | Ty::Enum { args, .. } => {
                for (i, arg) in args.iter().enumerate() {
                    bind(i, arg);
                }
            }
            Ty::Optional(inner) => bind(0, inner),
            Ty::Result { ok, err } => {
                bind(0, ok);
                bind(1, err);
            }
            _ => {}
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
                subst = finch_sema::traits::match_conformance_head(&imp.target_ty, ot)
                    .unwrap_or_default();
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

    fn lower_forwarding_call(&mut self, wrap_fid: FuncId, callee: MirCallee, receiver: Receiver) {
        let template = self.module.functions[wrap_fid.index()].clone();
        let span = template.span;
        let mut b = MirBuilder::new(template);
        b.func_mut().is_cancellable = true;

        // Witnesses receive self directly. Closures receive an environment
        // instead, whose first field holds self for a bound method.
        let mut forward_args = Vec::with_capacity(b.func().params.len());
        for (i, &param) in b.func().params.iter().enumerate() {
            let arg = match (i, &receiver) {
                (0, Receiver::FreeFunction) => continue,
                (0, Receiver::Captured) => Operand::Copy(Place::local(param).class_field(0)),
                _ => Operand::copy_local(param),
            };
            forward_args.push(arg);
        }
        let bb_ok = b.new_block();
        let bb_cancel = b.new_block();
        let dest = if b.func().return_ty.is_void() {
            None
        } else {
            Some(Place::local(LocalId::RETURN_PLACE))
        };
        b.call(
            callee,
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
                self.compare_values(
                    &mut b,
                    Place::local(LocalId::new(1)),
                    Place::local(LocalId::new(2)),
                    &target_ty,
                    None,
                    LocalId::RETURN_PLACE,
                    span,
                );
                b.ret(span);
            }
            Some(WellKnown::Hashable) => {
                self.emit_synth_hashable(&mut b, &target_ty, span);
            }
            Some(WellKnown::Debug) if matches!(target_ty, Ty::Struct { .. } | Ty::Enum { .. }) => {
                self.emit_synth_debug(&mut b, &target_ty, span);
            }
            Some(kind @ (WellKnown::Debug | WellKnown::Display)) => {
                let receiver = Operand::copy_local(LocalId::new(1));
                let rendered = if kind == WellKnown::Debug {
                    self.emit_debug_with_cancel(&mut b, receiver, &target_ty, None, span)
                } else {
                    self.emit_to_string_with_cancel(&mut b, receiver, &target_ty, None, span)
                };
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::move_local(rendered)),
                    span,
                );
                b.ret(span);
            }
            Some(codec @ (WellKnown::Encode | WellKnown::Decode)) => {
                let [format] = type_args.as_slice() else {
                    self.diagnostics.emit(
                        finch_diagnostics::Diagnostic::error(
                            "missing format for synthesized codec",
                        )
                        .with_code("E9001"),
                    );
                    return;
                };
                if matches!(target_ty, Ty::Struct { .. } | Ty::Enum { .. }) {
                    let subst = self.build_owner_subst(&target_ty);
                    let (ok, err) = if codec == WellKnown::Encode {
                        (Ty::Void, WellKnown::EncodeError)
                    } else {
                        (target_ty.clone(), WellKnown::DecodeError)
                    };
                    let ret = Ty::result(ok, Ty::well_known_enum(err, vec![]));
                    let mut lower =
                        FnLowerer::new(self, b, subst, Some(target_ty.clone()), ret, false);
                    if codec == WellKnown::Encode {
                        lower.encode_record(&target_ty, format, span);
                    } else {
                        lower.decode_record(&target_ty, format, span);
                    }
                    let finished = lower.finish();
                    self.module.functions[func_id.index()] = finished;
                    return;
                }
                if codec == WellKnown::Encode {
                    self.emit_synth_encode(&mut b, &target_ty, format, span);
                } else {
                    self.emit_synth_decode(&mut b, &target_ty, format, span);
                }
            }
            Some(WellKnown::Encoder | WellKnown::Decoder | WellKnown::RecordDecoder) if !matches!(&target_ty, Ty::Opaque { def, .. } if *def == trait_def) =>
            {
                // Only the compiler's opaque handles may enter the runtime
                // codec functions. A Finch type can inherit a prelude default.
                self.emit_codec_default(&mut b, &target_ty, method_def, &type_args, span);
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
        on_cancel: Option<BlockId>,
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
                        on_cancel,
                        span,
                    );
                }
            }
            Ty::Array(elem_ty) | Ty::Set(elem_ty) => {
                let item_ty = self.lower_ty(elem_ty);
                let arr_tmp = b.new_temp(MirType::array(item_ty.clone()), None, span);
                let unordered = matches!(val_ty, Ty::Set(_));
                if unordered {
                    let ready = b.new_block();
                    b.call(
                        MirCallee::runtime("rt_set_to_array"),
                        vec![val],
                        Some(Place::local(arr_tmp)),
                        ready,
                        None,
                        None,
                        false,
                        span,
                    );
                    b.switch_to_block(ready);
                } else {
                    b.assign(arr_tmp, Rvalue::Use(val), span);
                }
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
                // A set's members have no stable order. Give each member the
                // same starting state and add its finished word to a wrapping
                // sum. Allocate one scratch Hasher for the entire snapshot.
                let set_hash = unordered.then(|| {
                    let cid = self.ensure_hasher_class();
                    let scratch = b.new_temp(MirType::Class(cid), None, span);
                    b.assign(
                        scratch,
                        Rvalue::AllocClass {
                            class_id: cid,
                            fields: vec![Operand::Const(MirConst::u64(0))],
                        },
                        span,
                    );
                    let sum = b.new_temp(MirType::u64(), None, span);
                    b.assign(sum, Rvalue::Use(Operand::Const(MirConst::u64(0))), span);
                    (scratch, sum)
                });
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
                // Indexed loads return owned elements. Give ARC a slot to
                // release on the back edge or if a user witness cancels.
                let item = b.new_temp(item_ty, None, span);
                b.assign(
                    item,
                    Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
                    span,
                );
                let item_hasher = if let Some((scratch, _)) = set_hash {
                    b.assign(
                        Place::local(scratch).class_field(0),
                        Rvalue::Use(Operand::Copy(Place::local(hasher_local).class_field(0))),
                        span,
                    );
                    scratch
                } else {
                    hasher_local
                };
                self.emit_hash_value(
                    b,
                    item_hasher,
                    Operand::move_local(item),
                    elem_ty,
                    on_cancel,
                    span,
                );
                if let Some((scratch, sum)) = set_hash {
                    let word = super::keys::finish_hash_word(b, scratch, span);
                    b.assign(
                        sum,
                        Rvalue::BinaryOp {
                            op: BinaryOp::WrapAdd,
                            lhs: Operand::copy_local(sum),
                            rhs: Operand::move_local(word),
                        },
                        span,
                    );
                }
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
                if let Some((_, sum)) = set_hash {
                    self.emit_hasher_mix_u64(b, hasher_local, Operand::move_local(sum), span);
                }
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
                    on_cancel,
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
                    let bb_cancel =
                        on_cancel.or_else(|| b.func().is_cancellable.then(|| b.new_block()));
                    b.call(
                        MirCallee::Direct(hfid),
                        vec![val, Operand::copy_local(hasher_local)],
                        None,
                        bb_next,
                        None,
                        bb_cancel,
                        false,
                        span,
                    );
                    if let Some(bb_cancel) = bb_cancel
                        && on_cancel.is_none()
                    {
                        b.switch_to_block(bb_cancel);
                        b.propagate_cancel(span);
                    }
                    b.switch_to_block(bb_next);
                }
            }
        }
    }

    fn emit_synth_encode(&mut self, b: &mut MirBuilder, target_ty: &Ty, enc_ty: &Ty, span: Span) {
        let self_local = LocalId::new(1);
        let enc_local = LocalId::new(2);
        let res_eid = self.ensure_result_enum(
            &Ty::Void,
            &Ty::well_known_enum(WellKnown::EncodeError, vec![]),
        );

        if let Ty::Int(kind) = target_ty {
            self.emit_integer_encode(b, *kind, enc_ty, span);
            return;
        }
        let prim_method = match target_ty {
            Ty::String => Some(WellKnown::EncoderStringMethod.def_id()),
            Ty::Bool => Some(WellKnown::EncoderBooleanMethod.def_id()),
            Ty::Float64 => Some(WellKnown::EncoderFloatMethod.def_id()),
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
                self.reject_encoding(b, "null", span);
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
                let Some(ambig_tag) = self.required_tag(enc_err_eid, "ambiguousNull", span) else {
                    return;
                };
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
            self.reject_encoding(b, "optional payload", span);
            return;
        }

        // The public Encoder trait has no operations for these shapes.
        // Succeeding without writing a value would corrupt the enclosing record.
        let kind = match target_ty {
            Ty::Array(_) => "array",
            Ty::Dict(_, _) => "dictionary",
            _ => "value",
        };
        self.reject_encoding(b, kind, span);
    }

    fn emit_synth_decode(&mut self, b: &mut MirBuilder, target_ty: &Ty, dec_ty: &Ty, span: Span) {
        let dec_local = LocalId::new(1);
        let dec_err_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let res_eid = self.ensure_result_enum(target_ty, &dec_err_ty);

        if let Ty::Int(kind) = target_ty {
            self.emit_integer_decode(b, *kind, dec_ty, res_eid, span);
            return;
        }
        let prim_method = match target_ty {
            Ty::String => Some(WellKnown::DecoderStringMethod.def_id()),
            Ty::Bool => Some(WellKnown::DecoderBooleanMethod.def_id()),
            Ty::Float64 => Some(WellKnown::DecoderFloatMethod.def_id()),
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

        self.codec_error(
            b,
            WellKnown::DecodeError,
            "invalidValue",
            Operand::const_str("cannot decode value"),
            span,
        );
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
            Some(WellKnown::EncoderFloatMethod) => {
                let bb_ok = b.new_block();
                b.call(
                    MirCallee::runtime("rt_codec_enc_float"),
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
            Some(WellKnown::DecoderFloatMethod) => {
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
            let Some(missing_tag) = self.required_tag(dec_err_eid, "missingKey", span) else {
                return;
            };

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
            let Some(missing) = self.required_tag(field_eid, "missing", span) else {
                return;
            };
            let Some(present) = self.required_tag(field_eid, "present", span) else {
                return;
            };

            b.switch_to_block(bb_missing);
            let miss_v = b.new_temp(MirType::Enum(field_eid), None, span);
            b.assign(
                miss_v,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: field_eid,
                        tag: missing,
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
                            tag: present,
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

    pub(super) fn check_res_or_return_err_into(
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

    pub fn emit_to_string_with_cancel(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel_block: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        if matches!(ty, Ty::Float64) || matches!(ty, Ty::Int(k) if !k.is_signed()) {
            return super::formatting::FieldOptions::default().emit(b, op, ty, span);
        }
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
            // These have no Display. Their type name would hide the contents.
            Ty::Array(_) | Ty::Set(_) | Ty::Dict(..) | Ty::Result { .. } => {
                return self.emit_debug_with_cancel(b, op, ty, cancel_block, span);
            }
            _ if ty.is_unicode_scalar() => {
                let scalars = b.new_temp(self.lower_ty(&Ty::array(ty.clone())), None, span);
                b.assign(
                    scalars,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Array(MirType::u32()),
                        operands: vec![op],
                    },
                    span,
                );
                let bb_next = b.new_block();
                b.call(
                    MirCallee::Builtin(finch_abi::builtins::BuiltinId::rt_text_from_scalars),
                    vec![Operand::move_local(scalars)],
                    Some(Place::local(out)),
                    bb_next,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_next);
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
