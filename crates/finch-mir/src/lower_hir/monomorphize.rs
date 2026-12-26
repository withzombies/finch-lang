//! Concrete monomorphization worklist, root discovery (`finch_main` / `@Test` harness),
//! synthesized trait method generation (`Encode`, `Decode`, `Debug`, `Equatable`, `Hashable`),
//! and forwarding adapters for function references and existential witnesses.

use std::collections::{HashMap, HashSet};

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{ConstValue, HirExpr};
use finch_sema::{DefId, FuncKind, HirFunction, Ty, TypeParamId, WellKnown};

use crate::builder::MirBuilder;
use crate::ir::{
    BinaryOp, BlockId, ClassId, ClassKind, FuncId, LocalId, MirCallee, MirFunction, MirType,
    Operand, Place, Rvalue,
};

use super::LowerCtx;
use super::codec_methods;
use super::fn_lower::FnLowerer;
use super::types::{RES_ERR_TAG, RES_OK_TAG};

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
    /// Makes a list or dictionary that the program names as a constant.
    Constant { value: ConstValue, ty: Ty },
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

/// The parameters and the result of a trait method that the compiler writes.
fn synthesized_signature(
    conformance: DefId,
    method: DefId,
    target: Ty,
    type_arg: Option<&Ty>,
) -> (Vec<(&'static str, Ty)>, Ty) {
    use WellKnown::*;
    let type_arg = || type_arg.cloned().unwrap_or(Ty::Void);
    let encoded = Ty::result(Ty::Void, Ty::well_known_enum(EncodeError, vec![]));
    let decoded = |ty| Ty::result(ty, Ty::well_known_enum(DecodeError, vec![]));
    let mut params = vec![("self", target.clone())];
    let result = match WellKnown::from_def_id(conformance) {
        Some(Equatable) => {
            params.push(("other", target));
            Ty::Bool
        }
        Some(Hashable) => {
            params.push(("hasher", Ty::well_known_opaque(Hasher, vec![])));
            Ty::Void
        }
        Some(Debug | Display) => Ty::String,
        Some(Encode) => {
            params.push(("encoder", type_arg()));
            encoded
        }
        Some(Decode) if method == DecodeVisitFieldsMethod.def_id() => {
            params = vec![("visitor", type_arg())];
            Ty::Bool
        }
        Some(Decode) => {
            params = vec![("decoder", type_arg())];
            decoded(target)
        }
        Some(Encoder) => {
            let method = WellKnown::from_def_id(method);
            if matches!(method, Some(EncoderBeginRecordMethod | EncoderFieldMethod)) {
                params.push(("name", Ty::String));
            }
            let value = match method {
                Some(EncoderFieldMethod) => Some(type_arg()),
                Some(EncoderIntegerMethod) => Some(Ty::int()),
                Some(EncoderStringMethod) => Some(Ty::String),
                Some(EncoderBooleanMethod) => Some(Ty::Bool),
                Some(EncoderFloatMethod) => Some(Ty::Float64),
                _ => None,
            };
            params.extend(value.map(|value| ("value", value)));
            encoded
        }
        Some(Decoder) => match WellKnown::from_def_id(method) {
            Some(DecoderRecordMethod) => {
                params.push(("name", Ty::String));
                decoded(Ty::well_known_opaque(RecordDecoder, vec![]))
            }
            Some(DecoderIntegerMethod) => decoded(Ty::int()),
            Some(DecoderStringMethod) => decoded(Ty::String),
            Some(DecoderFloatMethod) => decoded(Ty::Float64),
            Some(DecoderBooleanMethod) => decoded(Ty::Bool),
            Some(DecoderOptionalMethod) => decoded(Ty::Optional(Box::new(type_arg()))),
            _ => Ty::Void,
        },
        Some(RecordDecoder) => {
            params.push(("name", Ty::String));
            if method == RecordDecoderRequiredMethod.def_id() {
                decoded(type_arg())
            } else {
                decoded(Ty::well_known_enum(Field, vec![type_arg()]))
            }
        }
        _ => Ty::Void,
    };
    (params, result)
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
    let written = b.runtime_value(
        symbols::RT_TEST_CASE_PROGRESS,
        vec![Operand::const_i64(index as i64)],
        MirType::Bool,
        span,
    );
    b.branch(Operand::move_local(written), next, done, span);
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
        let mut b = self.take_builder(entry);
        b.func_mut().is_cancellable = true;
        let result = b.new_temp(result_ty, Some("result".into()), span);
        let inspect = b.new_block();
        let cancelled = b.propagate_cancel_block(span);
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
        b.switch_to_block(inspect);
        let Some(error_ty) = error_ty else {
            b.return_value(Operand::const_i64(0), span);
            self.module.functions[entry.index()] = b.finish();
            return;
        };
        let success = b.new_block();
        let failure = b.new_block();
        let reported = b.new_block();
        let tag = b.tag(result, span);
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(RES_OK_TAG), success)],
            failure,
            span,
        );

        b.switch_to_block(success);
        b.return_value(Operand::const_i64(0), span);

        b.switch_to_block(failure);
        let text = self.emit_report_with_cancel(
            &mut b,
            Operand::payload(result, RES_ERR_TAG),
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
        b.return_value(Operand::const_i64(1), span);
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
        b.set(passed_count, Operand::const_i64(0), Span::DUMMY);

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
            Rvalue::binary(
                BinaryOp::Gt,
                Operand::copy_local(selected),
                Operand::const_i64(count as i64),
            ),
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
            b.branch(Operand::copy_local(serial), bb_record, bb_banner, span);
            b.switch_to_block(bb_record);
            record_progress(&mut b, index, bb_banner, done, span);

            b.switch_to_block(bb_banner);
            let banner = b.save_as(
                "test_name",
                Operand::const_str(format!("test {name} ...")),
                MirType::String,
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
            let next_cnt = b.compute(
                MirType::i64(),
                Rvalue::binary(
                    BinaryOp::Add,
                    Operand::copy_local(passed_count),
                    Operand::const_i64(1),
                ),
                span,
            );
            b.set(passed_count, Operand::move_local(next_cnt), span);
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
        b.branch(Operand::copy_local(serial), bb_record, summary, Span::DUMMY);
        b.switch_to_block(bb_record);
        record_progress(&mut b, count, done, done, Span::DUMMY);

        // Print summary count.
        b.switch_to_block(summary);
        let summary_hdr = b.save(
            Operand::const_str("tests passed:"),
            MirType::String,
            Span::DUMMY,
        );
        b.call_next(
            MirCallee::runtime(symbols::RT_PRINT_STR),
            vec![Operand::move_local(summary_hdr)],
            None,
            Span::DUMMY,
        );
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
        b.set(LocalId::RETURN_PLACE, Operand::const_void(), Span::DUMMY);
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

        let symbol = format!(
            "synth${}${}${}${}",
            self.mangle_ty(&target_ty),
            self.package.def_name(trait_def),
            self.package.def_name(method_def),
            self.fresh_synthetic_id()
        );
        let requirement = if self.lists_fields(method_def) {
            WellKnown::DecodeVisitFieldsMethod.def_id()
        } else {
            method_def
        };
        let (params, result) =
            synthesized_signature(trait_def, requirement, target_ty, type_args.first());
        let params = params
            .into_iter()
            .map(|(name, ty)| (Some(name.into()), self.lower_ty(&ty), Span::DUMMY))
            .collect();
        let ret_ty = self.lower_ty(&result);

        let fid = self.reserve_func(symbol, params, ret_ty, Span::DUMMY);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    /// The function that makes a constant and puts it into its slot. Equal
    /// constants of one type share it.
    pub(super) fn request_constant(&mut self, value: &ConstValue, ty: &Ty, span: Span) -> FuncId {
        let key = MonoKey::Constant {
            value: value.clone(),
            ty: ty.clone(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return fid;
        }
        let symbol = format!("constant${}", self.fresh_synthetic_id());
        let fid = self.reserve_func(symbol, Vec::new(), MirType::Void, span);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        fid
    }

    fn lower_constant_maker(&mut self, id: FuncId, value: &ConstValue, ty: Ty) {
        let mut b = self.take_builder(id);
        b.func_mut().is_cancellable = false;
        let span = b.func().span;
        let mut fl = FnLowerer::new(self, b, HashMap::new(), None, Ty::Void, false);
        let made = fl.lower_expr(&HirExpr::build_const(value, ty.clone(), span));
        let ty = fl.lower_ty(&ty);
        let made = fl.b.save(made, ty, span);
        let slot = Operand::const_i64(id.index() as i64);
        let args = vec![slot, Operand::move_local(made)];
        fl.emit_runtime_call(symbols::RT_CONSTANT_KEEP, args, None, span);
        fl.b.return_value(Operand::const_void(), span);
        let func = fl.b.finish();
        self.module.functions[id.index()] = func;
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
        // Defer reading `target`'s signature until `drain_worklist` runs
        // `lower_forwarding_call`, because `target` may currently be swapped
        // out by `take_builder` while lowering itself (or a nested closure).
        let span = actor_site.unwrap_or(Span::DUMMY);
        let fid = self.reserve_func("", Vec::new(), MirType::Void, span);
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
                    | WellKnown::DecodeVisitFieldsMethod
                    | WellKnown::FieldVisitorFieldMethod
                    | WellKnown::EncoderFieldMethod
                    | WellKnown::DecoderOptionalMethod
                    | WellKnown::RecordDecoderFieldMethod
                    | WellKnown::RecordDecoderRequiredMethod
            )
        ) && type_args.len() != 1
        {
            return None;
        }
        // The table of a box has the methods of its own bounds. Any other
        // trait has an implementation for the box, as for other types.
        if let Ty::Existential { traits, .. } = concrete_self
            && self.witness_bounds(traits).contains(&trait_def)
        {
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

        // Types of the prelude and the runtime have these implementations
        // without a declaration.
        let built_in = match WellKnown::from_def_id(trait_def) {
            Some(WellKnown::Equatable) => {
                method_def == WellKnown::EquatableEqualsMethod.def_id()
                    && concrete_self.is_prelude_enum()
            }
            Some(WellKnown::Display) => concrete_self.is_prelude_error(),
            Some(WellKnown::Debug) => concrete_self.is_prelude_enum() || concrete_self.is_range(),
            Some(WellKnown::Encoder | WellKnown::Decoder | WellKnown::RecordDecoder) => {
                matches!(concrete_self, Ty::Opaque { def, .. } if *def == trait_def)
            }
            Some(WellKnown::Encode | WellKnown::Decode) => matches!(
                concrete_self,
                Ty::Int(_)
                    | Ty::Bool
                    | Ty::String
                    | Ty::Float64
                    | Ty::Optional(_)
                    | Ty::Array(_)
                    | Ty::Dict(_, _)
            ),
            _ => false,
        };
        if built_in {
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
            self.current_function = self.module.functions[item.func_id.index()].span;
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
                MonoKey::Constant { value, ty } => {
                    self.lower_constant_maker(item.func_id, &value, ty);
                }
                MonoKey::WitnessAdapter {
                    slot, requirement, ..
                } => {
                    let b = self.take_builder(item.func_id);
                    self.lower_forwarding_call(
                        item.func_id,
                        b,
                        MirCallee::DynamicWitness { slot, requirement },
                        Receiver::Witness,
                    );
                }
                MonoKey::FuncRefWrapper {
                    target,
                    receiver_env,
                    actor_site,
                } => {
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
                        format!("{}$bound_{}", source.symbol, item.func_id.index())
                    } else {
                        format!("{}$fnref_wrap", source.symbol)
                    };
                    let b = MirBuilder::new(MirFunction::new(
                        item.func_id,
                        symbol,
                        params,
                        source.return_ty.clone(),
                        span,
                    ));
                    let receiver = if receiver_env.is_some() {
                        Receiver::Captured
                    } else {
                        Receiver::FreeFunction
                    };
                    self.lower_forwarding_call(
                        item.func_id,
                        b,
                        MirCallee::Direct(target),
                        receiver,
                    );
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
        let args = match ty {
            Ty::Struct { args, .. } | Ty::Class { args, .. } | Ty::Enum { args, .. } => {
                args.iter().collect()
            }
            Ty::Optional(some) => vec![some.as_ref()],
            Ty::Result { ok, err } => vec![ok.as_ref(), err.as_ref()],
            _ => Vec::new(),
        };
        let params = params.iter().map(|param| param.id);
        params.zip(args.into_iter().cloned()).collect()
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

    fn lower_forwarding_call(
        &mut self,
        wrap_fid: FuncId,
        mut b: MirBuilder,
        callee: MirCallee,
        receiver: Receiver,
    ) {
        let span = b.func().span;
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
            b.set(LocalId::RETURN_PLACE, Operand::const_void(), span);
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
        let mut b = self.take_builder(func_id);
        let span = b.func().span;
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
            Some(WellKnown::Display) if target_ty.is_prelude_error() => {
                self.emit_error_description(&mut b, &target_ty, span);
            }
            Some(WellKnown::Debug) if target_ty.is_range() => {
                self.emit_range_debug(&mut b, &target_ty, span);
            }
            Some(kind @ (WellKnown::Debug | WellKnown::Display)) => {
                let receiver = Operand::copy_local(LocalId::new(1));
                let rendered = if kind == WellKnown::Debug {
                    self.emit_debug_with_cancel(&mut b, receiver, &target_ty, None, span)
                } else {
                    self.emit_to_string_with_cancel(&mut b, receiver, &target_ty, None, span)
                };
                b.return_value(Operand::move_local(rendered), span);
            }
            // Only a synthesized `decode` comes with a list of its fields.
            Some(WellKnown::Decode)
                if method_def == WellKnown::DecodeVisitFieldsMethod.def_id() =>
            {
                self.emit_codec_default(&mut b, &target_ty, method_def, &type_args, span);
            }
            Some(codec @ (WellKnown::Encode | WellKnown::Decode)) => {
                let [format] = type_args.as_slice() else {
                    self.emit_internal_error("missing format for synthesized codec", span);
                    return;
                };
                if matches!(target_ty, Ty::Struct { .. } | Ty::Enum { .. }) {
                    let subst = self.build_owner_subst(&target_ty);
                    let (ok, err) = if codec == WellKnown::Encode {
                        (Ty::Void, WellKnown::EncodeError)
                    } else {
                        (target_ty.clone(), WellKnown::DecodeError)
                    };
                    let visits = self.lists_fields(method_def);
                    let ret = if visits {
                        Ty::Bool
                    } else {
                        Ty::result(ok, Ty::well_known_enum(err, vec![]))
                    };
                    let mut lower =
                        FnLowerer::new(self, b, subst, Some(target_ty.clone()), ret, false);
                    if visits {
                        lower.visit_fields(&target_ty, format, span);
                    } else if codec == WellKnown::Encode {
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
            Some(WellKnown::Encoder | WellKnown::Decoder | WellKnown::RecordDecoder) => {
                self.emit_runtime_codec_method(&mut b, method_def, &type_args, span);
            }
            _ => {
                b.return_value(Operand::const_void(), span);
            }
        }

        self.module.functions[func_id.index()] = b.finish();
    }
}
