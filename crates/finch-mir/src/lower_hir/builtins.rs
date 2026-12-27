//! Calls to functions and methods that the compiler implements.
//!
//! The front end identifies each operation by declaration. It has already
//! packed variadic arguments. Ordinary calls and optional chains share this
//! dispatch after receiver evaluation.

use finch_abi::builtins::BuiltinId;
use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::updates::{Operands, UpdateKind};
use finch_sema::{DefId, HirExpr, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::hashing::hasher_state;
use super::search::Search;
use crate::ir::{
    BinaryOp, BlockId, ClassId, LocalId, LocalKind, MirConst, MirType, Operand, Place, Rvalue,
    UnaryOp,
};

mod calls;
mod collections;
mod combinators;
mod integers;
mod locks;
mod reads;
mod scopes;
mod sort;
mod streams;

pub(super) use sort::Order;

impl FnLowerer<'_, '_> {
    /// Lowers a `WellKnown` call with an already-evaluated optional receiver.
    pub(super) fn lower_well_known_call(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let first = self.b.func().locals.len();
        let result = self.lower_well_known(wk, eval_rec, args, type_args, ret_ty, span);
        self.end_temporaries(first, &result, span);
        result
    }

    /// End what the call kept for itself: receivers, closures, arguments and
    /// an acquired value. A closure owns its captures. If it stayed until the
    /// function returned, so would every object that it uses. In a loop the
    /// next turn would release them, and for `scoped(acquire:)` that is too
    /// late: nothing may happen between an acquisition and its exit action.
    fn end_temporaries(&mut self, first: usize, result: &Operand, span: Span) {
        if !self.is_live() {
            return;
        }
        let kept = match result {
            Operand::Copy(place) | Operand::Move(place) => Some(place.local),
            Operand::Const(_) => None,
        };
        let locals = &self.b.func().locals;
        let ended: Vec<_> = (first..locals.len())
            .rev()
            .filter(|&index| {
                let local = &locals[index];
                local.kind == LocalKind::Temp && local.ty.needs_arc(&self.ctx.module)
            })
            .map(|index| LocalId::new(index as u32))
            .filter(|&local| Some(local) != kept && !self.is_kept_part(local))
            .collect();
        for local in ended {
            self.b.storage_dead(local, span);
        }
    }

    fn lower_well_known(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        if let Some(search) = Search::for_method(wk) {
            return self.lower_search(search, eval_rec, args, ret_ty, span);
        }
        let result = if let Some(symbol) = calls::plain(wk) {
            let receiver = eval_rec.into_iter().map(|(value, _)| value).collect();
            self.eval_call(wk, receiver, args)
                .map(|operands| self.call_runtime(symbol, operands, ret_ty, span))
        } else if let Some(receiver) = eval_rec {
            self.lower_method(wk, receiver, args, ret_ty, span)
        } else {
            self.lower_function(wk, args, type_args, ret_ty, span)
        };
        // Without a result the arguments diverged or the call was reported.
        result.unwrap_or_else(Operand::const_void)
    }

    fn lower_method(
        &mut self,
        wk: WellKnown,
        (value, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        if let Some(kind) = UpdateKind::of_method(wk) {
            return Some(self.lower_update(kind, value, ret_ty, &Operands::Values(args), span));
        }
        if let Some(symbol) = streams::operation(wk) {
            return self.lower_stream_operation(wk, symbol, (value, ty), args, ret_ty, span);
        }
        match wk {
            OptionalMapMethod
            | OptionalAndThenMethod
            | OptionalUnwrapOrMethod
            | ResultMapMethod
            | ResultMapErrorMethod
            | ResultAndThenMethod
            | ResultUnwrapOrMethod
            | ResultOkMethod
            | ResultErrMethod => self.lower_combinator(wk, (value, ty), args, ret_ty, span),
            RangeContainsMethod | RangeExactCountMethod => {
                self.lower_range_query(false, (value, ty), args, ret_ty, span)
            }
            ClosedRangeContainsMethod | ClosedRangeExactCountMethod => {
                self.lower_range_query(true, (value, ty), args, ret_ty, span)
            }
            MutexReadMethod | MutexUpdateMethod | MutexWithLockMethod => {
                self.lower_mutex_method(wk, (value, ty), args, ret_ty, span)
            }
            SemaphoreWithPermitMethod
            | SemaphoreWithPermitWithinMethod
            | SemaphoreTryWithPermitMethod => {
                self.lower_with_permit(wk, (value, ty), args, ret_ty, span)
            }
            SemaphoreTryAcquireMethod => self.lower_try_acquire(value, ret_ty, span),
            ScopeSpawnMethod => {
                if self.ctx.last_spawns.contains(&span) {
                    self.emit_runtime_call(RT_SCOPE_HOLD_NEXT, vec![value.clone()], None, span);
                }
                self.lower_publication(RT_SCOPE_SPAWN, value, args, ret_ty, span)
            }
            ScopeServeMethod => self.lower_publication(RT_SERVICE_SERVE, value, args, ret_ty, span),
            ServiceCallMethod => self.lower_publication(RT_SERVICE_CALL, value, args, ret_ty, span),
            ChannelSendMethod => self.lower_publication(RT_CHANNEL_SEND, value, args, ret_ty, span),
            ArrayStreamMethod
            | SetStreamMethod
            | RangeStreamMethod
            | ClosedRangeStreamMethod
            | StreamStreamMethod => Some(self.open_stream(value, &ty, span)),
            ArrayParMapMethod | ArrayParMapOrderedMethod => {
                let mut operands = self.eval_all(vec![value], args)?;
                let ordered = wk == ArrayParMapOrderedMethod;
                operands.insert(2, Operand::const_bool(ordered));
                Some(self.call_runtime(RT_ARRAY_PAR_MAP, operands, ret_ty, span))
            }
            ArrayCursorInMethod => {
                self.eval_all(Vec::new(), args)?;
                let cursor = self.open_position(value, &ty, None, span);
                Some(Operand::move_local(cursor))
            }
            DictGetDefaultMethod => self.lower_dict_get_default(value, args, ret_ty, span),
            DictMapValuesMethod => self.lower_dict_map_values((value, &ty), args, ret_ty, span),
            DictFilterMethod | SetFilterMethod => self.lower_table_filter((value, &ty), args, span),
            SetIsSupersetOfMethod => {
                let mut operands = self.eval_all(vec![value], args)?;
                operands.reverse();
                Some(self.call_runtime(RT_SET_IS_SUBSET, operands, ret_ty, span))
            }
            StringNormalizedMethod => {
                let form = self.save_expr(args.first()?)?;
                let form = Rvalue::Discriminant(Place::local(form));
                let form = self.b.compute(MirType::u8(), form, span);
                let operands = vec![value, Operand::move_local(form)];
                Some(self.call_runtime(RT_STRING_NORMALIZE, operands, ret_ty, span))
            }
            StringSliceUtf8Method => {
                let range = self.save_expr(args.first()?)?;
                let operands = vec![value, Operand::field(range, 0), Operand::field(range, 1)];
                Some(self.call_runtime(RT_STRING_SLICE_UTF8, operands, ret_ty, span))
            }
            Utf8ViewToArrayMethod
            | Utf16ViewToArrayMethod
            | Utf32ViewToArrayMethod
            | ScalarViewToArrayMethod => {
                let view = self.ctx.lower_ty(&ty);
                let view = self.b.save(value, view, span);
                let string = Operand::field(view, 0);
                let symbol = match wk {
                    Utf16ViewToArrayMethod => {
                        let units = BuiltinId::rt_text_utf16_units;
                        let ty = self.lower_ty(ret_ty);
                        return Some(self.unicode_call(units, string, ty, span));
                    }
                    Utf8ViewToArrayMethod => RT_STRING_UTF8_TO_ARRAY,
                    _ => RT_STRING_SCALARS_TO_ARRAY,
                };
                Some(self.call_runtime(symbol, vec![string], ret_ty, span))
            }
            UnicodeScalarValueMethod => {
                let value = Rvalue::int_cast(64, true, value);
                let value = self.b.compute(MirType::i64(), value, span);
                Some(Operand::move_local(value))
            }
            Float64ToBitsMethod => Some(self.unary(UnaryOp::FloatToBits, value, ret_ty, span)),
            HasherCombineMethod => {
                let input = args.first()?;
                let item = self.eval(input)?;
                let ty = self.resolve_ty(&input.ty);
                self.hash_into(value, item, &ty, span);
                Some(Operand::const_void())
            }
            HasherFinishMethod => {
                let class = self.ctx.ensure_hasher_class();
                let hasher = self.b.save(value, MirType::Class(class), span);
                // Without the keyed hash, a program could work out the seed.
                let state = vec![Operand::Copy(hasher_state(hasher))];
                let word = self
                    .b
                    .runtime_value(RT_HASH_WORD, state, MirType::u64(), span);
                let word = Rvalue::int_cast(64, true, Operand::move_local(word));
                let hash = self.b.compute(MirType::i64(), word, span);
                Some(Operand::move_local(hash))
            }
            ListenerConnectionsMethod => {
                let class_id = self.ctx.ensure_listener_box_class();
                let listener = self.allocate(class_id, vec![value], span);
                let symbol = RT_LISTENER_CONNECTIONS_STREAM;
                Some(self.call_runtime(symbol, vec![listener], ret_ty, span))
            }
            _ => match &ty {
                Ty::Int(kind) => self.lower_integer_method(wk, value, *kind, args, ret_ty, span),
                Ty::Array(element) => {
                    self.lower_array_method(wk, (value, element), args, ret_ty, span)
                }
                _ => {
                    self.emit_internal_error(format!("no intrinsic lowering for {wk:?}"), span);
                    None
                }
            },
        }
    }

    fn lower_function(
        &mut self,
        wk: WellKnown,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        match wk {
            Print => self.lower_print(args.first()?, span),
            Assert | Precondition => self.lower_assert(args, wk == Assert, span),
            WithScope => self.lower_with_scope(args.first()?, ret_ty, span),
            Scoped | ScopedAcquire => self.lower_scoped_call(args, ret_ty, span),
            SyncWithLocks2 | SyncWithLocks3 | SyncWithLocks4 | SyncWithLocks5 | SyncWithLocks6
            | SyncWithLocks7 | SyncWithLocks8 | SyncWithLocks9 | SyncWithLocks10 => {
                self.lower_with_locks(args, ret_ty, span)
            }
            TasksSleep | TasksYieldNow => {
                let operands = self.eval_call(wk, vec![Operand::NULL], args)?;
                let symbol = if wk == TasksSleep {
                    RT_SLEEP_MS
                } else {
                    RT_YIELD_NOW
                };
                Some(self.call_runtime(symbol, operands, ret_ty, span))
            }
            TasksWithPoolLimit | TasksWithPoolHandle => {
                self.lower_with_pool(wk == TasksWithPoolLimit, args, ret_ty, span)
            }
            // Like a child task, but without a scope to name.
            TestAfterwards => {
                self.lower_publication(RT_TEST_AFTERWARDS, Operand::NULL, args, ret_ty, span)
            }
            RangePosition | RangeValue => {
                let [arg] = args else { return None };
                let walks = wk == RangePosition;
                let element = self.resolve_ty(if walks { &arg.ty } else { ret_ty });
                let Ty::Int(kind) = element else {
                    self.emit_internal_error("only a range of integers has positions", span);
                    return None;
                };
                let value = self.eval(arg)?;
                Some(Operand::move_local(if walks {
                    self.range_position(value, kind, span)
                } else {
                    self.range_value(value, kind, span)
                }))
            }
            StreamsChain => self.join_streams(RT_STREAM_CHAIN, args, ret_ty, span),
            StreamsMerge => self.join_streams(RT_STREAM_MERGE_TWO, args, ret_ty, span),
            StreamsZip => self.join_streams(RT_STREAM_ZIP, args, ret_ty, span),
            StreamsMergeCollection => self.merge_all(args.first()?, ret_ty, span),
            StreamsWorklistDedup => {
                if let Ty::Fn { ret, .. } = self.resolve_ty(&args.get(1)?.ty) {
                    self.ctx.lower_key_type(&ret);
                }
                // The runtime takes the key function after both limits.
                let mut operands = self.eval_all(Vec::new(), args)?;
                operands.get_mut(1..4)?.rotate_left(1);
                Some(self.call_runtime(RT_STREAM_WORKLIST, operands, ret_ty, span))
            }
            Float64FromBitsMethod => {
                let bits = self.eval(args.first()?)?;
                Some(self.unary(UnaryOp::BitsToFloat, bits, ret_ty, span))
            }
            StringFromScalarsMethod => {
                let scalars = self.eval(args.first()?)?;
                let make = BuiltinId::rt_text_from_scalars;
                Some(self.unicode_call(make, scalars, MirType::String, span))
            }
            UnicodeScalarFromIntMethod => Some(self.scalar_from_int(args.first()?, span)),
            SetCtor => {
                let ty = self.lower_ty(ret_ty);
                Some(Operand::move_local(self.b.save(
                    Operand::empty(ty.clone()),
                    ty,
                    span,
                )))
            }
            SetFromMethod => self.lower_set_from(args.first()?, ret_ty, span),
            JsonEncode => Some(self.lower_json_encode(args, type_args, ret_ty, span)),
            JsonDecode => Some(self.lower_json_decode(args, type_args, ret_ty, span)),
            JsonDecodeInt => Some(self.lower_json_decode(args, &[Ty::int()], ret_ty, span)),
            JsonErrorPlace => {
                let error = self.eval(args.first()?)?;
                Some(self.lower_json_error_place(error, span))
            }
            JsonQuote => Some(self.lower_json_quote(args, span)),
            Service => {
                let mailbox = vec![Operand::const_i64(64)];
                Some(self.call_runtime(RT_SERVICE_NEW, mailbox, ret_ty, span))
            }
            Mutex => self.lower_mutex_init(args.first()?, span),
            Hasher => {
                let class_id = self.ctx.ensure_hasher_class();
                let zero = vec![Operand::const_u64(0)];
                let start = self
                    .b
                    .runtime_value(RT_HASH_WORD, zero, MirType::u64(), span);
                Some(self.allocate(class_id, vec![Operand::move_local(start)], span))
            }
            // The non-callable IDs also describe types, traits and methods
            // supplied by witnesses. Getting one here indicates a bad HIR call.
            _ => {
                self.emit_internal_error(format!("no intrinsic lowering for {wk:?}"), span);
                None
            }
        }
    }

    fn unary(&mut self, op: UnaryOp, operand: Operand, ret_ty: &Ty, span: Span) -> Operand {
        let ty = self.lower_ty(ret_ty);
        let value = Rvalue::UnaryOp { op, operand };
        Operand::move_local(self.b.compute(ty, value, span))
    }

    fn allocate(&mut self, class_id: ClassId, fields: Vec<Operand>, span: Span) -> Operand {
        let value = Rvalue::AllocClass { class_id, fields };
        Operand::move_local(self.b.compute(MirType::Class(class_id), value, span))
    }

    /// Nested element witnesses can call Finch code. A cancellation there
    /// must unwind the same scopes as a direct call to that witness.
    fn hash_into(&mut self, hasher: Operand, value: Operand, ty: &Ty, span: Span) {
        let class = self.ctx.ensure_hasher_class();
        let hasher = self.b.save(hasher, MirType::Class(class), span);
        let state = hasher_state(hasher);
        let cancel = self.cleanup_edge(span);
        self.ctx
            .emit_hash_value(&mut self.b, &state, value, ty, cancel, span);
    }

    /// `T.zero()` of a type that has one.
    pub(super) fn zero_value(&mut self, ty: &Ty, span: Span) -> Operand {
        match ty {
            Ty::Float64 => Operand::Const(MirConst::Float64(0.0_f64.to_bits())),
            Ty::Int(kind) => Operand::Const(MirConst::Int {
                value: 0,
                bits: kind.bits(),
                signed: kind.is_signed(),
            }),
            _ => self.operator_call(
                WellKnown::Zero,
                WellKnown::ZeroZeroMethod,
                ty,
                Vec::new(),
                ty,
                span,
            ),
        }
    }

    /// Primitive operations and iteration can lower directly without a witness.
    pub fn try_lower_builtin_trait_call(
        &mut self,
        trait_def: DefId,
        method_def: DefId,
        concrete_self: &Ty,
        call_args: &[Operand],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let wk_trait = WellKnown::from_def_id(trait_def)?;
        match wk_trait {
            WellKnown::Display => {
                if matches!(
                    concrete_self,
                    Ty::Never
                        | Ty::Int(_)
                        | Ty::Bool
                        | Ty::String
                        | Ty::Float64
                        | Ty::Opaque { .. }
                ) && (concrete_self.is_unicode_scalar()
                    || !matches!(concrete_self, Ty::Opaque { .. }))
                    && let Some(arg0) = call_args.first()
                {
                    let s = self.emit_to_string(arg0.clone(), concrete_self, span);
                    return Some(Operand::move_local(s));
                }
                None
            }
            WellKnown::Debug => {
                let value = call_args.first()?.clone();
                Some(Operand::move_local(self.emit_debug_string(
                    value,
                    concrete_self,
                    span,
                )))
            }
            WellKnown::Equatable if method_def == WellKnown::EquatableEqualsMethod.def_id() => {
                let [lhs, rhs] = call_args else { return None };
                if !concrete_self.has_scalar_equality()
                    && !matches!(
                        concrete_self,
                        Ty::String
                            | Ty::Void
                            | Ty::Never
                            | Ty::Optional(_)
                            | Ty::Result { .. }
                            | Ty::Array(_)
                            | Ty::Set(_)
                            | Ty::Dict(_, _)
                            | Ty::Tuple(_)
                    )
                {
                    return None;
                }
                Some(Operand::move_local(self.lower_value_equality(
                    concrete_self,
                    (lhs.clone(), span),
                    (rhs.clone(), span),
                    span,
                )))
            }
            WellKnown::Zero => finch_sema::operators::builtin(wk_trait, concrete_self)
                .then(|| self.zero_value(concrete_self, span)),
            WellKnown::Addable
            | WellKnown::Additive
            | WellKnown::Multiplicative
            | WellKnown::Divisible
            | WellKnown::Remainder => {
                let op = finch_sema::operators::of_method(WellKnown::from_def_id(method_def)?)?;
                let [lhs, rhs] = call_args else { return None };
                finch_sema::operators::builtin(wk_trait, concrete_self).then(|| {
                    let sides = ((lhs.clone(), span), (rhs.clone(), span));
                    self.lower_eager_binary(
                        op,
                        sides.0,
                        sides.1,
                        concrete_self,
                        concrete_self,
                        span,
                    )
                })
            }
            WellKnown::Signed if method_def == WellKnown::SignedNegatedMethod.def_id() => {
                let [operand] = call_args else { return None };
                if !matches!(concrete_self, Ty::Int(_) | Ty::Float64) {
                    return None;
                }
                let negation = Rvalue::UnaryOp {
                    op: UnaryOp::Neg,
                    operand: operand.clone(),
                };
                let ty = self.lower_ty(concrete_self);
                Some(Operand::move_local(self.b.compute(ty, negation, span)))
            }
            WellKnown::Comparable if method_def == WellKnown::ComparableCompareMethod.def_id() => {
                let [lhs, rhs] = call_args else { return None };
                self.builtin_ordering(concrete_self, lhs, rhs, span)
                    .map(Operand::move_local)
            }
            WellKnown::Hashable => {
                if call_args.len() >= 2
                    && matches!(
                        concrete_self,
                        Ty::Int(_)
                            | Ty::Bool
                            | Ty::String
                            | Ty::Float64
                            | Ty::Void
                            | Ty::Never
                            | Ty::Tuple(_)
                            | Ty::Array(_)
                            | Ty::Set(_)
                            | Ty::Optional(_)
                    )
                {
                    self.hash_into(
                        call_args[1].clone(),
                        call_args[0].clone(),
                        concrete_self,
                        span,
                    );
                    return Some(Operand::const_void());
                }
                None
            }
            WellKnown::Sequence | WellKnown::Iterable | WellKnown::Cursor => self
                .lower_iteration_call(wk_trait, method_def, concrete_self, call_args, ret_ty, span),
            _ => None,
        }
    }
}
