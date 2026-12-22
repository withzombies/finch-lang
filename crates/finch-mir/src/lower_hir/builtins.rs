//! Standard library & prelude intrinsic lowering (`WellKnown` functions and methods)
//! mapped onto `finch_abi::symbols::RT_*` C ABI helpers and structured MIR control flow.
//!
//! The front end identifies each operation by declaration. Ordinary calls
//! and optional chains share the same dispatch after receiver evaluation.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{DefId, HirExpr, HirExprKind, Ty, WellKnown};

use crate::builder::{AcquireSpec, MirBuilder, ScopedSpec};
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, HandoffMeta, HandoffMode, LocalId, MirCallee, MirConst,
    MirType, Operand, Place, Rvalue, TrapReason, UnaryOp,
};

use super::fn_lower::{CleanupFrame, FnLowerer};
use super::search::Search;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

mod sort;

struct IndexedLoop {
    index: LocalId,
    header: BlockId,
    done: BlockId,
}

#[derive(Clone, Copy)]
enum ArrayTransform {
    Map,
    Filter,
    CompactMap,
    FlatMap,
}

#[derive(Clone, Copy)]
enum ArrayTest {
    Contains,
    ContainsWhere,
    AllSatisfy,
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    pub(super) fn array_append(
        &mut self,
        array: Operand,
        element: Operand,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        let mty = self.lower_ty(ty);
        let out = self.b.new_temp(mty, Some("arr_appended".into()), span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_PUSH,
            vec![array, element, Operand::Const(MirConst::NullPtr)],
            Some(Place::local(out)),
            span,
        );
        Operand::move_local(out)
    }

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
        if let Some(search) = Search::for_method(wk) {
            return self.lower_search(search, eval_rec, args, ret_ty, span);
        }
        match wk {
            // ---- Prelude ----
            WellKnown::Print => self.lower_print(args, span),
            WellKnown::Assert => self.lower_assert(args, true, span),
            WellKnown::Precondition => self.lower_assert(args, false, span),
            WellKnown::WithScope => self.lower_with_scope(args, ret_ty, span),
            WellKnown::Scoped => self.lower_scoped_call(false, args, ret_ty, span),
            WellKnown::ScopedAcquire => self.lower_scoped_call(true, args, ret_ty, span),
            WellKnown::DefaultValueMethod => self
                .builtin_default(&self.resolve_ty(ret_ty), span)
                .unwrap_or_else(|| {
                    self.internal_error_operand("invalid Default receiver", ret_ty, span)
                }),

            // ---- Optional & Result combinators ----
            WellKnown::OptionalMapMethod => {
                self.lower_optional_combinator(eval_rec, args, ret_ty, OptComb::Map, span)
            }
            WellKnown::OptionalAndThenMethod => {
                self.lower_optional_combinator(eval_rec, args, ret_ty, OptComb::AndThen, span)
            }
            WellKnown::OptionalUnwrapOrMethod => {
                self.lower_optional_combinator(eval_rec, args, ret_ty, OptComb::UnwrapOr, span)
            }
            WellKnown::ResultMapMethod => {
                self.lower_result_combinator(eval_rec, args, ret_ty, ResComb::Map, span)
            }
            WellKnown::ResultMapErrorMethod => {
                self.lower_result_combinator(eval_rec, args, ret_ty, ResComb::MapError, span)
            }
            WellKnown::ResultAndThenMethod => {
                self.lower_result_combinator(eval_rec, args, ret_ty, ResComb::AndThen, span)
            }
            WellKnown::ResultUnwrapOrMethod => {
                self.lower_result_combinator(eval_rec, args, ret_ty, ResComb::UnwrapOr, span)
            }
            WellKnown::ResultOkMethod => {
                self.lower_result_to_optional(eval_rec, true, ret_ty, span)
            }
            WellKnown::ResultErrMethod => {
                self.lower_result_to_optional(eval_rec, false, ret_ty, span)
            }
            WellKnown::HasherCombineMethod => self.lower_hasher_combine(eval_rec, args, span),
            WellKnown::HasherFinishMethod => self.lower_hasher_finish(eval_rec, span),

            // ---- Integer checked & saturating arithmetic ----
            WellKnown::IntCheckedAddMethod => {
                self.lower_checked_int_op(eval_rec, args, ret_ty, CheckedOp::Add, span)
            }
            WellKnown::IntCheckedSubMethod => {
                self.lower_checked_int_op(eval_rec, args, ret_ty, CheckedOp::Sub, span)
            }
            WellKnown::IntCheckedMulMethod => {
                self.lower_checked_int_op(eval_rec, args, ret_ty, CheckedOp::Mul, span)
            }
            WellKnown::IntSatNegMethod
            | WellKnown::IntSatAbsMethod
            | WellKnown::IntSatDivMethod
            | WellKnown::IntSatPowMethod => {
                self.lower_saturating_extra(wk, eval_rec, args, ret_ty, span)
            }
            WellKnown::IntSatAddMethod => {
                self.lower_saturating_int_op(eval_rec, args, CheckedOp::Add, span)
            }
            WellKnown::IntSatSubMethod => {
                self.lower_saturating_int_op(eval_rec, args, CheckedOp::Sub, span)
            }
            WellKnown::IntSatMulMethod => {
                self.lower_saturating_int_op(eval_rec, args, CheckedOp::Mul, span)
            }

            // ---- String methods ----
            WellKnown::StringNormalizedMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.normalized receiver",
                        ret_ty,
                        span,
                    );
                };
                let form_op = self.lower_expr(&args[0]);
                let form_mty = self.lower_ty(&args[0].ty);
                let form_tmp = self.b.new_temp(form_mty, None, span);
                self.b.assign(form_tmp, Rvalue::Use(form_op), span);
                let form_tag = self.b.new_temp(MirType::u8(), None, span);
                self.b
                    .assign(form_tag, Rvalue::Discriminant(Place::local(form_tmp)), span);
                let out = self
                    .b
                    .new_temp(MirType::String, Some("norm_str".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STRING_NORMALIZE,
                    vec![rec, Operand::move_local(form_tag)],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringPrefixMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.prefix receiver",
                        ret_ty,
                        span,
                    );
                };
                let n = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_PREFIX,
                    vec![rec, n],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringSliceUtf8Method => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.slice(utf8:) receiver",
                        ret_ty,
                        span,
                    );
                };
                let range_op = self.lower_expr(&args[0]);
                let range_mty = self.lower_ty(&args[0].ty);
                let range_tmp = self.b.new_temp(range_mty, None, span);
                self.b.assign(range_tmp, Rvalue::Use(range_op), span);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, Some("sliced".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STRING_SLICE_UTF8,
                    vec![
                        rec,
                        Operand::Copy(Place::local(range_tmp).field(0)),
                        Operand::Copy(Place::local(range_tmp).field(1)),
                    ],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }

            WellKnown::StringFromUtf8Method => {
                let bytes_op = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, Some("utf8_str".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STRING_FROM_UTF8_ARRAY,
                    vec![bytes_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringFromUtf8LossyMethod => {
                let bytes_op = self.lower_expr(&args[0]);
                let out = self
                    .b
                    .new_temp(MirType::String, Some("utf8_lossy".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STRING_FROM_UTF8_LOSSY_ARRAY,
                    vec![bytes_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }

            // ---- Array & Dict methods ----
            WellKnown::ArrayAppendingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Array.appending receiver",
                        ret_ty,
                        span,
                    );
                };
                let elem = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.array_append(rec, elem, ret_ty, span)
            }
            WellKnown::ArrayForEachMethod => self.lower_array_for_each(eval_rec, args, span),
            WellKnown::ArrayMapMethod => {
                self.lower_array_transform(ArrayTransform::Map, eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayFilterMethod => {
                self.lower_array_transform(ArrayTransform::Filter, eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayContainsMethod => {
                self.lower_array_test(ArrayTest::Contains, eval_rec, args, span)
            }
            WellKnown::ArrayContainsWhereMethod => {
                self.lower_array_test(ArrayTest::ContainsWhere, eval_rec, args, span)
            }
            WellKnown::ArrayParMapMethod => {
                self.lower_array_par_map_rt(eval_rec, args, false, ret_ty, span)
            }
            WellKnown::ArrayParMapOrderedMethod => {
                self.lower_array_par_map_rt(eval_rec, args, true, ret_ty, span)
            }
            WellKnown::ArrayParEachMethod => self.lower_array_par_each_rt(eval_rec, args, span),
            WellKnown::ArrayParReduceMethod => {
                self.lower_par_reduce_rt(eval_rec, args, false, ret_ty, span)
            }
            WellKnown::DictRemovingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Dict.removing receiver",
                        ret_ty,
                        span,
                    );
                };
                let key = self.lower_expr(&args[0]);
                let mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(mty, None, span);
                self.emit_runtime_call(
                    symbols::RT_DICT_REMOVE,
                    vec![rec, key],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }

            // ---- Atomic ----
            WellKnown::AtomicReadMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Atomic.read receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_ATOMIC_READ,
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::AtomicAddMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Atomic.add receiver",
                        ret_ty,
                        span,
                    );
                };
                let delta = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_ATOMIC_ADD,
                    vec![rec, delta],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::AtomicFetchAddMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Atomic.fetchAdd receiver",
                        ret_ty,
                        span,
                    );
                };
                let delta = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_ATOMIC_FETCH_ADD,
                    vec![rec, delta],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }

            // ---- Mutex & sync.withLocks ----
            WellKnown::MutexReadMethod => self.lower_mutex_read(eval_rec, ret_ty, span),
            WellKnown::MutexUpdateMethod => self.lower_mutex_update(eval_rec, args, ret_ty, span),
            WellKnown::MutexWithLockMethod => {
                self.lower_mutex_with_lock(eval_rec, args, ret_ty, span)
            }
            WellKnown::MutexUnlockMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Mutex.unlock receiver",
                        ret_ty,
                        span,
                    );
                };
                let mutex_mty = self.ctx.lower_ty(&rec_ty);
                let mtmp = self.b.new_temp(mutex_mty, Some("mutex".into()), span);
                self.b.assign(mtmp, Rvalue::Use(rec), span);
                self.emit_runtime_call(
                    symbols::RT_MUTEX_UNLOCK,
                    vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    None,
                    span,
                );
                Operand::const_void()
            }
            WellKnown::SyncWithLocks2
            | WellKnown::SyncWithLocks3
            | WellKnown::SyncWithLocks4
            | WellKnown::SyncWithLocks5
            | WellKnown::SyncWithLocks6
            | WellKnown::SyncWithLocks7
            | WellKnown::SyncWithLocks8
            | WellKnown::SyncWithLocks9
            | WellKnown::SyncWithLocks10 => self.lower_sync_with_locks(args, ret_ty, span),

            // ---- Semaphore ----
            WellKnown::SemaphoreAcquireMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Semaphore.acquire receiver",
                        ret_ty,
                        span,
                    );
                };
                let bb_ok = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
                    vec![rec],
                    None,
                    bb_ok,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                Operand::const_void()
            }
            WellKnown::SemaphoreTryAcquireMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Semaphore.tryAcquire receiver",
                        ret_ty,
                        span,
                    );
                };
                let raw = self.b.new_temp(MirType::u8(), None, span);
                self.emit_runtime_call(
                    symbols::RT_SEMAPHORE_TRY_ACQUIRE,
                    vec![rec],
                    Some(Place::local(raw)),
                    span,
                );
                let out_mty = self.lower_ty(ret_ty);
                if let MirType::Enum(eid) = out_mty {
                    let Some(granted) = self.ctx.required_tag(eid, "granted", span) else {
                        return Operand::const_void();
                    };
                    let Some(busy) = self.ctx.required_tag(eid, "busy", span) else {
                        return Operand::const_void();
                    };
                    let out = self.b.new_temp(MirType::Enum(eid), None, span);
                    let bb_g = self.b.new_block();
                    let bb_b = self.b.new_block();
                    let bb_join = self.b.new_block();
                    self.b
                        .switch_int(Operand::move_local(raw), vec![(1, bb_g)], bb_b, span);
                    self.b.switch_to_block(bb_g);
                    self.b.assign(
                        out,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: eid,
                                tag: granted,
                            },
                            operands: Vec::new(),
                        },
                        span,
                    );
                    self.b.goto(bb_join, span);
                    self.b.switch_to_block(bb_b);
                    self.b.assign(
                        out,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: eid,
                                tag: busy,
                            },
                            operands: Vec::new(),
                        },
                        span,
                    );
                    self.b.goto(bb_join, span);
                    self.b.switch_to_block(bb_join);
                    return Operand::move_local(out);
                }
                Operand::move_local(raw)
            }
            WellKnown::SemaphoreReleaseMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Semaphore.release receiver",
                        ret_ty,
                        span,
                    );
                };
                self.emit_runtime_call(symbols::RT_SEMAPHORE_RELEASE, vec![rec], None, span);
                Operand::const_void()
            }
            WellKnown::SemaphoreWithPermitMethod => {
                self.lower_semaphore_with_permit(eval_rec, args, ret_ty, false, span)
            }
            WellKnown::SemaphoreTryWithPermitMethod => {
                self.lower_semaphore_with_permit(eval_rec, args, ret_ty, true, span)
            }

            // ---- Scope / Service / Channel / Tasks / Streams / IO ----
            WellKnown::ScopeSpawnMethod => {
                if self.ctx.last_spawns.contains(&span)
                    && let Some((scope, _)) = &eval_rec
                {
                    let scope = scope.clone();
                    self.emit_runtime_call(symbols::RT_SCOPE_HOLD_NEXT, vec![scope], None, span);
                }
                self.lower_publication(symbols::RT_SCOPE_SPAWN, eval_rec, args, ret_ty, span)
            }
            WellKnown::ScopeServeMethod => {
                self.lower_publication(symbols::RT_SERVICE_SERVE, eval_rec, args, ret_ty, span)
            }
            WellKnown::ServiceCallMethod => {
                self.lower_publication(symbols::RT_SERVICE_CALL, eval_rec, args, ret_ty, span)
            }
            WellKnown::ChannelSendMethod => {
                self.lower_publication(symbols::RT_CHANNEL_SEND, eval_rec, args, ret_ty, span)
            }
            WellKnown::ChannelRecvMethod => self.lower_channel_recv(eval_rec, ret_ty, span),
            WellKnown::TasksSleep => {
                let ms = self.lower_expr(&args[0]);
                let bb_ok = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::runtime(symbols::RT_SLEEP_MS),
                    vec![Operand::Const(MirConst::NullPtr), ms],
                    None,
                    bb_ok,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                Operand::const_void()
            }
            WellKnown::TasksYieldNow => {
                let bb_ok = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::runtime(symbols::RT_YIELD_NOW),
                    vec![Operand::Const(MirConst::NullPtr)],
                    None,
                    bb_ok,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                Operand::const_void()
            }
            wk @ (WellKnown::SignalRegister
            | WellKnown::TaskScopedBind
            | WellKnown::TaskScopedRead) => {
                let mut operands = Vec::with_capacity(2);
                for arg in args {
                    operands.push(self.lower_expr(arg));
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                }
                let ty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(ty, Some("scoped_value".into()), span);
                let symbol = if wk == WellKnown::SignalRegister {
                    symbols::RT_SIGNAL_REGISTER
                } else if wk == WellKnown::TaskScopedBind {
                    symbols::RT_TASK_BIND
                } else {
                    symbols::RT_TASK_READ
                };
                self.emit_runtime_call(symbol, operands, Some(Place::local(out)), span);
                Operand::move_local(out)
            }
            WellKnown::StreamFromPull => {
                let mut callbacks = Vec::new();
                for arg in args {
                    callbacks.push(self.lower_expr(arg));
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                }
                let ty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(ty, Some("pull_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_FROM_PULL,
                    callbacks,
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::RangeContainsMethod
            | WellKnown::ClosedRangeContainsMethod
            | WellKnown::RangeExactCountMethod
            | WellKnown::ClosedRangeExactCountMethod => {
                self.lower_range_query(wk, eval_rec, args, ret_ty, span)
            }
            WellKnown::TasksWithTimeout => {
                self.lower_task_boundary(symbols::RT_SCOPE_WITH_TIMEOUT, args, ret_ty, span)
            }
            WellKnown::TasksWithCancellation => self.lower_task_boundary(
                symbols::RT_TASKS_WITH_CANCELLATION_RUN,
                args,
                ret_ty,
                span,
            ),
            WellKnown::TasksParRace => self.lower_tasks_par_race(args, ret_ty, span),
            WellKnown::PoolLimitMethod => {
                let Some((rec, _)) = eval_rec else {
                    return Operand::const_i64(0);
                };
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("pool_limit".into()), span);
                self.emit_runtime_call(
                    symbols::RT_POOL_LIMIT,
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::TasksWithPoolLimit => self.lower_tasks_with_pool(args, true, ret_ty, span),
            WellKnown::TasksWithPoolHandle => self.lower_tasks_with_pool(args, false, ret_ty, span),
            WellKnown::CancellationCancelMethod => {
                if let Some((rec, _)) = eval_rec {
                    self.emit_runtime_call(symbols::RT_CANCELLATION_CANCEL, vec![rec], None, span);
                }
                Operand::const_void()
            }
            WellKnown::CancellationIsCancelledMethod => {
                let Some((rec, _)) = eval_rec else {
                    return Operand::const_bool(false);
                };
                let out = self
                    .b
                    .new_temp(MirType::Bool, Some("is_cancelled".into()), span);
                self.emit_runtime_call(
                    symbols::RT_CANCELLATION_IS_CANCELLED,
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamsMerge
            | WellKnown::StreamsChain
            | WellKnown::StreamsZip
            | WellKnown::StreamsMergeCollection
            | WellKnown::StreamsWorklist
            | WellKnown::StreamsWorklistDedup
            | WellKnown::ArrayStreamMethod
            | WellKnown::SetStreamMethod
            | WellKnown::RangeStreamMethod
            | WellKnown::ClosedRangeStreamMethod
            | WellKnown::StreamStreamMethod
            | WellKnown::StreamBufferMethod
            | WellKnown::StreamLatestMethod
            | WellKnown::ArrayBufferMethod
            | WellKnown::ArrayLatestMethod
            | WellKnown::StreamToArrayMethod
            | WellKnown::StreamMapMethod
            | WellKnown::StreamFilterMethod
            | WellKnown::StreamBatchedMethod
            | WellKnown::StreamParMapMethod
            | WellKnown::StreamParMapOrderedMethod
            | WellKnown::StreamTryMapMethod
            | WellKnown::StreamTryParMapMethod
            | WellKnown::StreamTryParMapOrderedMethod
            | WellKnown::StreamParEachMethod
            | WellKnown::FeederPushMethod
            | WellKnown::FeederPushAllMethod
            | WellKnown::FeederCloseMethod => {
                self.lower_stream_builtin(wk, eval_rec, args, ret_ty, span)
            }
            WellKnown::StreamParReduceMethod => {
                self.lower_par_reduce_rt(eval_rec, args, true, ret_ty, span)
            }

            // ---- Extended Numeric Methods (`305..=309`) ----
            WellKnown::IntCheckedDivMethod => {
                self.lower_int_checked_div(eval_rec, args, ret_ty, span)
            }
            WellKnown::IntAbsMethod => self.lower_int_abs(eval_rec, span),
            WellKnown::IntMinMethod => self.lower_int_min_max(eval_rec, args, true, span),
            WellKnown::IntMaxMethod => self.lower_int_min_max(eval_rec, args, false, span),
            WellKnown::IntClampedToMethod => self.lower_int_clamped(eval_rec, args, span),
            WellKnown::Float64ToBitsMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Float64.toBits receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::u64(), None, span);
                self.b.assign(
                    out,
                    Rvalue::UnaryOp {
                        op: UnaryOp::FloatToBits,
                        operand: rec,
                    },
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::Float64FromBitsMethod => {
                let bits = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Float64, None, span);
                self.b.assign(
                    out,
                    Rvalue::UnaryOp {
                        op: UnaryOp::BitsToFloat,
                        operand: bits,
                    },
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::Float64IsNaNMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Float64.isNaN receiver",
                        ret_ty,
                        span,
                    );
                };
                self.lower_float64_classify(rec, "isNaN", span)
            }
            WellKnown::Float64IsInfiniteMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Float64.isInfinite receiver",
                        ret_ty,
                        span,
                    );
                };
                self.lower_float64_classify(rec, "isInfinite", span)
            }
            WellKnown::Float64IsFiniteMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Float64.isFinite receiver",
                        ret_ty,
                        span,
                    );
                };
                self.lower_float64_classify(rec, "isFinite", span)
            }
            WellKnown::Float64IsSignNegativeMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Float64.isSignNegative receiver",
                        ret_ty,
                        span,
                    );
                };
                self.lower_float64_classify(rec, "isSignNegative", span)
            }

            // ---- Extended String & View Methods (`225..=240`) ----
            WellKnown::StringSuffixMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.suffix receiver",
                        ret_ty,
                        span,
                    );
                };
                let n = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_SUFFIX,
                    vec![rec, n],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringDropFirstMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.dropFirst receiver",
                        ret_ty,
                        span,
                    );
                };
                let n = if let Some(a) = args.first() {
                    self.lower_expr(a)
                } else {
                    Operand::const_i64(1)
                };
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_drop_first",
                    vec![rec, n],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringDropLastMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.dropLast receiver",
                        ret_ty,
                        span,
                    );
                };
                let n = if let Some(a) = args.first() {
                    self.lower_expr(a)
                } else {
                    Operand::const_i64(1)
                };
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_drop_last",
                    vec![rec, n],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringHasPrefixMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.hasPrefix receiver",
                        ret_ty,
                        span,
                    );
                };
                let needle = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_string_has_prefix",
                    vec![rec, needle],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringHasSuffixMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.hasSuffix receiver",
                        ret_ty,
                        span,
                    );
                };
                let needle = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_string_has_suffix",
                    vec![rec, needle],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringContainsMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.contains receiver",
                        ret_ty,
                        span,
                    );
                };
                let needle = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_string_contains",
                    vec![rec, needle],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringByteOffsetOfMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.byteOffset receiver",
                        ret_ty,
                        span,
                    );
                };
                let needle = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_string_byte_offset_of",
                    vec![rec, needle],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringTrimmedMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.trimmed receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_trimmed",
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringLowercasedMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.lowercased receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_lowercased",
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringUppercasedMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.uppercased receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_uppercased",
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringReplacingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.replacing receiver",
                        ret_ty,
                        span,
                    );
                };
                let target = self.lower_expr(&args[0]);
                let repl = self.lower_expr(&args[1]);
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_replacing",
                    vec![rec, target, repl],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringSplitSeparatorMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.split receiver",
                        ret_ty,
                        span,
                    );
                };
                let sep = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_string_split",
                    vec![rec, sep],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringLinesMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.lines receiver",
                        ret_ty,
                        span,
                    );
                };
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call("rt_string_lines", vec![rec], Some(Place::local(out)), span);
                Operand::move_local(out)
            }
            WellKnown::StringRepeatingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing String.repeating receiver",
                        ret_ty,
                        span,
                    );
                };
                let n = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_string_repeating",
                    vec![rec, n],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StringFromScalarsMethod => {
                let scalars = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.unicode_call(
                    finch_abi::builtins::BuiltinId::rt_text_from_scalars,
                    scalars,
                    MirType::String,
                    span,
                )
            }
            WellKnown::UnicodeScalarFromIntMethod => self.scalar_from_int(&args[0], span),
            WellKnown::UnicodeScalarValueMethod => {
                let Some((scalar, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing UnicodeScalar receiver",
                        ret_ty,
                        span,
                    );
                };
                let out = self.b.new_temp(MirType::i64(), None, span);
                self.b.assign(
                    out,
                    Rvalue::UnaryOp {
                        op: UnaryOp::IntCast {
                            to_bits: 64,
                            to_signed: true,
                        },
                        operand: scalar,
                    },
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::Utf8ViewToArrayMethod
            | WellKnown::Utf16ViewToArrayMethod
            | WellKnown::Utf32ViewToArrayMethod
            | WellKnown::ScalarViewToArrayMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing string view receiver",
                        ret_ty,
                        span,
                    );
                };
                let view_mty = self.ctx.lower_ty(&rec_ty);
                let view_tmp = self.b.new_temp(view_mty, None, span);
                self.b.assign(view_tmp, Rvalue::Use(rec), span);
                let string = Operand::Copy(Place::local(view_tmp).field(0));
                let out_mty = self.lower_ty(ret_ty);
                if wk == WellKnown::Utf16ViewToArrayMethod {
                    return self.unicode_call(
                        finch_abi::builtins::BuiltinId::rt_text_utf16_units,
                        string,
                        out_mty,
                        span,
                    );
                }
                let out = self.b.new_temp(out_mty, None, span);
                let symbol = if wk == WellKnown::Utf8ViewToArrayMethod {
                    "rt_string_utf8_to_array"
                } else {
                    "rt_string_scalars_to_array"
                };
                self.emit_runtime_call(symbol, vec![string], Some(Place::local(out)), span);
                Operand::move_local(out)
            }

            // ---- Extended Array Methods (`245..=264`) ----
            WellKnown::ArrayGetMethod => self.lower_array_get(eval_rec, args, ret_ty, span),
            WellKnown::ArraySliceMethod => self.lower_array_slice(eval_rec, args, ret_ty, span),
            WellKnown::ArrayAppendingContentsOfMethod => {
                self.lower_array_appending_contents_of(eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayInsertingAtMethod => {
                self.lower_array_inserting_at(eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayRemovingAtMethod => {
                self.lower_array_removing_at(eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayRemovingFirstMethod => {
                self.lower_array_removing_end(eval_rec, true, ret_ty, span)
            }
            WellKnown::ArrayRemovingLastMethod => {
                self.lower_array_removing_end(eval_rec, false, ret_ty, span)
            }
            WellKnown::ArrayReplacingAtWithMethod => {
                self.lower_array_replacing_at(eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayReversedMethod => self.lower_array_reversed(eval_rec, ret_ty, span),
            WellKnown::ArraySortedMethod => self.lower_array_sorted(eval_rec, None, span),
            WellKnown::ArraySortedByMethod => self.lower_array_sorted(eval_rec, args.first(), span),
            WellKnown::ArrayCompactMapMethod => {
                self.lower_array_transform(ArrayTransform::CompactMap, eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayFlatMapMethod => {
                self.lower_array_transform(ArrayTransform::FlatMap, eval_rec, args, ret_ty, span)
            }
            WellKnown::ArrayReduceMethod => self.lower_array_reduce(eval_rec, args, ret_ty, span),
            WellKnown::ArrayEnumeratedMethod => self.lower_array_enumerated(eval_rec, ret_ty, span),
            WellKnown::ArrayAllSatisfyMethod => {
                self.lower_array_test(ArrayTest::AllSatisfy, eval_rec, args, span)
            }
            WellKnown::ArrayJoinMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Array.join receiver",
                        ret_ty,
                        span,
                    );
                };
                let sep = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::String, None, span);
                self.emit_runtime_call(
                    "rt_array_join_strings",
                    vec![rec, sep],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::ArrayCursorInMethod => self.lower_array_cursor(eval_rec, args, span),

            // ---- Extended Dictionary / Map Methods (`270..=277`) ----
            WellKnown::DictContainsKeyMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Dict.containsKey receiver",
                        ret_ty,
                        span,
                    );
                };
                let key = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_dict_contains_key",
                    vec![rec, key],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::DictGetDefaultMethod => {
                self.lower_dict_get_default(eval_rec, args, ret_ty, span)
            }
            WellKnown::DictInsertingForKeyMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Dict.inserting receiver",
                        ret_ty,
                        span,
                    );
                };
                let val = self.lower_expr(&args[0]);
                let key = self.lower_expr(&args[1]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    symbols::RT_DICT_INSERT,
                    vec![rec, key, val, Operand::Const(MirConst::NullPtr)],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::DictMergingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Dict.merging receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_dict_merge",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::DictMapValuesMethod | WellKnown::DictFilterMethod => {
                self.lower_dict_transform(wk, eval_rec, args, ret_ty, span)
            }
            WellKnown::DictKeysMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand("missing Dict.keys receiver", ret_ty, span);
                };
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_dict_keys_array",
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::DictValuesMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Dict.values receiver",
                        ret_ty,
                        span,
                    );
                };
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_dict_values_array",
                    vec![rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }

            // ---- Extended Set Methods (`205..=206`, `285..=295`) ----
            WellKnown::SetCtor => {
                let out_mty = self.lower_ty(ret_ty);
                let out = self
                    .b
                    .new_temp(out_mty.clone(), Some("empty_set".into()), span);
                self.b.assign(
                    out,
                    Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(out_mty))),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetFromMethod => self.lower_set_from(args, ret_ty, span),
            WellKnown::SetContainsMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.contains receiver",
                        ret_ty,
                        span,
                    );
                };
                let elem = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    symbols::RT_SET_CONTAINS,
                    vec![rec, elem],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetInsertingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.inserting receiver",
                        ret_ty,
                        span,
                    );
                };
                let elem = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    symbols::RT_SET_INSERT,
                    vec![rec, elem, Operand::Const(MirConst::NullPtr)],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetRemovingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.removing receiver",
                        ret_ty,
                        span,
                    );
                };
                let elem = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    symbols::RT_SET_REMOVE,
                    vec![rec, elem],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetUnionMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand("missing Set.union receiver", ret_ty, span);
                };
                let other = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_set_union",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetIntersectionMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.intersection receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_set_intersection",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetSubtractingMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.subtracting receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_set_subtracting",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetSymmetricDifferenceMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.symmetricDifference receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call(
                    "rt_set_symmetric_difference",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetIsSubsetOfMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.isSubset receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_set_is_subset",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetIsSupersetOfMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.isSuperset receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_set_is_subset",
                    vec![other, rec],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetIsDisjointWithMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.isDisjoint receiver",
                        ret_ty,
                        span,
                    );
                };
                let other = self.lower_expr(&args[0]);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    "rt_set_is_disjoint",
                    vec![rec, other],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::SetToArrayMethod => {
                let Some((rec, _)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Set.toArray receiver",
                        ret_ty,
                        span,
                    );
                };
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty, None, span);
                self.emit_runtime_call("rt_set_to_array", vec![rec], Some(Place::local(out)), span);
                Operand::move_local(out)
            }
            WellKnown::FileOpenMethod
            | WellKnown::FileOpenReadOnlyMethod
            | WellKnown::FileReadLineMethod
            | WellKnown::FileReadAllMethod
            | WellKnown::FileWriteAllMethod
            | WellKnown::FileWriteBytesMethod
            | WellKnown::FileReaderMethod
            | WellKnown::FileCloseMethod
            | WellKnown::ReaderReadLineMethod
            | WellKnown::ReaderReadBytesMethod
            | WellKnown::UdpBind
            | WellKnown::UdpConnect
            | WellKnown::UdpLocal
            | WellKnown::UdpPeer
            | WellKnown::UdpSend
            | WellKnown::UdpSendTo
            | WellKnown::UdpReceive
            | WellKnown::UdpClose
            | WellKnown::SocketConnectMethod
            | WellKnown::SocketConnectHostMethod
            | WellKnown::SocketPeerEndpointMethod
            | WellKnown::SocketReadMethod
            | WellKnown::SocketReadByteMethod
            | WellKnown::SocketReadLineMethod
            | WellKnown::SocketWriteAllMethod
            | WellKnown::SocketWriteBytesMethod
            | WellKnown::SocketCloseMethod
            | WellKnown::ListenerBindMethod
            | WellKnown::ListenerAcceptMethod
            | WellKnown::ListenerLocalPortMethod
            | WellKnown::ListenerConnectionsMethod
            | WellKnown::ListenerCloseMethod => {
                self.lower_io_builtin(wk, eval_rec, args, ret_ty, span)
            }

            // ---- Codecs (`json`) ----
            WellKnown::JsonEncode => self.lower_json_encode(args, type_args, ret_ty, span),
            WellKnown::JsonDecode | WellKnown::JsonDecodeIgnoringUnknownKeys => {
                self.lower_json_decode(args, type_args, ret_ty, span)
            }
            WellKnown::JsonDecodeInt => self.lower_json_decode(args, &[Ty::int()], ret_ty, span),
            WellKnown::JsonQuote => self.lower_json_quote(args, span),

            WellKnown::Atomic => {
                self.lower_handle_init(symbols::RT_ATOMIC_NEW, "atomic", args, ret_ty, span)
            }
            WellKnown::Semaphore => {
                self.lower_handle_init(symbols::RT_SEMAPHORE_NEW, "sem", args, ret_ty, span)
            }
            WellKnown::PoolCtor => {
                self.lower_handle_init(symbols::RT_POOL_NEW, "pool", args, ret_ty, span)
            }
            WellKnown::Service => self.new_handle(
                symbols::RT_SERVICE_NEW,
                "service",
                vec![Operand::const_i64(64)],
                ret_ty,
                span,
            ),
            WellKnown::Cancellation => self.new_handle(
                symbols::RT_CANCELLATION_NEW,
                "cancellation",
                Vec::new(),
                ret_ty,
                span,
            ),
            WellKnown::Mutex => self.lower_mutex_init(args, ret_ty, span),
            WellKnown::Hasher => self.lower_hasher_init(span),

            // The non-callable IDs also describe types, traits and methods
            // supplied by witnesses. Getting one here indicates a bad HIR call.
            _ => self.internal_error_operand(
                format!("no intrinsic lowering for {wk:?}"),
                ret_ty,
                span,
            ),
        }
    }

    fn lower_handle_init(
        &mut self,
        symbol: &str,
        name: &str,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let [input] = args else {
            return self.internal_error_operand(
                format!("missing initial value for {name}"),
                ret_ty,
                span,
            );
        };
        let value = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        self.new_handle(symbol, name, vec![value], ret_ty, span)
    }

    fn new_handle(
        &mut self,
        symbol: &str,
        name: &str,
        operands: Vec<Operand>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(ty, Some(name.into()), span);
        self.emit_runtime_call(symbol, operands, Some(Place::local(out)), span);
        Operand::move_local(out)
    }

    fn lower_mutex_init(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let [input] = args else {
            return self.internal_error_operand("missing initial Mutex payload", ret_ty, span);
        };
        let init = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        let elem_mty = self.lower_ty(&input.ty);
        let lock_ptr = self
            .b
            .new_temp(MirType::RawPtr, Some("mutex_lock".into()), span);
        self.emit_runtime_call(
            symbols::RT_MUTEX_NEW,
            vec![Operand::const_i64(0)],
            Some(Place::local(lock_ptr)),
            span,
        );
        let cid = self.ctx.ensure_mutex_box_class(elem_mty);
        let out = self
            .b
            .new_temp(MirType::Class(cid), Some("mutex".into()), span);
        self.b.assign(
            out,
            Rvalue::AllocClass {
                class_id: cid,
                fields: vec![Operand::move_local(lock_ptr), init],
            },
            span,
        );
        Operand::move_local(out)
    }

    fn lower_hasher_init(&mut self, span: Span) -> Operand {
        let cid = self.ctx.ensure_hasher_class();
        let out = self
            .b
            .new_temp(MirType::Class(cid), Some("hasher".into()), span);
        self.b.assign(
            out,
            Rvalue::AllocClass {
                class_id: cid,
                fields: vec![Operand::Const(MirConst::Int {
                    value: 0xcbf2_9ce4_8422_2325,
                    bits: 64,
                    signed: false,
                })],
            },
            span,
        );
        Operand::move_local(out)
    }

    /// Direct and generic calls use the same built-in `Default` witnesses.
    /// User-defined types must dispatch to their own implementation.
    fn builtin_default(&mut self, ty: &Ty, span: Span) -> Option<Operand> {
        match ty {
            Ty::Optional(_) => Some(self.lower_nil(ty, span)),
            Ty::Int(_)
            | Ty::Float64
            | Ty::Bool
            | Ty::String
            | Ty::Array(_)
            | Ty::Dict(_, _)
            | Ty::Set(_) => {
                let mty = self.ctx.lower_ty(ty);
                Some(self.ctx.default_const_operand(&mty))
            }
            _ => None,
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
            WellKnown::DefaultTrait if method_def == WellKnown::DefaultValueMethod.def_id() => {
                self.builtin_default(concrete_self, span)
            }
            WellKnown::Display => {
                if matches!(
                    concrete_self,
                    Ty::Int(_) | Ty::Bool | Ty::String | Ty::Float64 | Ty::Opaque { .. }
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

    // -----------------------------------------------------------------------
    // Prelude Implementations (`print`, `assert`, `precondition`, `withScope`, `scoped`)
    // -----------------------------------------------------------------------

    fn lower_print(&mut self, args: &[HirExpr], span: Span) -> Operand {
        let Some(arg) = args.first() else {
            return Operand::const_void();
        };
        let val = self.lower_expr(arg);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arg_ty = self.resolve_ty(&arg.ty);
        match &arg_ty {
            Ty::Int(kind) if kind.is_signed() => {
                let i64_op = if kind.bits() == 64 {
                    val
                } else {
                    let cast = self.b.new_temp(MirType::i64(), None, span);
                    self.b.assign(
                        cast,
                        Rvalue::UnaryOp {
                            op: UnaryOp::IntCast {
                                to_bits: 64,
                                to_signed: true,
                            },
                            operand: val,
                        },
                        span,
                    );
                    Operand::move_local(cast)
                };
                self.emit_runtime_call(symbols::RT_PRINT_I64, vec![i64_op], None, span);
            }
            Ty::Int(kind) => {
                let u64_op = if kind.bits() == 64 {
                    val
                } else {
                    let cast = self.b.new_temp(MirType::u64(), None, span);
                    self.b.assign(
                        cast,
                        Rvalue::UnaryOp {
                            op: UnaryOp::IntCast {
                                to_bits: 64,
                                to_signed: false,
                            },
                            operand: val,
                        },
                        span,
                    );
                    Operand::move_local(cast)
                };
                self.emit_runtime_call(symbols::RT_PRINT_U64, vec![u64_op], None, span);
            }
            Ty::Float64 => {
                self.emit_runtime_call(symbols::RT_PRINT_F64, vec![val], None, span);
            }
            Ty::Bool => {
                self.emit_runtime_call(symbols::RT_PRINT_BOOL, vec![val], None, span);
            }
            Ty::String => {
                self.emit_runtime_call(symbols::RT_PRINT_STR, vec![val], None, span);
            }
            _ => {
                let str_local = self.emit_to_string(val, &arg_ty, span);
                self.emit_runtime_call(
                    symbols::RT_PRINT_STR,
                    vec![Operand::move_local(str_local)],
                    None,
                    span,
                );
            }
        }
        Operand::const_void()
    }

    /// Lowers `assert` (traps only when `options.debug_assertions == true`, ALWAYS evaluates condition once!)
    /// and `precondition` (always traps on `false`).
    fn lower_assert(&mut self, args: &[HirExpr], is_assert: bool, span: Span) -> Operand {
        let Some(cond_expr) = args.first() else {
            return Operand::const_void();
        };
        // CRITICAL: ALWAYS evaluate argument(s) once even when `debug_assertions == false`!
        let cond_val = self.lower_expr(cond_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let msg_val = args.get(1).map(|m| self.lower_expr(m));
        if !self.is_live() {
            return Operand::const_void();
        }

        if is_assert && !self.ctx.options.debug_assertions {
            let _ = (cond_val, msg_val);
            return Operand::const_void();
        }

        let bb_ok = self.b.new_block();
        let bb_fail = self.b.new_block();
        self.b.switch_int(cond_val, vec![(1, bb_ok)], bb_fail, span);

        self.b.switch_to_block(bb_fail);
        let sym = if is_assert {
            symbols::RT_ASSERT_FAIL
        } else {
            symbols::RT_PRECONDITION_FAIL
        };
        let reason = if is_assert {
            TrapReason::AssertionFailed
        } else {
            TrapReason::PreconditionFailed
        };
        if let Some(mop) = msg_val {
            let mtmp = self.b.new_temp(MirType::String, None, span);
            self.b.assign(mtmp, Rvalue::Use(mop), span);
            let mptr = self.b.new_temp(MirType::RawPtr, None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_BYTES_PTR,
                vec![Operand::copy_local(mtmp)],
                Some(Place::local(mptr)),
                span,
            );
            let mlen = self.b.new_temp(MirType::i64(), None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_BYTE_LEN,
                vec![Operand::copy_local(mtmp)],
                Some(Place::local(mlen)),
                span,
            );
            let bb_trap = self.b.new_block();
            self.b.call(
                MirCallee::runtime(sym),
                vec![
                    Operand::move_local(mptr),
                    Operand::move_local(mlen),
                    Operand::Const(MirConst::NullPtr),
                    Operand::const_i64(0),
                    Operand::Const(MirConst::Int {
                        value: i128::from(span.start.raw()),
                        bits: 32,
                        signed: false,
                    }),
                ],
                None,
                bb_trap,
                None,
                None,
                false,
                span,
            );
            self.b.switch_to_block(bb_trap);
        } else {
            // The runtime already names the failed check and its line.
            self.emit_assert_fail_call(sym, String::new(), span);
        }
        self.b.trap(reason, span);

        self.b.switch_to_block(bb_ok);
        Operand::const_void()
    }

    /// An ordinary exit waits for all children. Cancellation during that wait
    /// discards the saved result and continues with the caller's outer cleanup.
    fn lower_with_scope(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let scope_ty = self.lower_ty(&Ty::well_known_opaque(WellKnown::Scope, vec![]));
        let scope_local = self.b.new_temp(scope_ty, Some("scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local });

        let res_mty = self.lower_ty(ret_ty);
        let result_op = if let Some(body_expr) = args.first() {
            // Always invoke the `withScope { scope in ... }` closure via `MirCallee::Closure`
            // so `return` and `?` inside the closure return into `withScope`'s result rather
            // than escaping out of the enclosing function.
            super::waits::last_spawns(body_expr, &mut self.ctx.last_spawns);
            let cl_op = self.lower_expr(body_expr);
            if !self.is_live() {
                return Operand::const_void();
            }
            let cl_mty = self.lower_ty(&body_expr.ty);
            let cl_tmp = self.b.new_temp(cl_mty, None, body_expr.span);
            self.b.assign(cl_tmp, Rvalue::Use(cl_op), body_expr.span);
            let dest = if res_mty.is_void() {
                None
            } else {
                Some(
                    self.b
                        .new_temp(res_mty.clone(), Some("ws_res".into()), span),
                )
            };
            let bb_ok = self.b.new_block();
            let cancel = Some(self.make_cancel_block(span));
            self.b.call(
                MirCallee::Closure(Place::local(cl_tmp)),
                vec![Operand::copy_local(scope_local)],
                dest.map(Place::local),
                bb_ok,
                None,
                cancel,
                false,
                span,
            );
            self.b.switch_to_block(bb_ok);
            dest.map_or_else(Operand::const_void, Operand::move_local)
        } else {
            Operand::const_void()
        };

        if matches!(
            self.cleanup_stack.last(),
            Some(CleanupFrame::ChildScope { scope_local: s }) if *s == scope_local
        ) {
            self.cleanup_stack.pop();
        }

        if self.is_live() {
            let saved = if res_mty.is_void() {
                None
            } else {
                let s = self.b.new_temp(res_mty, Some("ws_saved".into()), span);
                self.b.assign(s, Rvalue::Use(result_op), span);
                Some(s)
            };
            let cancel = self.make_cancel_block(span);
            self.b
                .emit_scope_drain(scope_local, None, Some(cancel), span);
            saved.map_or_else(Operand::const_void, Operand::move_local)
        } else {
            Operand::const_void()
        }
    }

    /// Lowers `scoped(_:onExit:)` and `scoped(acquire:_:onExit:)` via `MirBuilder::lower_scoped`,
    /// guaranteeing `ArmExitAction` runs **before** `PollCheck`, draining children, and running `onExit` masked!
    fn lower_scoped_call(
        &mut self,
        has_acquire: bool,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let res_mty = self.lower_ty(ret_ty);
        let (acq_expr_opt, body_expr, exit_expr) = if has_acquire && args.len() >= 3 {
            (Some(&args[0]), &args[1], &args[2])
        } else if args.len() >= 2 {
            (None, &args[0], &args[1])
        } else {
            return self.ctx.default_const_operand(&res_mty);
        };

        // Prepare closure values BEFORE acquisition (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/mir.md#scoped-operations`)!
        let acq_spec = if let Some(acq_expr) = acq_expr_opt {
            let acq_cl_op = self.lower_expr(acq_expr);
            if !self.is_live() {
                return Operand::const_void();
            }
            let acq_cl_mty = self.lower_ty(&acq_expr.ty);
            let acq_cl_local = self
                .b
                .new_temp(acq_cl_mty, Some("acq_fn".into()), acq_expr.span);
            self.b
                .assign(acq_cl_local, Rvalue::Use(acq_cl_op), acq_expr.span);
            let resource_ty = match self.resolve_ty(&acq_expr.ty) {
                Ty::Fn { ret, .. } => self.ctx.lower_ty(&ret),
                other => self.ctx.lower_ty(&other),
            };
            Some(AcquireSpec {
                callee: MirCallee::Closure(Place::local(acq_cl_local)),
                args: Vec::new(),
                resource_ty,
                commits_grant: true,
            })
        } else {
            None
        };

        let body_cl_op = self.lower_expr(body_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let body_cl_mty = self.lower_ty(&body_expr.ty);
        let body_cl_local = self
            .b
            .new_temp(body_cl_mty, Some("body_fn".into()), body_expr.span);
        self.b
            .assign(body_cl_local, Rvalue::Use(body_cl_op), body_expr.span);

        let exit_cl_op = self.lower_expr(exit_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let exit_cl_mty = self.lower_ty(&exit_expr.ty);
        let exit_cl_local = self
            .b
            .new_temp(exit_cl_mty, Some("exit_fn".into()), exit_expr.span);
        self.b
            .assign(exit_cl_local, Rvalue::Use(exit_cl_op), exit_expr.span);

        let outer_cancel = if self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };

        let outer_err = self.scoped_error_target(span);
        let scoped_res = self.b.lower_scoped(
            ScopedSpec {
                acquire: acq_spec,
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err,
                outer_cancel,
                span,
            },
            |b, res_local, targets| {
                let mut call_args = Vec::new();
                if let Some(rl) = res_local {
                    call_args.push(Operand::copy_local(rl));
                }
                let dest = if res_mty.is_void() {
                    None
                } else {
                    Some(Place::local(targets.result_local))
                };
                b.call(
                    MirCallee::Closure(Place::local(body_cl_local)),
                    call_args,
                    dest,
                    targets.ok_block,
                    Some(targets.err_block),
                    Some(targets.cancel_block),
                    false,
                    span,
                );
            },
            |b, res_local| {
                let mut exit_args = Vec::new();
                if let Some(rl) = res_local {
                    exit_args.push(Operand::copy_local(rl));
                }
                let bb_after_exit = b.new_block();
                let bb_unreach_cancel = b.new_block();
                b.call(
                    MirCallee::Closure(Place::local(exit_cl_local)),
                    exit_args,
                    None,
                    bb_after_exit,
                    None,
                    Some(bb_unreach_cancel),
                    false,
                    span,
                );
                b.switch_to_block(bb_unreach_cancel);
                b.trap(TrapReason::Unreachable, span);
                b.switch_to_block(bb_after_exit);
            },
        );

        if res_mty.is_void() {
            Operand::const_void()
        } else {
            Operand::move_local(scoped_res.result_local)
        }
    }

    // -----------------------------------------------------------------------
    // Optional & Result Combinators
    // -----------------------------------------------------------------------

    fn lower_optional_combinator(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        kind: OptComb,
        span: Span,
    ) -> Operand {
        let Some((rec_op, rec_ty)) = eval_rec else {
            return self.internal_error_operand(
                "missing Optional combinator receiver",
                ret_ty,
                span,
            );
        };
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        let opt_tmp = self.b.new_temp(rec_mty, Some("opt_val".into()), span);
        self.b.assign(opt_tmp, Rvalue::Use(rec_op), span);

        let arg_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arg_mty = self.lower_ty(&args[0].ty);
        let arg_tmp = self.b.new_temp(arg_mty, Some("opt_arg".into()), span);
        self.b.assign(arg_tmp, Rvalue::Use(arg_op), span);

        let out_mty = self.lower_ty(ret_ty);
        let out = self
            .b
            .new_temp(out_mty.clone(), Some("opt_comb".into()), span);

        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);

        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_some)],
            bb_none,
            span,
        );

        match kind {
            OptComb::UnwrapOr => {
                self.b.switch_to_block(bb_some);
                self.b.assign(
                    out,
                    Rvalue::Use(Operand::Copy(
                        Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
                    )),
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_none);
                self.b
                    .assign(out, Rvalue::Use(Operand::copy_local(arg_tmp)), span);
                self.b.goto(bb_join, span);
            }
            OptComb::Map | OptComb::AndThen => {
                let out_eid = match out_mty {
                    MirType::Enum(eid) => eid,
                    _ => return Operand::const_void(),
                };
                self.b.switch_to_block(bb_none);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: out_eid,
                            tag: OPT_NONE_TAG,
                        },
                        operands: Vec::new(),
                    },
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_some);
                let inner_val_ty = match &rec_ty {
                    Ty::Optional(inner) => self.ctx.lower_ty(inner),
                    _ => MirType::Void,
                };
                let inner_val = self.b.new_temp(inner_val_ty, None, span);
                self.b.assign(
                    inner_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
                    )),
                    span,
                );

                let call_ret_mty = if matches!(kind, OptComb::Map) {
                    match self.resolve_ty(ret_ty) {
                        Ty::Optional(inner) => self.ctx.lower_ty(&inner),
                        _ => MirType::Void,
                    }
                } else {
                    out_mty
                };
                let mapped = self.b.new_temp(call_ret_mty, None, span);
                let bb_after = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::Closure(Place::local(arg_tmp)),
                    vec![Operand::move_local(inner_val)],
                    Some(Place::local(mapped)),
                    bb_after,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_after);
                if matches!(kind, OptComb::Map) {
                    self.b.assign(
                        out,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: out_eid,
                                tag: OPT_SOME_TAG,
                            },
                            operands: vec![Operand::move_local(mapped)],
                        },
                        span,
                    );
                } else {
                    self.b
                        .assign(out, Rvalue::Use(Operand::move_local(mapped)), span);
                }
                self.b.goto(bb_join, span);
            }
        }

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_result_combinator(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        kind: ResComb,
        span: Span,
    ) -> Operand {
        let Some((rec_op, rec_ty)) = eval_rec else {
            return self.internal_error_operand("missing Result combinator receiver", ret_ty, span);
        };
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        let res_tmp = self.b.new_temp(rec_mty, Some("res_val".into()), span);
        self.b.assign(res_tmp, Rvalue::Use(rec_op), span);

        // Eagerly evaluate argument BEFORE branching on Result (`Result.unwrapOr` eager fallback!).
        let arg_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arg_mty = self.lower_ty(&args[0].ty);
        let arg_tmp = self.b.new_temp(arg_mty, Some("res_arg".into()), span);
        self.b.assign(arg_tmp, Rvalue::Use(arg_op), span);

        let out_resolved = self.resolve_ty(ret_ty);
        let out_mty = self.ctx.lower_ty(&out_resolved);
        let out = self
            .b
            .new_temp(out_mty.clone(), Some("res_comb".into()), span);

        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(res_tmp)), span);

        let bb_ok = self.b.new_block();
        let bb_err = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(RES_OK_TAG), bb_ok)],
            bb_err,
            span,
        );

        let (ok_in_ty, err_in_ty) = match &rec_ty {
            Ty::Result { ok, err } => ((**ok).clone(), (**err).clone()),
            _ => (Ty::Void, Ty::Void),
        };

        match kind {
            ResComb::UnwrapOr => {
                self.b.switch_to_block(bb_ok);
                self.b.assign(
                    out,
                    Rvalue::Use(Operand::Copy(
                        Place::local(res_tmp).variant_payload(RES_OK_TAG, 0),
                    )),
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_err);
                self.b
                    .assign(out, Rvalue::Use(Operand::copy_local(arg_tmp)), span);
                self.b.goto(bb_join, span);
            }
            ResComb::Map | ResComb::AndThen => {
                let out_eid = match out_mty {
                    MirType::Enum(eid) => eid,
                    _ => return Operand::const_void(),
                };
                self.b.switch_to_block(bb_err);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: out_eid,
                            tag: RES_ERR_TAG,
                        },
                        operands: vec![Operand::Copy(
                            Place::local(res_tmp).variant_payload(RES_ERR_TAG, 0),
                        )],
                    },
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_ok);
                let ok_mty = self.ctx.lower_ty(&ok_in_ty);
                let ok_val = self.b.new_temp(ok_mty, None, span);
                self.b.assign(
                    ok_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(res_tmp).variant_payload(RES_OK_TAG, 0),
                    )),
                    span,
                );
                let call_ret_mty = if matches!(kind, ResComb::Map) {
                    match &out_resolved {
                        Ty::Result { ok, .. } => self.ctx.lower_ty(ok),
                        _ => MirType::Void,
                    }
                } else {
                    out_mty
                };
                let mapped = self.b.new_temp(call_ret_mty, None, span);
                let bb_after = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::Closure(Place::local(arg_tmp)),
                    vec![Operand::move_local(ok_val)],
                    Some(Place::local(mapped)),
                    bb_after,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_after);
                if matches!(kind, ResComb::Map) {
                    self.b.assign(
                        out,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: out_eid,
                                tag: RES_OK_TAG,
                            },
                            operands: vec![Operand::move_local(mapped)],
                        },
                        span,
                    );
                } else {
                    self.b
                        .assign(out, Rvalue::Use(Operand::move_local(mapped)), span);
                }
                self.b.goto(bb_join, span);
            }
            ResComb::MapError => {
                let out_eid = match out_mty {
                    MirType::Enum(eid) => eid,
                    _ => return Operand::const_void(),
                };
                self.b.switch_to_block(bb_ok);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: out_eid,
                            tag: RES_OK_TAG,
                        },
                        operands: vec![Operand::Copy(
                            Place::local(res_tmp).variant_payload(RES_OK_TAG, 0),
                        )],
                    },
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_err);
                let err_mty = self.ctx.lower_ty(&err_in_ty);
                let err_val = self.b.new_temp(err_mty, None, span);
                self.b.assign(
                    err_val,
                    Rvalue::Use(Operand::Copy(
                        Place::local(res_tmp).variant_payload(RES_ERR_TAG, 0),
                    )),
                    span,
                );
                let mapped_err_mty = match &out_resolved {
                    Ty::Result { err, .. } => self.ctx.lower_ty(err),
                    _ => MirType::Void,
                };
                let mapped = self.b.new_temp(mapped_err_mty, None, span);
                let bb_after = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::Closure(Place::local(arg_tmp)),
                    vec![Operand::move_local(err_val)],
                    Some(Place::local(mapped)),
                    bb_after,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_after);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: out_eid,
                            tag: RES_ERR_TAG,
                        },
                        operands: vec![Operand::move_local(mapped)],
                    },
                    span,
                );
                self.b.goto(bb_join, span);
            }
        }

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    // -----------------------------------------------------------------------
    // Integer Checked & Saturating Arithmetic (zero traps!)
    // -----------------------------------------------------------------------

    /// Range queries use the stored endpoints. A closed count adds one to
    /// the checked distance, never to the possibly maximal upper endpoint.
    fn lower_range_query(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((range, ty)) = eval_rec else {
            return self.internal_error_operand("missing range receiver", ret_ty, span);
        };
        let closed = matches!(
            wk,
            WellKnown::ClosedRangeContainsMethod | WellKnown::ClosedRangeExactCountMethod
        );
        let mty = self.lower_ty(&ty);
        let src = self.b.new_temp(mty, Some("range".into()), span);
        self.b.assign(src, Rvalue::Use(range), span);
        let lo = self.b.new_temp(MirType::i64(), Some("lower".into()), span);
        let hi = self.b.new_temp(MirType::i64(), Some("upper".into()), span);
        self.b.assign(
            lo,
            Rvalue::Use(Operand::Copy(Place::local(src).field(0))),
            span,
        );
        self.b.assign(
            hi,
            Rvalue::Use(Operand::Copy(Place::local(src).field(1))),
            span,
        );
        let cmp = if closed { BinaryOp::Le } else { BinaryOp::Lt };
        if let Some(item) = args.first() {
            let val = self.lower_expr(item);
            if !self.is_live() {
                return Operand::const_void();
            }
            let v = self
                .b
                .new_temp(MirType::i64(), Some("candidate".into()), span);
            self.b.assign(v, Rvalue::Use(val), span);
            let left = self.b.new_temp(MirType::Bool, None, span);
            let right = self.b.new_temp(MirType::Bool, None, span);
            let out = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(
                left,
                Rvalue::BinaryOp {
                    op: BinaryOp::Le,
                    lhs: Operand::copy_local(lo),
                    rhs: Operand::copy_local(v),
                },
                span,
            );
            self.b.assign(
                right,
                Rvalue::BinaryOp {
                    op: cmp,
                    lhs: Operand::copy_local(v),
                    rhs: Operand::copy_local(hi),
                },
                span,
            );
            self.b.assign(
                out,
                Rvalue::BinaryOp {
                    op: BinaryOp::BitAnd,
                    lhs: Operand::move_local(left),
                    rhs: Operand::move_local(right),
                },
                span,
            );
            return Operand::move_local(out);
        }
        let out_ty = self.lower_ty(ret_ty);
        let MirType::Enum(enum_id) = out_ty else {
            return self.internal_error_operand("range count must be optional", ret_ty, span);
        };
        let nonempty = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            nonempty,
            Rvalue::BinaryOp {
                op: cmp,
                lhs: Operand::copy_local(lo),
                rhs: Operand::copy_local(hi),
            },
            span,
        );
        let out = self.b.new_temp(out_ty, Some("exact_count".into()), span);
        let empty = self.b.new_block();
        let subtract = self.b.new_block();
        let overflow = self.b.new_block();
        let known = self.b.new_block();
        let join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(nonempty),
            vec![(1, subtract)],
            empty,
            span,
        );
        self.b.switch_to_block(empty);
        let some = AggregateKind::Enum {
            enum_id,
            tag: OPT_SOME_TAG,
        };
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: some.clone(),
                operands: vec![Operand::const_i64(0)],
            },
            span,
        );
        self.b.goto(join, span);
        self.b.switch_to_block(subtract);
        let kind = finch_sema::IntKind::Int;
        let (diff, ovf) = self.emit_overflow_check(hi, lo, kind, CheckedOp::Sub, span);
        let count = if closed {
            let add = self.b.new_block();
            self.b
                .switch_int(Operand::move_local(ovf), vec![(1, overflow)], add, span);
            self.b.switch_to_block(add);
            let one = self.b.new_temp(MirType::i64(), None, span);
            self.b.assign(one, Rvalue::Use(Operand::const_i64(1)), span);
            let (n, ovf) = self.emit_overflow_check(diff, one, kind, CheckedOp::Add, span);
            self.b
                .switch_int(Operand::move_local(ovf), vec![(1, overflow)], known, span);
            n
        } else {
            self.b
                .switch_int(Operand::move_local(ovf), vec![(1, overflow)], known, span);
            diff
        };
        self.b.switch_to_block(known);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: some,
                operands: vec![Operand::move_local(count)],
            },
            span,
        );
        self.b.goto(join, span);
        self.b.switch_to_block(overflow);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(join, span);
        self.b.switch_to_block(join);
        Operand::move_local(out)
    }

    fn lower_checked_int_op(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        op: CheckedOp,
        span: Span,
    ) -> Operand {
        let Some((lhs_op, lhs_ty)) = eval_rec else {
            return self.internal_error_operand("missing Int checked op receiver", ret_ty, span);
        };
        let rhs_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let kind = match lhs_ty {
            Ty::Int(k) => k,
            _ => finch_sema::IntKind::Int,
        };
        let int_mty = super::types::int_kind_to_mir(kind);
        let lhs = self.b.new_temp(int_mty.clone(), Some("chk_l".into()), span);
        let rhs = self.b.new_temp(int_mty.clone(), Some("chk_r".into()), span);
        self.b.assign(lhs, Rvalue::Use(lhs_op), span);
        self.b.assign(rhs, Rvalue::Use(rhs_op), span);

        let (wrapped, ovf_flag) = self.emit_overflow_check(lhs, rhs, kind, op, span);

        let out_mty = self.lower_ty(ret_ty);
        let out_eid = match out_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::move_local(wrapped),
        };
        let out = self.b.new_temp(out_mty, Some("chk_res".into()), span);
        let bb_ovf = self.b.new_block();
        let bb_ok = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(ovf_flag),
            vec![(1, bb_ovf)],
            bb_ok,
            span,
        );

        self.b.switch_to_block(bb_ovf);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_ok);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![Operand::move_local(wrapped)],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    /// A saturating negation is zero minus the operand. Division by -1
    /// reuses it, avoiding the hardware MIN / -1 trap. All other divisors
    /// follow ordinary division, including the zero-divisor trap.
    fn lower_saturating_extra(
        &mut self,
        wk: WellKnown,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((x, Ty::Int(kind))) = receiver else {
            return self.internal_error_operand("expected integer receiver", ret_ty, span);
        };
        let mty = super::types::int_kind_to_mir(kind);
        let zero = Operand::Const(MirConst::Int {
            value: 0,
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let lhs = self.b.new_temp(mty.clone(), Some("sat_input".into()), span);
        self.b.assign(lhs, Rvalue::Use(x), span);
        let rhs = args.first().map(|arg| self.lower_expr(arg));
        if !self.is_live() {
            return Operand::const_void();
        }
        if wk == WellKnown::IntSatNegMethod {
            return self.emit_saturating_int_op(
                zero,
                Operand::copy_local(lhs),
                kind,
                CheckedOp::Sub,
                span,
            );
        }
        if wk == WellKnown::IntSatPowMethod {
            let Some(exponent) = rhs else {
                return self.internal_error_operand("expected exponent", ret_ty, span);
            };
            return self.lower_saturating_pow(lhs, exponent, kind, span);
        }
        let negate = self.b.new_temp(MirType::Bool, None, span);
        let ordinary = match rhs {
            None => {
                self.b.assign(
                    negate,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(lhs),
                        rhs: zero.clone(),
                    },
                    span,
                );
                Rvalue::Use(Operand::copy_local(lhs))
            }
            Some(divisor) => {
                let rhs = self
                    .b
                    .new_temp(mty.clone(), Some("sat_divisor".into()), span);
                self.b.assign(rhs, Rvalue::Use(divisor), span);
                if kind.is_signed() {
                    self.b.assign(
                        negate,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(rhs),
                            rhs: Operand::Const(MirConst::Int {
                                value: -1,
                                bits: kind.bits(),
                                signed: true,
                            }),
                        },
                        span,
                    );
                } else {
                    self.b
                        .assign(negate, Rvalue::Use(Operand::const_bool(false)), span);
                }
                Rvalue::BinaryOp {
                    op: BinaryOp::Div,
                    lhs: Operand::copy_local(lhs),
                    rhs: Operand::copy_local(rhs),
                }
            }
        };
        let normal = self.b.new_block();
        let negative = self.b.new_block();
        let join = self.b.new_block();
        let out = self.b.new_temp(mty, Some("sat_result".into()), span);
        self.b.switch_int(
            Operand::move_local(negate),
            vec![(1, negative)],
            normal,
            span,
        );
        self.b.switch_to_block(normal);
        self.b.assign(out, ordinary, span);
        self.b.goto(join, span);
        self.b.switch_to_block(negative);
        let result =
            self.emit_saturating_int_op(zero, Operand::copy_local(lhs), kind, CheckedOp::Sub, span);
        self.b.assign(out, Rvalue::Use(result), span);
        self.b.goto(join, span);
        self.b.switch_to_block(join);
        Operand::move_local(out)
    }

    /// Binary exponentiation needs at most 64 iterations. Clamp each
    /// multiplication at the receiver's width, keeping the original sign
    /// for odd powers of a negative base.
    fn lower_saturating_pow(
        &mut self,
        base: LocalId,
        exponent: Operand,
        kind: finch_sema::IntKind,
        span: Span,
    ) -> Operand {
        let mty = super::types::int_kind_to_mir(kind);
        let uty = super::types::int_kind_to_mir(finch_sema::IntKind::UInt);
        let n = self.b.new_temp(uty.clone(), Some("exponent".into()), span);
        let acc = self.b.new_temp(mty, Some("power".into()), span);
        let odd = self.b.new_temp(uty, None, span);
        let one = Operand::Const(MirConst::Int {
            value: 1,
            bits: 64,
            signed: false,
        });
        self.b.assign(n, Rvalue::Use(exponent), span);
        self.b.assign(
            acc,
            Rvalue::Use(Operand::Const(MirConst::Int {
                value: 1,
                bits: kind.bits(),
                signed: kind.is_signed(),
            })),
            span,
        );
        let test = self.b.new_block();
        let multiply = self.b.new_block();
        let shift = self.b.new_block();
        let square = self.b.new_block();
        let done = self.b.new_block();
        self.b
            .switch_int(Operand::copy_local(n), vec![(0, done)], test, span);
        self.b.switch_to_block(test);
        self.b.assign(
            odd,
            Rvalue::BinaryOp {
                op: BinaryOp::BitAnd,
                lhs: Operand::copy_local(n),
                rhs: one.clone(),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(odd), vec![(1, multiply)], shift, span);
        self.b.switch_to_block(multiply);
        let product = self.emit_saturating_int_op(
            Operand::copy_local(acc),
            Operand::copy_local(base),
            kind,
            CheckedOp::Mul,
            span,
        );
        self.b.assign(acc, Rvalue::Use(product), span);
        self.b.goto(shift, span);
        self.b.switch_to_block(shift);
        self.b.assign(
            n,
            Rvalue::BinaryOp {
                op: BinaryOp::Shr,
                lhs: Operand::copy_local(n),
                rhs: one,
            },
            span,
        );
        self.b
            .switch_int(Operand::copy_local(n), vec![(0, done)], square, span);
        self.b.switch_to_block(square);
        let product = self.emit_saturating_int_op(
            Operand::copy_local(base),
            Operand::copy_local(base),
            kind,
            CheckedOp::Mul,
            span,
        );
        self.b.assign(base, Rvalue::Use(product), span);
        self.b.goto(test, span);
        self.b.switch_to_block(done);
        Operand::move_local(acc)
    }

    fn lower_saturating_int_op(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        op: CheckedOp,
        span: Span,
    ) -> Operand {
        let Some((lhs_op, lhs_ty)) = eval_rec else {
            self.emit_internal_error("missing Int saturating op receiver", span);
            return Operand::Const(MirConst::Int {
                value: 0,
                bits: 64,
                signed: true,
            });
        };
        let rhs_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let kind = match lhs_ty {
            Ty::Int(k) => k,
            _ => finch_sema::IntKind::Int,
        };
        self.emit_saturating_int_op(lhs_op, rhs_op, kind, op, span)
    }

    fn emit_saturating_int_op(
        &mut self,
        lhs_op: Operand,
        rhs_op: Operand,
        kind: finch_sema::IntKind,
        op: CheckedOp,
        span: Span,
    ) -> Operand {
        let int_mty = super::types::int_kind_to_mir(kind);
        let lhs = self.b.new_temp(int_mty.clone(), Some("sat_l".into()), span);
        let rhs = self.b.new_temp(int_mty.clone(), Some("sat_r".into()), span);
        self.b.assign(lhs, Rvalue::Use(lhs_op), span);
        self.b.assign(rhs, Rvalue::Use(rhs_op), span);

        let (wrapped, ovf_flag) = self.emit_overflow_check(lhs, rhs, kind, op, span);
        let out = self
            .b
            .new_temp(int_mty.clone(), Some("sat_res".into()), span);
        let bb_ovf = self.b.new_block();
        let bb_ok = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(ovf_flag),
            vec![(1, bb_ovf)],
            bb_ok,
            span,
        );

        self.b.switch_to_block(bb_ok);
        self.b
            .assign(out, Rvalue::Use(Operand::move_local(wrapped)), span);
        self.b.goto(bb_join, span);

        // On overflow: clamp to MIN or MAX based on sign (handling `Int::MIN * -1 == Int::MAX`!).
        self.b.switch_to_block(bb_ovf);
        let min_c = Operand::Const(MirConst::Int {
            value: kind.min_i128(),
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let max_c = Operand::Const(MirConst::Int {
            value: kind.max_i128(),
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let zero_c = Operand::Const(MirConst::Int {
            value: 0,
            bits: kind.bits(),
            signed: kind.is_signed(),
        });

        if !kind.is_signed() {
            let clamp = match op {
                CheckedOp::Sub => min_c,
                CheckedOp::Add | CheckedOp::Mul => max_c,
            };
            self.b.assign(out, Rvalue::Use(clamp), span);
            self.b.goto(bb_join, span);
        } else {
            let clamp_to_max = self.b.new_temp(MirType::Bool, None, span);
            match op {
                CheckedOp::Add => {
                    // Positive overflow iff lhs >= 0.
                    self.b.assign(
                        clamp_to_max,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Ge,
                            lhs: Operand::copy_local(lhs),
                            rhs: zero_c,
                        },
                        span,
                    );
                }
                CheckedOp::Sub => {
                    // Positive overflow iff lhs >= 0 (and rhs < 0).
                    self.b.assign(
                        clamp_to_max,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Ge,
                            lhs: Operand::copy_local(lhs),
                            rhs: zero_c,
                        },
                        span,
                    );
                }
                CheckedOp::Mul => {
                    // Same sign (both < 0 or both >= 0) -> clamp to MAX (e.g. MIN * -1 -> MAX!).
                    let l_neg = self.b.new_temp(MirType::Bool, None, span);
                    let r_neg = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        l_neg,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Lt,
                            lhs: Operand::copy_local(lhs),
                            rhs: zero_c.clone(),
                        },
                        span,
                    );
                    self.b.assign(
                        r_neg,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Lt,
                            lhs: Operand::copy_local(rhs),
                            rhs: zero_c,
                        },
                        span,
                    );
                    self.b.assign(
                        clamp_to_max,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::move_local(l_neg),
                            rhs: Operand::move_local(r_neg),
                        },
                        span,
                    );
                }
            }
            let bb_max = self.b.new_block();
            let bb_min = self.b.new_block();
            self.b.switch_int(
                Operand::move_local(clamp_to_max),
                vec![(1, bb_max)],
                bb_min,
                span,
            );
            self.b.switch_to_block(bb_max);
            self.b.assign(out, Rvalue::Use(max_c), span);
            self.b.goto(bb_join, span);
            self.b.switch_to_block(bb_min);
            self.b.assign(out, Rvalue::Use(min_c), span);
            self.b.goto(bb_join, span);
        }

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    /// Computes `(wrapped_result, overflow_bool)` using ONLY wrapping arithmetic and comparisons (zero traps!).
    fn emit_overflow_check(
        &mut self,
        lhs: LocalId,
        rhs: LocalId,
        kind: finch_sema::IntKind,
        op: CheckedOp,
        span: Span,
    ) -> (LocalId, LocalId) {
        let mty = super::types::int_kind_to_mir(kind);
        let wrapped = self.b.new_temp(mty, Some("wrapped".into()), span);
        let wrap_op = match op {
            CheckedOp::Add => BinaryOp::WrapAdd,
            CheckedOp::Sub => BinaryOp::WrapSub,
            CheckedOp::Mul => BinaryOp::WrapMul,
        };
        self.b.assign(
            wrapped,
            Rvalue::BinaryOp {
                op: wrap_op,
                lhs: Operand::copy_local(lhs),
                rhs: Operand::copy_local(rhs),
            },
            span,
        );

        let ovf = self.b.new_temp(MirType::Bool, Some("ovf".into()), span);
        let zero = Operand::Const(MirConst::Int {
            value: 0,
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let min_c = Operand::Const(MirConst::Int {
            value: kind.min_i128(),
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let max_c = Operand::Const(MirConst::Int {
            value: kind.max_i128(),
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let neg1 = Operand::Const(MirConst::Int {
            value: -1,
            bits: kind.bits(),
            signed: true,
        });

        match (kind.is_signed(), op) {
            (false, CheckedOp::Add) => {
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(wrapped),
                        rhs: Operand::copy_local(lhs),
                    },
                    span,
                );
            }
            (false, CheckedOp::Sub) => {
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(lhs),
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
            }
            (true, CheckedOp::Add) => {
                // Overflow iff (rhs > 0 && lhs > MAX - rhs) || (rhs < 0 && lhs < MIN - rhs).
                let rhs_pos = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    rhs_pos,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Gt,
                        lhs: Operand::copy_local(rhs),
                        rhs: zero,
                    },
                    span,
                );
                let bb_pos = self.b.new_block();
                let bb_nonpos = self.b.new_block();
                let bb_done = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(rhs_pos),
                    vec![(1, bb_pos)],
                    bb_nonpos,
                    span,
                );

                self.b.switch_to_block(bb_pos);
                let lim_hi = self
                    .b
                    .new_temp(super::types::int_kind_to_mir(kind), None, span);
                self.b.assign(
                    lim_hi,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapSub,
                        lhs: max_c,
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Gt,
                        lhs: Operand::copy_local(lhs),
                        rhs: Operand::move_local(lim_hi),
                    },
                    span,
                );
                self.b.goto(bb_done, span);

                self.b.switch_to_block(bb_nonpos);
                let lim_lo = self
                    .b
                    .new_temp(super::types::int_kind_to_mir(kind), None, span);
                self.b.assign(
                    lim_lo,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapSub,
                        lhs: min_c,
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(lhs),
                        rhs: Operand::move_local(lim_lo),
                    },
                    span,
                );
                self.b.goto(bb_done, span);
                self.b.switch_to_block(bb_done);
            }
            (true, CheckedOp::Sub) => {
                // Overflow iff (rhs < 0 && lhs > MAX + rhs) || (rhs > 0 && lhs < MIN + rhs).
                let rhs_neg = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    rhs_neg,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(rhs),
                        rhs: zero,
                    },
                    span,
                );
                let bb_neg = self.b.new_block();
                let bb_nonneg = self.b.new_block();
                let bb_done = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(rhs_neg),
                    vec![(1, bb_neg)],
                    bb_nonneg,
                    span,
                );

                self.b.switch_to_block(bb_neg);
                let lim_hi = self
                    .b
                    .new_temp(super::types::int_kind_to_mir(kind), None, span);
                self.b.assign(
                    lim_hi,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapAdd,
                        lhs: max_c,
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Gt,
                        lhs: Operand::copy_local(lhs),
                        rhs: Operand::move_local(lim_hi),
                    },
                    span,
                );
                self.b.goto(bb_done, span);

                self.b.switch_to_block(bb_nonneg);
                let lim_lo = self
                    .b
                    .new_temp(super::types::int_kind_to_mir(kind), None, span);
                self.b.assign(
                    lim_lo,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapAdd,
                        lhs: min_c,
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(lhs),
                        rhs: Operand::move_local(lim_lo),
                    },
                    span,
                );
                self.b.goto(bb_done, span);
                self.b.switch_to_block(bb_done);
            }
            (_, CheckedOp::Mul) => {
                // Safe non-trapping multiply overflow check:
                // 1. If lhs == 0 or rhs == 0 -> ovf = false.
                // 2. If signed and ((lhs == MIN && rhs == -1) || (rhs == MIN && lhs == -1)) -> ovf = true!
                // 3. Otherwise safe to divide: ovf = (wrapped / lhs) != rhs.
                let l_zero = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    l_zero,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::copy_local(lhs),
                        rhs: zero.clone(),
                    },
                    span,
                );
                let bb_zero = self.b.new_block();
                let bb_nonzero = self.b.new_block();
                let bb_div = self.b.new_block();
                let bb_ovf_true = self.b.new_block();
                let bb_done = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(l_zero),
                    vec![(1, bb_zero)],
                    bb_nonzero,
                    span,
                );

                self.b.switch_to_block(bb_zero);
                self.b
                    .assign(ovf, Rvalue::Use(Operand::const_bool(false)), span);
                self.b.goto(bb_done, span);

                self.b.switch_to_block(bb_nonzero);
                if kind.is_signed() {
                    let is_min_l = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        is_min_l,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(lhs),
                            rhs: min_c.clone(),
                        },
                        span,
                    );
                    let bb_chk_r_neg1 = self.b.new_block();
                    let bb_chk_min_r = self.b.new_block();
                    let bb_chk_l_neg1 = self.b.new_block();
                    self.b.switch_int(
                        Operand::move_local(is_min_l),
                        vec![(1, bb_chk_r_neg1)],
                        bb_chk_min_r,
                        span,
                    );

                    self.b.switch_to_block(bb_chk_r_neg1);
                    let r_is_neg1 = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        r_is_neg1,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(rhs),
                            rhs: neg1.clone(),
                        },
                        span,
                    );
                    self.b.switch_int(
                        Operand::move_local(r_is_neg1),
                        vec![(1, bb_ovf_true)],
                        bb_chk_min_r,
                        span,
                    );

                    self.b.switch_to_block(bb_chk_min_r);
                    let is_min_r = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        is_min_r,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(rhs),
                            rhs: min_c,
                        },
                        span,
                    );
                    self.b.switch_int(
                        Operand::move_local(is_min_r),
                        vec![(1, bb_chk_l_neg1)],
                        bb_div,
                        span,
                    );

                    self.b.switch_to_block(bb_chk_l_neg1);
                    let l_is_neg1 = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        l_is_neg1,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Eq,
                            lhs: Operand::copy_local(lhs),
                            rhs: neg1,
                        },
                        span,
                    );
                    self.b.switch_int(
                        Operand::move_local(l_is_neg1),
                        vec![(1, bb_ovf_true)],
                        bb_div,
                        span,
                    );
                } else {
                    self.b.goto(bb_div, span);
                }

                self.b.switch_to_block(bb_ovf_true);
                self.b
                    .assign(ovf, Rvalue::Use(Operand::const_bool(true)), span);
                self.b.goto(bb_done, span);

                self.b.switch_to_block(bb_div);
                let q = self
                    .b
                    .new_temp(super::types::int_kind_to_mir(kind), None, span);
                self.b.assign(
                    q,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Div,
                        lhs: Operand::copy_local(wrapped),
                        rhs: Operand::copy_local(lhs),
                    },
                    span,
                );
                self.b.assign(
                    ovf,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Ne,
                        lhs: Operand::move_local(q),
                        rhs: Operand::copy_local(rhs),
                    },
                    span,
                );
                self.b.goto(bb_done, span);

                self.b.switch_to_block(bb_done);
            }
        }

        (wrapped, ovf)
    }

    // -----------------------------------------------------------------------
    // Array Higher-Order & Parallel Combinators (`forEach`, `map`, `filter`, `contains`, `parMap`, `parEach`)
    // -----------------------------------------------------------------------

    // Indexed traversals keep an owned buffer, never a pointer into it across
    // a callback or a scheduler poll. Snapshot the receiver before arguments.
    fn array_input(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        span: Span,
    ) -> Option<(LocalId, Ty)> {
        let Some((value, Ty::Array(element))) = receiver else {
            self.emit_internal_error("expected an array receiver", span);
            return None;
        };
        let ty = MirType::array(self.ctx.lower_ty(&element));
        let array = self.b.new_temp(ty, None, span);
        self.b.assign(array, Rvalue::Use(value), span);
        Some((array, *element))
    }

    fn collection_argument(&mut self, expr: &HirExpr) -> Option<LocalId> {
        let value = self.lower_expr(expr);
        if !self.is_live() {
            return None;
        }
        let ty = self.lower_ty(&expr.ty);
        let local = self.b.new_temp(ty, None, expr.span);
        self.b.assign(local, Rvalue::Use(value), expr.span);
        Some(local)
    }

    fn empty_buffer(&mut self, ty: MirType, span: Span) -> LocalId {
        let buffer = self.b.new_local(ty.clone(), true, None, span);
        self.b.assign(
            buffer,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(ty))),
            span,
        );
        buffer
    }

    fn array_length(&mut self, array: LocalId, span: Span) -> LocalId {
        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(array)],
            Some(Place::local(len)),
            span,
        );
        len
    }

    fn begin_array_loop(&mut self, array: LocalId, span: Span) -> IndexedLoop {
        let len = self.array_length(array, span);
        self.begin_indexed_loop(Operand::const_i64(0), len, span)
    }

    /// Enter the body for `start..<end`. Short-circuit branches jump straight
    /// to `done`, bypassing both the increment and the poll.
    fn begin_indexed_loop(&mut self, start: Operand, end: LocalId, span: Span) -> IndexedLoop {
        let index = self.b.new_local(MirType::i64(), true, None, span);
        self.b.assign(index, Rvalue::Use(start), span);
        let header = self.b.new_block();
        let body = self.b.new_block();
        let done = self.b.new_block();
        self.b.goto(header, span);
        self.b.switch_to_block(header);
        let more = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            more,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(index),
                rhs: Operand::copy_local(end),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(more), vec![(1, body)], done, span);
        self.b.switch_to_block(body);
        IndexedLoop {
            index,
            header,
            done,
        }
    }

    fn finish_indexed_loop(&mut self, scan: IndexedLoop, span: Span) {
        self.advance_indexed_loop(&scan, span);
        self.poll_loop_back_edge(scan.header, span);
        self.b.switch_to_block(scan.done);
    }

    fn advance_indexed_loop(&mut self, scan: &IndexedLoop, span: Span) {
        self.b.assign(
            scan.index,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(scan.index),
                rhs: Operand::const_i64(1),
            },
            span,
        );
    }

    fn array_item(&mut self, array: LocalId, index: LocalId, ty: MirType, span: Span) -> LocalId {
        let item = self.b.new_temp(ty, None, span);
        self.b.assign(
            item,
            Rvalue::Use(Operand::Copy(Place::local(array).index(index))),
            span,
        );
        item
    }

    fn push_array_item(&mut self, array: LocalId, item: Operand, span: Span) {
        let Some(dest) = self.b.func().local_decl(array) else {
            self.emit_internal_error("missing array destination", span);
            return;
        };
        let next = self.b.new_temp(dest.ty.clone(), None, span);
        // Codegen supplies the element descriptor from the array type.
        self.emit_runtime_call(
            symbols::RT_ARRAY_PUSH,
            vec![Operand::copy_local(array), item],
            Some(Place::local(next)),
            span,
        );
        self.b
            .assign(array, Rvalue::Use(Operand::move_local(next)), span);
    }

    fn collection_callback(
        &mut self,
        callback: LocalId,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        span: Span,
    ) {
        let next = self.b.new_block();
        let cancel = self.make_cancel_block(span);
        self.b.call(
            MirCallee::Closure(Place::local(callback)),
            args,
            dest.map(Place::local),
            next,
            None,
            Some(cancel),
            false,
            span,
        );
        self.b.switch_to_block(next);
    }

    fn lower_array_for_each(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let Some(callback) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, ty, span);
        self.collection_callback(callback, vec![Operand::move_local(item)], None, span);
        self.finish_indexed_loop(scan, span);
        Operand::const_void()
    }

    fn lower_array_transform(
        &mut self,
        op: ArrayTransform,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let Some(callback) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let Ty::Array(out_element) = self.resolve_ty(ret_ty) else {
            return self.internal_error_operand("expected an array transform result", ret_ty, span);
        };
        let in_ty = self.ctx.lower_ty(&element);
        let out_ty = self.ctx.lower_ty(&out_element);
        let result = self.empty_buffer(MirType::array(out_ty.clone()), span);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, in_ty, span);

        let Some(MirType::Closure { ret, .. }) =
            self.b.func().local_decl(callback).map(|local| &local.ty)
        else {
            return self.internal_error_operand(
                "expected an array transform callback",
                ret_ty,
                span,
            );
        };
        let mapped = self.b.new_temp((**ret).clone(), None, span);
        // Only filter needs to read the original element after the callback.
        let arg = if matches!(op, ArrayTransform::Filter) {
            Operand::copy_local(item)
        } else {
            Operand::move_local(item)
        };
        self.collection_callback(callback, vec![arg], Some(mapped), span);
        match op {
            ArrayTransform::Map => self.push_array_item(result, Operand::move_local(mapped), span),
            ArrayTransform::Filter => {
                let keep = self.b.new_block();
                let advance = self.b.new_block();
                self.b
                    .switch_int(Operand::move_local(mapped), vec![(1, keep)], advance, span);
                self.b.switch_to_block(keep);
                self.push_array_item(result, Operand::copy_local(item), span);
                self.b.goto(advance, span);
                self.b.switch_to_block(advance);
            }
            ArrayTransform::CompactMap => {
                let some = self.b.new_block();
                let advance = self.b.new_block();
                let tag = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(tag, Rvalue::Discriminant(Place::local(mapped)), span);
                self.b.switch_int(
                    Operand::move_local(tag),
                    vec![(i128::from(OPT_SOME_TAG), some)],
                    advance,
                    span,
                );
                self.b.switch_to_block(some);
                let value = self.b.new_temp(out_ty, None, span);
                self.b.assign(
                    value,
                    Rvalue::Use(Operand::Copy(
                        Place::local(mapped).variant_payload(OPT_SOME_TAG, 0),
                    )),
                    span,
                );
                self.push_array_item(result, Operand::move_local(value), span);
                self.b.goto(advance, span);
                self.b.switch_to_block(advance);
            }
            ArrayTransform::FlatMap => self.emit_append_all_into(result, mapped, out_ty, span),
        }
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_array_test(
        &mut self,
        test: ArrayTest,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let Some(target) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        // The empty input result changes exactly once, on a decisive item.
        let initial = matches!(test, ArrayTest::AllSatisfy);
        let result = self.b.new_local(MirType::Bool, true, None, span);
        self.b
            .assign(result, Rvalue::Use(Operand::const_bool(initial)), span);
        let ty = self.ctx.lower_ty(&element);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, ty, span);
        let matches = match test {
            ArrayTest::Contains => {
                let cancel = (!self.cleanup_stack.is_empty()).then(|| self.make_cancel_block(span));
                self.ctx.emit_value_equals(
                    &mut self.b,
                    Place::local(item),
                    Place::local(target),
                    &element,
                    cancel,
                    span,
                )
            }
            ArrayTest::ContainsWhere | ArrayTest::AllSatisfy => {
                let matches = self.b.new_temp(MirType::Bool, None, span);
                self.collection_callback(
                    target,
                    vec![Operand::move_local(item)],
                    Some(matches),
                    span,
                );
                matches
            }
        };
        let stop = self.b.new_block();
        let advance = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(matches),
            vec![(i128::from(!initial), stop)],
            advance,
            span,
        );
        self.b.switch_to_block(stop);
        self.b
            .assign(result, Rvalue::Use(Operand::const_bool(!initial)), span);
        self.b.goto(scan.done, span);
        self.b.switch_to_block(advance);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_array_reduce(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let init = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let acc_ty = self.lower_ty(ret_ty);
        let acc = self.b.new_local(acc_ty.clone(), true, None, span);
        self.b.assign(acc, Rvalue::Use(init), span);
        let Some(callback) = self.collection_argument(&args[1]) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, ty, span);
        let next = self.b.new_temp(acc_ty, None, span);
        self.collection_callback(
            callback,
            vec![Operand::copy_local(acc), Operand::move_local(item)],
            Some(next),
            span,
        );
        self.b
            .assign(acc, Rvalue::Use(Operand::move_local(next)), span);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(acc)
    }

    fn lower_array_enumerated(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let pair_ty = MirType::Tuple(vec![MirType::i64(), ty.clone()]);
        let out_ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(out_ty, span);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, ty, span);
        let pair = self.b.new_temp(pair_ty, None, span);
        self.b.assign(
            pair,
            Rvalue::Aggregate {
                kind: AggregateKind::Tuple,
                operands: vec![Operand::copy_local(scan.index), Operand::move_local(item)],
            },
            span,
        );
        self.push_array_item(result, Operand::move_local(pair), span);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    /// Lowers `arr.parMap(limit: n) { x in ... }` spawning bounded child worker tasks
    /// inside a managed runtime scope (`rt_scope_begin` / `rt_scope_spawn` / `rt_task_join` / `rt_scope_drain`).
    fn lower_array_par_map_rt(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ordered: bool,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((arr_op, _)) = eval_rec else {
            return self.internal_error_operand("missing Array.parMap receiver", ret_ty, span);
        };
        let (limit_op, cb_expr) = if args.len() >= 2 {
            (self.lower_expr(&args[0]), &args[1])
        } else {
            (Operand::const_i64(0), &args[0])
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_op = self.lower_expr(cb_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("par_map_arr".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_ARRAY_PAR_MAP),
            vec![arr_op, limit_op, Operand::const_bool(ordered), cb_op],
            Some(Place::local(out)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::move_local(out)
    }

    fn lower_array_par_each_rt(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Some((arr_op, _)) = eval_rec else {
            return Operand::const_void();
        };
        let (limit_op, cb_expr) = if args.len() >= 2 {
            (self.lower_expr(&args[0]), &args[1])
        } else {
            (Operand::const_i64(0), &args[0])
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_op = self.lower_expr(cb_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_ARRAY_PAR_EACH),
            vec![arr_op, limit_op, cb_op],
            None,
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::const_void()
    }

    fn lower_par_reduce_rt(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        is_stream: bool,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((rec_op, _)) = eval_rec else {
            return self.internal_error_operand("missing parReduce receiver", ret_ty, span);
        };
        let (limit_op, id_expr, fold_expr, merge_expr) = if args.len() >= 4 {
            (self.lower_expr(&args[0]), &args[1], &args[2], &args[3])
        } else {
            (Operand::const_i64(0), &args[0], &args[1], &args[2])
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let id_op = self.lower_expr(id_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let fold_op = self.lower_expr(fold_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let merge_op = self.lower_expr(merge_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self
            .b
            .new_temp(out_mty, Some("par_reduce_acc".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        let sym = if is_stream {
            symbols::RT_STREAM_PAR_REDUCE
        } else {
            symbols::RT_ARRAY_PAR_REDUCE
        };
        self.b.call(
            MirCallee::runtime(sym),
            vec![rec_op, limit_op, id_op, fold_op, merge_op],
            Some(Place::local(out)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::move_local(out)
    }

    fn lower_tasks_with_pool(
        &mut self,
        args: &[HirExpr],
        create_pool: bool,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        if args.len() < 2 {
            return self.internal_error_operand(
                "tasks.withPool requires 2 arguments",
                ret_ty,
                span,
            );
        }
        let pool_oid = self.ctx.ensure_pool_opaque();
        let pool_mty = MirType::OpaqueHandle(pool_oid);
        let first_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let pool_local = self.b.new_temp(pool_mty.clone(), Some("pool".into()), span);
        if create_pool {
            self.emit_runtime_call(
                symbols::RT_POOL_NEW,
                vec![first_op],
                Some(Place::local(pool_local)),
                span,
            );
        } else {
            self.b.assign(pool_local, Rvalue::Use(first_op), span);
        }
        let cb_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&args[1].ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("with_pool_cb".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let prev_local = self.b.new_temp(pool_mty, Some("prev_pool".into()), span);
        self.emit_runtime_call(
            symbols::RT_POOL_PUSH_AMBIENT,
            vec![Operand::copy_local(pool_local)],
            Some(Place::local(prev_local)),
            span,
        );
        self.cleanup_stack.push(CleanupFrame::RuntimeCall {
            symbol: symbols::RT_POOL_POP_AMBIENT,
            argument: prev_local,
        });

        let out_mty = self.lower_ty(ret_ty);
        let out = if out_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(out_mty, Some("with_pool_res".into()), span))
        };
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(cb_tmp)),
            Vec::new(),
            out.map(Place::local),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        self.cleanup_stack.pop();
        self.emit_runtime_call(
            symbols::RT_POOL_POP_AMBIENT,
            vec![Operand::copy_local(prev_local)],
            None,
            span,
        );
        out.map_or_else(Operand::const_void, Operand::move_local)
    }

    fn lower_result_to_optional(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        is_ok: bool,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((rec_op, rec_ty)) = eval_rec else {
            return self.internal_error_operand("missing Result.ok/err receiver", ret_ty, span);
        };
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        let res_tmp = self.b.new_temp(rec_mty, Some("res_val".into()), span);
        self.b.assign(res_tmp, Rvalue::Use(rec_op), span);

        let out_resolved = self.resolve_ty(ret_ty);
        let out_mty = self.ctx.lower_ty(&out_resolved);
        let MirType::Enum(opt_eid) = out_mty else {
            return self.internal_error_operand("Result.ok/err must return Optional", ret_ty, span);
        };
        let inner_mty = match &out_resolved {
            Ty::Optional(inner) => self.ctx.lower_ty(inner),
            _ => MirType::Void,
        };
        let out = self
            .b
            .new_temp(MirType::Enum(opt_eid), Some("res_opt".into()), span);
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(res_tmp)), span);
        let match_tag = if is_ok { RES_OK_TAG } else { RES_ERR_TAG };
        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(match_tag), bb_some)],
            bb_none,
            span,
        );
        self.b.switch_to_block(bb_some);
        let some_ops = if inner_mty.is_void() {
            Vec::new()
        } else {
            vec![Operand::Copy(
                Place::local(res_tmp).variant_payload(match_tag, 0),
            )]
        };
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: opt_eid,
                    tag: OPT_SOME_TAG,
                },
                operands: some_ops,
            },
            span,
        );
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: opt_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_hasher_combine(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let (Some((rec_op, _)), Some(val_expr)) = (eval_rec, args.first()) else {
            return Operand::const_void();
        };
        let val_op = self.lower_expr(val_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_ty = self.resolve_ty(&val_expr.ty);
        self.hash_into(rec_op, val_op, &val_ty, span);
        Operand::const_void()
    }

    /// Nested element witnesses can call Finch code. A cancellation there
    /// must unwind the same scopes as a direct call to that witness.
    fn hash_into(&mut self, hasher: Operand, value: Operand, ty: &Ty, span: Span) {
        let h_cid = self.ctx.ensure_hasher_class();
        let h_tmp = self.b.new_temp(MirType::Class(h_cid), None, span);
        self.b.assign(h_tmp, Rvalue::Use(hasher), span);
        let cancel = (!self.cleanup_stack.is_empty()).then(|| self.make_cancel_block(span));
        self.ctx
            .emit_hash_value(&mut self.b, h_tmp, value, ty, cancel, span);
    }

    fn lower_hasher_finish(&mut self, eval_rec: Option<(Operand, Ty)>, span: Span) -> Operand {
        let Some((rec_op, _)) = eval_rec else {
            return Operand::const_i64(0);
        };
        let h_cid = self.ctx.ensure_hasher_class();
        let h_tmp = self.b.new_temp(MirType::Class(h_cid), None, span);
        self.b.assign(h_tmp, Rvalue::Use(rec_op), span);
        let word = super::keys::finish_hash_word(&mut self.b, h_tmp, span);
        let out = self.b.new_temp(MirType::i64(), Some("hash".into()), span);
        self.b.assign(
            out,
            Rvalue::UnaryOp {
                op: UnaryOp::IntCast {
                    to_bits: 64,
                    to_signed: true,
                },
                operand: Operand::move_local(word),
            },
            span,
        );
        Operand::move_local(out)
    }

    /// Wraps a `(OkTy) -> Result<U, ErrTy>` closure into a `(Result<OkTy, ErrTy>) -> Result<U, ErrTy>`
    /// closure that short-circuits `.err(e)` directly and invokes `cb` on `.ok(v)`.
    fn wrap_try_map_closure(
        &mut self,
        cb_op: Operand,
        cb_ty: &Ty,
        in_res_ty: &Ty,
        out_res_ty: &Ty,
        span: Span,
    ) -> Operand {
        let cb_mty = self.ctx.lower_ty(cb_ty);
        let in_mty = self.ctx.lower_ty(in_res_ty);
        let out_mty = self.ctx.lower_ty(out_res_ty);
        let MirType::Enum(out_eid) = out_mty else {
            return cb_op;
        };
        let (ok_mty, err_mty) = match in_res_ty {
            Ty::Result { ok, err } => (self.ctx.lower_ty(ok), self.ctx.lower_ty(err)),
            _ => (MirType::Void, MirType::Void),
        };

        let env_cid = self
            .ctx
            .ensure_closure_env_class(std::slice::from_ref(&cb_mty));
        let wrap_params = vec![
            (Some("_env".into()), MirType::Class(env_cid), span),
            (Some("res".into()), in_mty, span),
        ];
        let wrap_sym = format!("$try_map_wrap_{}", self.ctx.fresh_synthetic_id());
        let wrap_fid = self
            .ctx
            .reserve_func(wrap_sym, wrap_params, out_mty.clone(), span);
        let mut wb = MirBuilder::new(self.ctx.module.functions[wrap_fid.index()].clone());
        wb.func_mut().is_cancellable = true;

        let env_local = LocalId::new(1);
        let res_local = LocalId::new(2);
        let tag = wb.new_temp(MirType::i64(), None, span);
        wb.assign(tag, Rvalue::Discriminant(Place::local(res_local)), span);
        let bb_ok = wb.new_block();
        let bb_err = wb.new_block();
        wb.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(RES_OK_TAG), bb_ok)],
            bb_err,
            span,
        );

        wb.switch_to_block(bb_err);
        let err_val = wb.new_temp(err_mty, None, span);
        wb.assign(
            err_val,
            Rvalue::Use(Operand::Copy(
                Place::local(res_local).variant_payload(RES_ERR_TAG, 0),
            )),
            span,
        );
        wb.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: RES_ERR_TAG,
                },
                operands: vec![Operand::move_local(err_val)],
            },
            span,
        );
        wb.ret(span);

        wb.switch_to_block(bb_ok);
        let ok_val = wb.new_temp(ok_mty, None, span);
        wb.assign(
            ok_val,
            Rvalue::Use(Operand::Copy(
                Place::local(res_local).variant_payload(RES_OK_TAG, 0),
            )),
            span,
        );
        let cb_local = wb.new_temp(cb_mty, None, span);
        wb.assign(
            cb_local,
            Rvalue::Use(Operand::Copy(Place::local(env_local).class_field(0))),
            span,
        );
        let bb_done = wb.new_block();
        let bb_cancel = wb.new_block();
        wb.call(
            MirCallee::Closure(Place::local(cb_local)),
            vec![Operand::move_local(ok_val)],
            Some(Place::local(LocalId::RETURN_PLACE)),
            bb_done,
            None,
            Some(bb_cancel),
            false,
            span,
        );
        wb.switch_to_block(bb_done);
        wb.ret(span);
        wb.switch_to_block(bb_cancel);
        wb.propagate_cancel(span);
        self.ctx.module.functions[wrap_fid.index()] = wb.finish();

        let wrap_ty = Ty::func(vec![in_res_ty.clone()], out_res_ty.clone());
        let wrap_mty = self.ctx.lower_ty(&wrap_ty);
        let dest = self.b.new_temp(wrap_mty, Some("try_wrap".into()), span);
        self.b.assign(
            dest,
            Rvalue::AllocClosure {
                func: wrap_fid,
                captures: vec![cb_op],
            },
            span,
        );
        Operand::move_local(dest)
    }

    fn ensure_stream_operand(&mut self, op: Operand, ty: &Ty, span: Span) -> Operand {
        let resolved = self.resolve_ty(ty);
        match &resolved {
            Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id() => op,
            Ty::Array(elem) => {
                let emty = self.ctx.lower_ty(elem);
                let out = self
                    .b
                    .new_temp(MirType::stream(emty), Some("arr_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_FROM_ARRAY,
                    vec![op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            Ty::Set(elem) => {
                let emty = self.ctx.lower_ty(elem);
                let out = self
                    .b
                    .new_temp(MirType::stream(emty), Some("set_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_FROM_SET,
                    vec![op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            Ty::Opaque { def, args }
                if *def == WellKnown::Range.def_id() || *def == WellKnown::ClosedRange.def_id() =>
            {
                let inclusive = *def == WellKnown::ClosedRange.def_id();
                let emty = args
                    .first()
                    .map(|t| self.ctx.lower_ty(t))
                    .unwrap_or_else(MirType::i64);
                let rmty = self.ctx.lower_ty(&resolved);
                let rtmp = self.b.new_temp(rmty, None, span);
                self.b.assign(rtmp, Rvalue::Use(op), span);
                let out = self
                    .b
                    .new_temp(MirType::stream(emty), Some("range_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_FROM_RANGE,
                    vec![
                        Operand::Copy(Place::local(rtmp).field(0)),
                        Operand::Copy(Place::local(rtmp).field(1)),
                        Operand::const_bool(inclusive),
                    ],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            _ => op,
        }
    }

    // -----------------------------------------------------------------------
    // Mutex, sync.withLocks (2..=10), Semaphore, Scope, Service, Channel, Tasks, Streams, IO
    // -----------------------------------------------------------------------

    fn lower_mutex_read(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((mutex_op, mutex_ty)) = eval_rec else {
            return self.internal_error_operand("missing Mutex.read receiver", ret_ty, span);
        };
        let mutex_mty = self.ctx.lower_ty(&mutex_ty);
        let mtmp = self.b.new_temp(mutex_mty, Some("mutex".into()), span);
        self.b.assign(mtmp, Rvalue::Use(mutex_op), span);

        let res_mty = self.lower_ty(ret_ty);
        let outer_cancel = Some(self.make_cancel_block(span));

        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    resource_ty: MirType::Void,
                    commits_grant: true,
                }),
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err: None,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                b.assign(
                    targets.result_local,
                    Rvalue::Use(Operand::Copy(Place::local(mtmp).class_field(1))),
                    span,
                );
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK),
                    vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
            },
        );
        Operand::move_local(scoped.result_local)
    }

    fn lower_mutex_update(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((mutex_op, mutex_ty)) = eval_rec else {
            return self.internal_error_operand("missing Mutex.update receiver", ret_ty, span);
        };
        let mutex_mty = self.ctx.lower_ty(&mutex_ty);
        let mtmp = self.b.new_temp(mutex_mty, Some("mutex".into()), span);
        self.b.assign(mtmp, Rvalue::Use(mutex_op), span);

        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("upd_fn".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let res_mty = self.lower_ty(ret_ty);
        let res_needs_arc = res_mty.needs_arc(&self.ctx.module);
        let outer_cancel = Some(self.make_cancel_block(span));

        let outer_err = self.scoped_error_target(span);
        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    resource_ty: MirType::Void,
                    commits_grant: true,
                }),
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                let cur = b.new_temp(res_mty.clone(), None, span);
                b.assign(
                    cur,
                    Rvalue::Use(Operand::Copy(Place::local(mtmp).class_field(1))),
                    span,
                );
                let new_val = b.new_temp(res_mty.clone(), None, span);
                let bb_after = b.new_block();
                b.call(
                    MirCallee::Closure(Place::local(cb_tmp)),
                    vec![Operand::copy_local(cur)],
                    Some(Place::local(new_val)),
                    bb_after,
                    Some(targets.err_block),
                    Some(targets.cancel_block),
                    false,
                    span,
                );
                b.switch_to_block(bb_after);
                if res_needs_arc {
                    b.make_shared(new_val, span);
                }
                b.assign(
                    Place::local(mtmp).class_field(1),
                    Rvalue::Use(Operand::move_local(new_val)),
                    span,
                );
                b.assign(
                    targets.result_local,
                    Rvalue::Use(Operand::move_local(cur)),
                    span,
                );
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK),
                    vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
            },
        );
        Operand::move_local(scoped.result_local)
    }

    fn lower_mutex_with_lock(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((mutex_op, mutex_ty)) = eval_rec else {
            return self.internal_error_operand("missing Mutex.withLock receiver", ret_ty, span);
        };
        let mutex_mty = self.ctx.lower_ty(&mutex_ty);
        let mtmp = self.b.new_temp(mutex_mty, Some("mutex".into()), span);
        self.b.assign(mtmp, Rvalue::Use(mutex_op), span);

        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("lock_fn".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let state_mty = match &mutex_ty {
            Ty::Opaque { args, .. } => args
                .first()
                .map(|t| self.ctx.lower_ty(t))
                .unwrap_or(MirType::Void),
            _ => MirType::Void,
        };
        let state_needs_arc = state_mty.needs_arc(&self.ctx.module);
        let res_mty = self.lower_ty(ret_ty);
        let pair_mty = MirType::Tuple(vec![state_mty.clone(), res_mty.clone()]);
        let outer_cancel = Some(self.make_cancel_block(span));

        let outer_err = self.scoped_error_target(span);
        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    resource_ty: MirType::Void,
                    commits_grant: true,
                }),
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                let cur = b.new_temp(state_mty, None, span);
                b.assign(
                    cur,
                    Rvalue::Use(Operand::Copy(Place::local(mtmp).class_field(1))),
                    span,
                );
                let pair = b.new_temp(pair_mty, None, span);
                let bb_after = b.new_block();
                b.call(
                    MirCallee::Closure(Place::local(cb_tmp)),
                    vec![Operand::move_local(cur)],
                    Some(Place::local(pair)),
                    bb_after,
                    Some(targets.err_block),
                    Some(targets.cancel_block),
                    false,
                    span,
                );
                b.switch_to_block(bb_after);
                if state_needs_arc {
                    b.make_shared(Place::local(pair).field(0), span);
                }
                b.assign(
                    Place::local(mtmp).class_field(1),
                    Rvalue::Use(Operand::Copy(Place::local(pair).field(0))),
                    span,
                );
                if !res_mty.is_void() {
                    b.assign(
                        targets.result_local,
                        Rvalue::Use(Operand::Copy(Place::local(pair).field(1))),
                        span,
                    );
                }
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK),
                    vec![Operand::Copy(Place::local(mtmp).class_field(0))],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
            },
        );
        if res_mty.is_void() {
            Operand::const_void()
        } else {
            Operand::move_local(scoped.result_local)
        }
    }

    /// Lowers `sync.withLocks(m1, m2, ..., mN) { s1, s2, ..., sN in ... }` (2..=10 arities)
    /// using `rt_mutex_lock_multi` (`commits_grant: true`) + `MirBuilder::lower_scoped` + `rt_mutex_unlock_multi`!
    fn lower_sync_with_locks(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        if args.len() < 3 {
            let mty = self.lower_ty(ret_ty);
            return self.ctx.default_const_operand(&mty);
        }
        let mutex_count = args.len() - 1;
        let mut mutex_tmps = Vec::with_capacity(mutex_count);
        let mut lock_ops = Vec::with_capacity(mutex_count);
        let mut state_mtys = Vec::with_capacity(mutex_count);
        for m_expr in &args[..mutex_count] {
            let mop = self.lower_expr(m_expr);
            if !self.is_live() {
                return Operand::const_void();
            }
            let m_ty = self.resolve_ty(&m_expr.ty);
            let m_mty = self.ctx.lower_ty(&m_ty);
            let mtmp = self.b.new_temp(m_mty, Some("mtx".into()), m_expr.span);
            self.b.assign(mtmp, Rvalue::Use(mop), m_expr.span);
            lock_ops.push(Operand::Copy(Place::local(mtmp).class_field(0)));
            mutex_tmps.push(mtmp);
            let s_mty = match &m_ty {
                Ty::Opaque { args, .. } => args
                    .first()
                    .map(|t| self.ctx.lower_ty(t))
                    .unwrap_or(MirType::Void),
                _ => MirType::Void,
            };
            state_mtys.push(s_mty);
        }

        let cb_expr = &args[mutex_count];
        let cb_op = self.lower_expr(cb_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&cb_expr.ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("with_locks_fn".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        // Pack raw `RtMutex*` lock pointers into an array buffer for `rt_mutex_lock_multi` / `rt_mutex_unlock_multi`.
        let arr_mty = MirType::array(MirType::RawPtr);
        let m_arr = self.b.new_temp(arr_mty, Some("lock_arr".into()), span);
        self.b.assign(
            m_arr,
            Rvalue::Aggregate {
                kind: AggregateKind::Array(MirType::RawPtr),
                operands: lock_ops,
            },
            span,
        );

        let res_mty = self.lower_ty(ret_ty);
        let cb_ret_mty = match self.resolve_ty(&cb_expr.ty) {
            Ty::Fn { ret, .. } => self.ctx.lower_ty(&ret),
            _ => res_mty.clone(),
        };
        let outer_cancel = Some(self.make_cancel_block(span));

        let outer_err = self.scoped_error_target(span);
        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK_MULTI),
                    args: vec![
                        Operand::copy_local(m_arr),
                        Operand::const_i64(mutex_count as i64),
                    ],
                    resource_ty: MirType::Void,
                    commits_grant: true,
                }),
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                let mut cb_args = Vec::with_capacity(mutex_tmps.len());
                for (&mtmp, smty) in mutex_tmps.iter().zip(state_mtys.iter()) {
                    let s = b.new_temp(smty.clone(), None, span);
                    b.assign(
                        s,
                        Rvalue::Use(Operand::Copy(Place::local(mtmp).class_field(1))),
                        span,
                    );
                    cb_args.push(Operand::move_local(s));
                }
                let raw_ret = b.new_temp(cb_ret_mty.clone(), None, span);
                let bb_after = b.new_block();
                b.call(
                    MirCallee::Closure(Place::local(cb_tmp)),
                    cb_args,
                    Some(Place::local(raw_ret)),
                    bb_after,
                    Some(targets.err_block),
                    Some(targets.cancel_block),
                    false,
                    span,
                );
                b.switch_to_block(bb_after);
                // Return shape is `((s1', ..., sN'), reply)` (2-element outer tuple whose
                // field 0 is the replacement tuple of length N and field 1 is `reply`).
                if let MirType::Tuple(elems) = &cb_ret_mty {
                    if elems.len() == 2
                        && let MirType::Tuple(repl_elems) = &elems[0]
                        && repl_elems.len() == mutex_tmps.len()
                    {
                        for (i, &mtmp) in mutex_tmps.iter().enumerate() {
                            b.assign(
                                Place::local(mtmp).class_field(1),
                                Rvalue::Use(Operand::Copy(Place::local(raw_ret).field(0).field(i))),
                                span,
                            );
                        }
                        if !res_mty.is_void() {
                            b.assign(
                                targets.result_local,
                                Rvalue::Use(Operand::Copy(Place::local(raw_ret).field(1))),
                                span,
                            );
                        }
                    } else if !elems.is_empty() && !res_mty.is_void() {
                        b.assign(
                            targets.result_local,
                            Rvalue::Use(Operand::Copy(
                                Place::local(raw_ret).field(elems.len() - 1),
                            )),
                            span,
                        );
                    }
                } else if !res_mty.is_void() {
                    b.assign(
                        targets.result_local,
                        Rvalue::Use(Operand::move_local(raw_ret)),
                        span,
                    );
                }
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK_MULTI),
                    vec![
                        Operand::copy_local(m_arr),
                        Operand::const_i64(mutex_count as i64),
                    ],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
            },
        );
        if res_mty.is_void() {
            Operand::const_void()
        } else {
            Operand::move_local(scoped.result_local)
        }
    }

    fn lower_semaphore_with_permit(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        is_try: bool,
        span: Span,
    ) -> Operand {
        let Some((sem_op, sem_ty)) = eval_rec else {
            return self.internal_error_operand(
                "missing Semaphore.withPermit receiver",
                ret_ty,
                span,
            );
        };
        let sem_mty = self.ctx.lower_ty(&sem_ty);
        let stmp = self.b.new_temp(sem_mty, Some("sem".into()), span);
        self.b.assign(stmp, Rvalue::Use(sem_op), span);

        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("permit_fn".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let res_mty = self.lower_ty(ret_ty);
        let outer_cancel = Some(self.make_cancel_block(span));

        if !is_try {
            let outer_err = self.scoped_error_target(span);
            let scoped = self.b.lower_scoped(
                ScopedSpec {
                    acquire: Some(AcquireSpec {
                        callee: MirCallee::runtime(symbols::RT_SEMAPHORE_ACQUIRE),
                        args: vec![Operand::copy_local(stmp)],
                        resource_ty: MirType::Void,
                        commits_grant: true,
                    }),
                    result_ty: res_mty.clone(),
                    child_scope_local: None,
                    outer_err,
                    outer_cancel,
                    span,
                },
                |b, _, targets| {
                    let dest = if res_mty.is_void() {
                        None
                    } else {
                        Some(Place::local(targets.result_local))
                    };
                    b.call(
                        MirCallee::Closure(Place::local(cb_tmp)),
                        Vec::new(),
                        dest,
                        targets.ok_block,
                        Some(targets.err_block),
                        Some(targets.cancel_block),
                        false,
                        span,
                    );
                },
                |b, _| {
                    let bb_done = b.new_block();
                    b.call(
                        MirCallee::runtime(symbols::RT_SEMAPHORE_RELEASE),
                        vec![Operand::copy_local(stmp)],
                        None,
                        bb_done,
                        None,
                        None,
                        false,
                        span,
                    );
                    b.switch_to_block(bb_done);
                },
            );
            return if res_mty.is_void() {
                Operand::const_void()
            } else {
                Operand::move_local(scoped.result_local)
            };
        }

        // `tryWithPermit`: `rt_semaphore_try_acquire` -> if 1 run scoped release, else `.none`.
        let out_eid = match res_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let inner_mty = match self.resolve_ty(ret_ty) {
            Ty::Optional(inner) => self.ctx.lower_ty(&inner),
            _ => MirType::Void,
        };
        let out = self
            .b
            .new_temp(res_mty, Some("try_permit_res".into()), span);
        let got = self.b.new_temp(MirType::u8(), None, span);
        self.emit_runtime_call(
            symbols::RT_SEMAPHORE_TRY_ACQUIRE,
            vec![Operand::copy_local(stmp)],
            Some(Place::local(got)),
            span,
        );
        let bb_got = self.b.new_block();
        let bb_busy = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(got), vec![(1, bb_got)], bb_busy, span);

        self.b.switch_to_block(bb_busy);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_got);
        let outer_err = self.scoped_error_target(span);
        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: None,
                result_ty: inner_mty.clone(),
                child_scope_local: None,
                outer_err,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                let dest = if inner_mty.is_void() {
                    None
                } else {
                    Some(Place::local(targets.result_local))
                };
                b.call(
                    MirCallee::Closure(Place::local(cb_tmp)),
                    Vec::new(),
                    dest,
                    targets.ok_block,
                    Some(targets.err_block),
                    Some(targets.cancel_block),
                    false,
                    span,
                );
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_SEMAPHORE_RELEASE),
                    vec![Operand::copy_local(stmp)],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_done);
            },
        );
        let some_payload = if inner_mty.is_void() {
            Operand::const_void()
        } else {
            Operand::move_local(scoped.result_local)
        };
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![some_payload],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    /// All four source operations publish their final argument. Lower the
    /// borrowed handles first and preserve the payload's ownership mode
    /// before ARC can turn a last use into a move.
    fn lower_publication(
        &mut self,
        symbol: &str,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let callee = MirCallee::runtime(symbol);
        let (Some((receiver, _)), Some((payload, handles))) = (eval_rec, args.split_last()) else {
            return self.internal_error_operand(
                "missing publication receiver or payload",
                ret_ty,
                span,
            );
        };
        let Some(publication) = callee.publication() else {
            return self.internal_error_operand("unknown publication operation", ret_ty, span);
        };
        let index = publication.payload();
        if index != args.len() {
            return self.internal_error_operand("invalid publication argument list", ret_ty, span);
        }
        let mut operands = Vec::with_capacity(index + 1);
        operands.push(receiver);
        for handle in handles {
            operands.push(self.lower_expr(handle));
            if !self.is_live() {
                return Operand::const_void();
            }
        }
        let value = self.lower_expr(payload);
        if !self.is_live() {
            return Operand::const_void();
        }
        let ty = self.lower_ty(&payload.ty);
        let handoff = ty.needs_arc(&self.ctx.module).then(|| {
            // Callback captures have already passed the task checks. Channel
            // elements can also carry private state via an exclusive move.
            let shareable = publication.is_callback(index) || ty.is_send(&self.ctx.module);
            let mode = if shareable
                && matches!(value, Operand::Copy(_))
                && !matches!(payload.kind, HirExprKind::Move { .. })
            {
                HandoffMode::ShareCopy
            } else {
                HandoffMode::Transfer
            };
            HandoffMeta::single(index, mode)
        });
        operands.push(value);

        let result = self.lower_ty(ret_ty);
        let out = (!result.is_void()).then(|| self.b.new_temp(result, None, span));
        let ok = self.b.new_block();
        let cancel = self.make_cancel_block(span);
        self.b.publish(
            callee,
            operands,
            out.map(Place::local),
            ok,
            None,
            Some(cancel),
            handoff,
            span,
        );
        self.b.switch_to_block(ok);
        out.map_or_else(Operand::const_void, Operand::move_local)
    }

    fn lower_channel_recv(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((ch_op, _)) = eval_rec else {
            return self.internal_error_operand("missing Channel.recv receiver", ret_ty, span);
        };
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, None, span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_CHANNEL_RECV),
            vec![ch_op],
            Some(Place::local(out)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::move_local(out)
    }

    fn lower_task_boundary(
        &mut self,
        symbol: &'static str,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let [limit, body] = args else {
            return self.internal_error_operand(
                "task boundary needs a limit or token and a body",
                ret_ty,
                span,
            );
        };
        let limit = self.lower_expr(limit);
        if !self.is_live() {
            return Operand::const_void();
        }
        let body = self.lower_expr(body);
        if !self.is_live() {
            return Operand::const_void();
        }
        let ty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(ty, Some("boundary_result".into()), span);
        let done = self.b.new_block();
        let cancel = self.make_cancel_block(span);
        self.b.call(
            MirCallee::runtime(symbol),
            vec![limit, body],
            Some(Place::local(out)),
            done,
            None,
            Some(cancel),
            false,
            span,
        );
        self.b.switch_to_block(done);
        Operand::move_local(out)
    }

    fn lower_tasks_par_race(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        if args.len() < 2 {
            return self.internal_error_operand("tasks.parRace requires 2 closures", ret_ty, span);
        }
        let a_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let b_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("race_res".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_TASKS_PAR_RACE),
            vec![a_op, b_op],
            Some(Place::local(out)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::move_local(out)
    }

    fn seq_elem_ty(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Array(e) | Ty::Set(e) => (**e).clone(),
            Ty::Opaque { def, args } if *def == WellKnown::Stream.def_id() => {
                args.first().cloned().unwrap_or(Ty::Void)
            }
            _ => Ty::Void,
        }
    }

    fn seq_elem_mty(&mut self, ty: &Ty) -> MirType {
        let elem = self.seq_elem_ty(ty);
        self.ctx.lower_ty(&elem)
    }

    // -----------------------------------------------------------------------
    // Extended Numeric Methods (`checkedDivide`, `abs`, `min`, `max`, `clamped`)
    // -----------------------------------------------------------------------

    fn lower_int_checked_div(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((lhs_op, lhs_ty)) = eval_rec else {
            return self.internal_error_operand("missing Int.checkedDivide receiver", ret_ty, span);
        };
        let rhs_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let kind = match lhs_ty {
            Ty::Int(k) => k,
            _ => finch_sema::IntKind::Int,
        };
        let int_mty = super::types::int_kind_to_mir(kind);
        let lhs = self.b.new_temp(int_mty.clone(), Some("div_l".into()), span);
        let rhs = self.b.new_temp(int_mty.clone(), Some("div_r".into()), span);
        self.b.assign(lhs, Rvalue::Use(lhs_op), span);
        self.b.assign(rhs, Rvalue::Use(rhs_op), span);

        let out_mty = self.lower_ty(ret_ty);
        let MirType::Enum(out_eid) = out_mty else {
            return Operand::const_void();
        };
        let out = self.b.new_temp(out_mty, Some("div_res".into()), span);

        let zero_c = Operand::Const(MirConst::Int {
            value: 0,
            bits: kind.bits(),
            signed: kind.is_signed(),
        });
        let is_zero = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_zero,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::copy_local(rhs),
                rhs: zero_c,
            },
            span,
        );
        let bb_none = self.b.new_block();
        let bb_chk_min = self.b.new_block();
        let bb_div = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(is_zero),
            vec![(1, bb_none)],
            if kind.is_signed() { bb_chk_min } else { bb_div },
            span,
        );

        self.b.switch_to_block(bb_chk_min);
        let is_min = self.b.new_temp(MirType::Bool, None, span);
        let is_neg1 = self.b.new_temp(MirType::Bool, None, span);
        let is_ovf = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_min,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::copy_local(lhs),
                rhs: Operand::Const(MirConst::Int {
                    value: kind.min_i128(),
                    bits: kind.bits(),
                    signed: true,
                }),
            },
            span,
        );
        self.b.assign(
            is_neg1,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::copy_local(rhs),
                rhs: Operand::Const(MirConst::Int {
                    value: -1,
                    bits: kind.bits(),
                    signed: true,
                }),
            },
            span,
        );
        self.b.assign(
            is_ovf,
            Rvalue::BinaryOp {
                op: BinaryOp::BitAnd,
                lhs: Operand::move_local(is_min),
                rhs: Operand::move_local(is_neg1),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(is_ovf),
            vec![(1, bb_none)],
            bb_div,
            span,
        );

        self.b.switch_to_block(bb_none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_div);
        let quot = self.b.new_temp(int_mty, None, span);
        self.b.assign(
            quot,
            Rvalue::BinaryOp {
                op: BinaryOp::Div,
                lhs: Operand::copy_local(lhs),
                rhs: Operand::copy_local(rhs),
            },
            span,
        );
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![Operand::move_local(quot)],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_int_abs(&mut self, eval_rec: Option<(Operand, Ty)>, span: Span) -> Operand {
        let Some((val_op, val_ty)) = eval_rec else {
            self.emit_internal_error("missing Int.abs receiver", span);
            return Operand::Const(MirConst::Int {
                value: 0,
                bits: 64,
                signed: true,
            });
        };
        let kind = match val_ty {
            Ty::Int(k) => k,
            _ => finch_sema::IntKind::Int,
        };
        let int_mty = super::types::int_kind_to_mir(kind);
        let x = self.b.new_temp(int_mty.clone(), Some("abs_x".into()), span);
        self.b.assign(x, Rvalue::Use(val_op), span);
        if !kind.is_signed() {
            return Operand::move_local(x);
        }
        let zero_c = Operand::Const(MirConst::Int {
            value: 0,
            bits: kind.bits(),
            signed: true,
        });
        let is_neg = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_neg,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(x),
                rhs: zero_c,
            },
            span,
        );
        let out = self.b.new_temp(int_mty, Some("abs_out".into()), span);
        let bb_neg = self.b.new_block();
        let bb_pos = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(is_neg), vec![(1, bb_neg)], bb_pos, span);
        self.b.switch_to_block(bb_neg);
        self.b.assign(
            out,
            Rvalue::UnaryOp {
                op: UnaryOp::Neg,
                operand: Operand::copy_local(x),
            },
            span,
        );
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_pos);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(x)), span);
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_int_min_max(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        is_min: bool,
        span: Span,
    ) -> Operand {
        let Some((lhs_op, lhs_ty)) = eval_rec else {
            self.emit_internal_error("missing Int.min/max receiver", span);
            return Operand::Const(MirConst::Int {
                value: 0,
                bits: 64,
                signed: true,
            });
        };
        let rhs_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let mty = self.ctx.lower_ty(&lhs_ty);
        let lhs = self.b.new_temp(mty.clone(), None, span);
        let rhs = self.b.new_temp(mty.clone(), None, span);
        self.b.assign(lhs, Rvalue::Use(lhs_op), span);
        self.b.assign(rhs, Rvalue::Use(rhs_op), span);
        let take_lhs = self.b.new_temp(MirType::Bool, None, span);
        let op = if is_min { BinaryOp::Lt } else { BinaryOp::Gt };
        self.b.assign(
            take_lhs,
            Rvalue::BinaryOp {
                op,
                lhs: Operand::copy_local(lhs),
                rhs: Operand::copy_local(rhs),
            },
            span,
        );
        let out = self.b.new_temp(mty, None, span);
        let bb_l = self.b.new_block();
        let bb_r = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(take_lhs), vec![(1, bb_l)], bb_r, span);
        self.b.switch_to_block(bb_l);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(lhs)), span);
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_r);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(rhs)), span);
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_int_clamped(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Some((val_op, val_ty)) = eval_rec else {
            self.emit_internal_error("missing Int.clamped receiver", span);
            return Operand::Const(MirConst::Int {
                value: 0,
                bits: 64,
                signed: true,
            });
        };
        let range_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let mty = self.ctx.lower_ty(&val_ty);
        let val = self.b.new_temp(mty.clone(), None, span);
        self.b.assign(val, Rvalue::Use(val_op), span);
        let range_mty = self.lower_ty(&args[0].ty);
        let range_tmp = self.b.new_temp(range_mty, None, span);
        self.b.assign(range_tmp, Rvalue::Use(range_op), span);

        let lo = self.b.new_temp(mty.clone(), None, span);
        let hi = self.b.new_temp(mty.clone(), None, span);
        self.b.assign(
            lo,
            Rvalue::Use(Operand::Copy(Place::local(range_tmp).field(0))),
            span,
        );
        self.b.assign(
            hi,
            Rvalue::Use(Operand::Copy(Place::local(range_tmp).field(1))),
            span,
        );
        let lt_op = BinaryOp::Lt;
        let gt_op = BinaryOp::Gt;

        let out = self.b.new_temp(mty, None, span);
        let is_low = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_low,
            Rvalue::BinaryOp {
                op: lt_op,
                lhs: Operand::copy_local(val),
                rhs: Operand::copy_local(lo),
            },
            span,
        );
        let bb_lo = self.b.new_block();
        let bb_chk_hi = self.b.new_block();
        let bb_hi = self.b.new_block();
        let bb_mid = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(is_low),
            vec![(1, bb_lo)],
            bb_chk_hi,
            span,
        );

        self.b.switch_to_block(bb_lo);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(lo)), span);
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_chk_hi);
        let is_high = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_high,
            Rvalue::BinaryOp {
                op: gt_op,
                lhs: Operand::copy_local(val),
                rhs: Operand::copy_local(hi),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(is_high), vec![(1, bb_hi)], bb_mid, span);

        self.b.switch_to_block(bb_hi);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(hi)), span);
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_mid);
        self.b
            .assign(out, Rvalue::Use(Operand::copy_local(val)), span);
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    // -----------------------------------------------------------------------
    // Extended Array Methods (`245..=264`)
    // -----------------------------------------------------------------------

    fn lower_array_get(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((arr_op, arr_ty)) = eval_rec else {
            return self.internal_error_operand("missing Array.get receiver", ret_ty, span);
        };
        let idx_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let idx = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(idx, Rvalue::Use(idx_op), span);

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let ge_zero = self.b.new_temp(MirType::Bool, None, span);
        let lt_len = self.b.new_temp(MirType::Bool, None, span);
        let ok = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            ge_zero,
            Rvalue::BinaryOp {
                op: BinaryOp::Ge,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(0),
            },
            span,
        );
        self.b.assign(
            lt_len,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::move_local(len),
            },
            span,
        );
        self.b.assign(
            ok,
            Rvalue::BinaryOp {
                op: BinaryOp::BitAnd,
                lhs: Operand::move_local(ge_zero),
                rhs: Operand::move_local(lt_len),
            },
            span,
        );

        let out_mty = self.lower_ty(ret_ty);
        let MirType::Enum(out_eid) = out_mty else {
            return Operand::const_void();
        };
        let out = self.b.new_temp(out_mty, None, span);
        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(ok), vec![(1, bb_some)], bb_none, span);

        self.b.switch_to_block(bb_some);
        let elem_mty = self.seq_elem_mty(&arr_ty);
        let elem = self.b.new_temp(elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![Operand::move_local(elem)],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_array_slice(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((arr_op, arr_ty)) = eval_rec else {
            return self.internal_error_operand("missing Array.slice receiver", ret_ty, span);
        };
        let range_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let range_mty = self.lower_ty(&args[0].ty);
        let range_tmp = self.b.new_temp(range_mty, None, span);
        self.b.assign(range_tmp, Rvalue::Use(range_op), span);

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let raw_start = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            raw_start,
            Rvalue::Use(Operand::Copy(Place::local(range_tmp).field(0))),
            span,
        );
        let raw_end = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            raw_end,
            Rvalue::Use(Operand::Copy(Place::local(range_tmp).field(1))),
            span,
        );

        // Clamp `start` to `0..=len` and `end` to `start..=len` before invoking bulk `rt_array_slice`.
        let start = self.b.new_local(MirType::i64(), true, None, span);
        self.b
            .assign(start, Rvalue::Use(Operand::copy_local(raw_start)), span);
        let s_lt_0 = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            s_lt_0,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(start),
                rhs: Operand::const_i64(0),
            },
            span,
        );
        let bb_s_zero = self.b.new_block();
        let bb_s_hi = self.b.new_block();
        let bb_s_len = self.b.new_block();
        let bb_e_hi = self.b.new_block();
        let bb_e_len = self.b.new_block();
        let bb_e_lo = self.b.new_block();
        let bb_e_start = self.b.new_block();
        let bb_call = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(s_lt_0),
            vec![(1, bb_s_zero)],
            bb_s_hi,
            span,
        );

        self.b.switch_to_block(bb_s_zero);
        self.b
            .assign(start, Rvalue::Use(Operand::const_i64(0)), span);
        self.b.goto(bb_e_hi, span);

        self.b.switch_to_block(bb_s_hi);
        let s_gt_len = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            s_gt_len,
            Rvalue::BinaryOp {
                op: BinaryOp::Gt,
                lhs: Operand::copy_local(start),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(s_gt_len),
            vec![(1, bb_s_len)],
            bb_e_hi,
            span,
        );

        self.b.switch_to_block(bb_s_len);
        self.b
            .assign(start, Rvalue::Use(Operand::copy_local(len)), span);
        self.b.goto(bb_e_hi, span);

        self.b.switch_to_block(bb_e_hi);
        let end = self.b.new_local(MirType::i64(), true, None, span);
        self.b
            .assign(end, Rvalue::Use(Operand::copy_local(raw_end)), span);
        let e_gt_len = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            e_gt_len,
            Rvalue::BinaryOp {
                op: BinaryOp::Gt,
                lhs: Operand::copy_local(end),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(e_gt_len),
            vec![(1, bb_e_len)],
            bb_e_lo,
            span,
        );

        self.b.switch_to_block(bb_e_len);
        self.b
            .assign(end, Rvalue::Use(Operand::copy_local(len)), span);
        self.b.goto(bb_e_lo, span);

        self.b.switch_to_block(bb_e_lo);
        let e_lt_s = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            e_lt_s,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(end),
                rhs: Operand::copy_local(start),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(e_lt_s),
            vec![(1, bb_e_start)],
            bb_call,
            span,
        );

        self.b.switch_to_block(bb_e_start);
        self.b
            .assign(end, Rvalue::Use(Operand::copy_local(start)), span);
        self.b.goto(bb_call, span);

        self.b.switch_to_block(bb_call);
        let out_mty = self.lower_ty(ret_ty);
        let out_arr = self.b.new_temp(out_mty, Some("arr_slice".into()), span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_SLICE,
            vec![
                Operand::move_local(arr_tmp),
                Operand::copy_local(start),
                Operand::copy_local(end),
            ],
            Some(Place::local(out_arr)),
            span,
        );
        Operand::move_local(out_arr)
    }

    fn emit_append_all_into(
        &mut self,
        dest: LocalId,
        source: LocalId,
        element_ty: MirType,
        span: Span,
    ) {
        let scan = self.begin_array_loop(source, span);
        let item = self.array_item(source, scan.index, element_ty, span);
        self.push_array_item(dest, Operand::move_local(item), span);
        self.finish_indexed_loop(scan, span);
    }

    fn lower_array_appending_contents_of(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((arr_op, arr_ty)) = eval_rec else {
            return self.internal_error_operand(
                "missing Array.appending(contentsOf:) receiver",
                ret_ty,
                span,
            );
        };
        let out_mty = self.lower_ty(ret_ty);
        let out_arr = self.b.new_local(out_mty, true, None, span);
        self.b.assign(out_arr, Rvalue::Use(arr_op), span);
        let Some(other) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let elem_mty = self.seq_elem_mty(&arr_ty);
        self.emit_append_all_into(out_arr, other, elem_mty, span);
        Operand::move_local(out_arr)
    }

    fn lower_array_inserting_at(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let Some(value) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let Some(at) = self.collection_argument(&args[1]) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let out_ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(out_ty, span);
        let len = self.array_length(array, span);

        // Stop at either the insertion point or the end. The position reached
        // by the prefix loop is the start of the suffix, even for at < 0.
        let prefix = self.begin_indexed_loop(Operand::const_i64(0), len, span);
        let split = prefix.index;
        let before = self.b.new_temp(MirType::Bool, None, span);
        let copy = self.b.new_block();
        self.b.assign(
            before,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(split),
                rhs: Operand::copy_local(at),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(before),
            vec![(1, copy)],
            prefix.done,
            span,
        );
        self.b.switch_to_block(copy);
        let item = self.array_item(array, split, ty.clone(), span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.finish_indexed_loop(prefix, span);
        self.push_array_item(result, Operand::move_local(value), span);

        let suffix = self.begin_indexed_loop(Operand::copy_local(split), len, span);
        let item = self.array_item(array, suffix.index, ty, span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.finish_indexed_loop(suffix, span);
        Operand::move_local(result)
    }

    fn lower_array_removing_at(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let Some(at) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let out_ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(out_ty, span);
        let scan = self.begin_array_loop(array, span);
        let skip = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            skip,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::copy_local(scan.index),
                rhs: Operand::copy_local(at),
            },
            span,
        );
        let copy = self.b.new_block();
        let advance = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(skip), vec![(1, advance)], copy, span);
        self.b.switch_to_block(copy);
        let item = self.array_item(array, scan.index, ty, span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.b.goto(advance, span);
        self.b.switch_to_block(advance);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_array_removing_end(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        remove_first: bool,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let out_ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(out_ty, span);
        let len = self.array_length(array, span);
        let (start, end) = if remove_first {
            (1, len)
        } else {
            let end = self.b.new_temp(MirType::i64(), None, span);
            self.b.assign(
                end,
                Rvalue::BinaryOp {
                    op: BinaryOp::WrapSub,
                    lhs: Operand::copy_local(len),
                    rhs: Operand::const_i64(1),
                },
                span,
            );
            (0, end)
        };
        let scan = self.begin_indexed_loop(Operand::const_i64(start), end, span);
        let item = self.array_item(array, scan.index, ty, span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_array_replacing_at(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((arr_op, _arr_ty)) = eval_rec else {
            return self.internal_error_operand(
                "missing Array.replacing(at:with:) receiver",
                ret_ty,
                span,
            );
        };
        let at_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let at = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(at, Rvalue::Use(at_op), span);
        let value_ty = self.lower_ty(&args[1].ty);
        let value = self.b.new_temp(value_ty, None, span);
        self.b.assign(value, Rvalue::Use(val_op), span);
        self.array_replace(arr_op, at, value, ret_ty, span)
    }

    pub(super) fn array_replace(
        &mut self,
        array: Operand,
        at: LocalId,
        value: LocalId,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(ty);
        let result = self.b.new_local(ty, true, None, span);
        self.b.assign(result, Rvalue::Use(array), span);
        self.b.assign(
            Place::local(result).index(at),
            Rvalue::Use(Operand::move_local(value)),
            span,
        );
        Operand::move_local(result)
    }

    /// Append without a cancellation check. The caller's field is empty
    /// until the whole result is stored, and an early exit would lose it.
    pub(super) fn array_append_all(
        &mut self,
        array: Operand,
        more: LocalId,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(ty);
        let MirType::Array(element) = ty.clone() else {
            return self.internal_error_operand("append to a non-array", &Ty::Void, span);
        };
        let result = self.b.new_local(ty, true, None, span);
        self.b.assign(result, Rvalue::Use(array), span);
        let scan = self.begin_array_loop(more, span);
        let item = self.array_item(more, scan.index, *element, span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.advance_indexed_loop(&scan, span);
        self.b.goto(scan.header, span);
        self.b.switch_to_block(scan.done);
        Operand::move_local(result)
    }

    fn lower_array_reversed(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let ty = self.ctx.lower_ty(&element);
        let out_ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(out_ty, span);
        let len = self.array_length(array, span);
        let last = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            last,
            Rvalue::BinaryOp {
                op: BinaryOp::WrapSub,
                lhs: Operand::copy_local(len),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        let scan = self.begin_indexed_loop(Operand::const_i64(0), len, span);
        let index = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            index,
            Rvalue::BinaryOp {
                op: BinaryOp::WrapSub,
                lhs: Operand::copy_local(last),
                rhs: Operand::copy_local(scan.index),
            },
            span,
        );
        let item = self.array_item(array, index, ty, span);
        self.push_array_item(result, Operand::move_local(item), span);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_array_sorted(
        &mut self,
        receiver: Option<(Operand, Ty)>,
        cmp_arg: Option<&HirExpr>,
        span: Span,
    ) -> Operand {
        let Some((array, element)) = self.array_input(receiver, span) else {
            return Operand::const_void();
        };
        let comparator = if let Some(expr) = cmp_arg {
            let Some(callback) = self.collection_argument(expr) else {
                return Operand::const_void();
            };
            Some(callback)
        } else {
            None
        };
        self.emit_sorted(array, &element, comparator, span)
    }

    fn lower_array_cursor(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Some((arr_op, arr_ty)) = eval_rec else {
            self.emit_internal_error("missing Array.cursor receiver", span);
            return Operand::Const(MirConst::NullPtr);
        };
        for a in args {
            let _ = self.lower_expr(a);
            if !self.is_live() {
                return Operand::const_void();
            }
        }
        Operand::move_local(self.open_position(arr_op, &arr_ty, None, span))
    }

    // -----------------------------------------------------------------------
    // Extended Dictionary & Set Methods
    // -----------------------------------------------------------------------

    fn lower_dict_get_default(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((rec, rec_ty)) = eval_rec else {
            return self.internal_error_operand(
                "missing Dict.get(default:) receiver",
                ret_ty,
                span,
            );
        };
        let key_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let def_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_ty = match &rec_ty {
            Ty::Dict(_, v) => (**v).clone(),
            _ => self.resolve_ty(ret_ty),
        };
        let opt_eid = self.ctx.ensure_optional_enum(&val_ty);
        let opt_tmp = self.b.new_temp(MirType::Enum(opt_eid), None, span);
        self.emit_runtime_call(
            symbols::RT_DICT_GET,
            vec![rec, key_op],
            Some(Place::local(opt_tmp)),
            span,
        );
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, None, span);
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);
        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_some)],
            bb_none,
            span,
        );
        self.b.switch_to_block(bb_some);
        self.b.assign(
            out,
            Rvalue::Use(Operand::Copy(
                Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
            )),
            span,
        );
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_none);
        self.b.assign(out, Rvalue::Use(def_op), span);
        self.b.goto(bb_join, span);
        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_dict_transform(
        &mut self,
        method: WellKnown,
        receiver: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some((value, ty)) = receiver else {
            return self.internal_error_operand("expected a dictionary receiver", ret_ty, span);
        };
        let dict_ty = self.ctx.lower_ty(&ty);
        let MirType::Dict(key_ty, value_ty) = dict_ty.clone() else {
            return self.internal_error_operand("invalid dictionary layout", ret_ty, span);
        };
        let dict = self.b.new_temp(dict_ty, None, span);
        self.b.assign(dict, Rvalue::Use(value), span);
        let Some(callback) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let out_ty = self.lower_ty(ret_ty);
        let MirType::Dict(_, mapped_ty) = &out_ty else {
            return self.internal_error_operand("expected a dictionary result", ret_ty, span);
        };

        // Keys and values use the same snapshot and therefore the same indices.
        let keys = self.b.new_temp(MirType::Array(key_ty.clone()), None, span);
        let values = self
            .b
            .new_temp(MirType::Array(value_ty.clone()), None, span);
        self.emit_runtime_call(
            "rt_dict_keys_array",
            vec![Operand::copy_local(dict)],
            Some(Place::local(keys)),
            span,
        );
        self.emit_runtime_call(
            "rt_dict_values_array",
            vec![Operand::copy_local(dict)],
            Some(Place::local(values)),
            span,
        );
        let result = self.empty_buffer(out_ty.clone(), span);
        let scan = self.begin_array_loop(keys, span);
        let key = self.array_item(keys, scan.index, *key_ty, span);
        let value = self.array_item(values, scan.index, *value_ty, span);
        let advance = self.b.new_block();
        let (key, value) = if method == WellKnown::DictFilterMethod {
            let keep = self.b.new_temp(MirType::Bool, None, span);
            self.collection_callback(
                callback,
                vec![Operand::copy_local(key), Operand::copy_local(value)],
                Some(keep),
                span,
            );
            let insert = self.b.new_block();
            self.b
                .switch_int(Operand::move_local(keep), vec![(1, insert)], advance, span);
            self.b.switch_to_block(insert);
            (Operand::copy_local(key), Operand::copy_local(value))
        } else {
            let mapped = self.b.new_temp((**mapped_ty).clone(), None, span);
            self.collection_callback(
                callback,
                vec![Operand::move_local(value)],
                Some(mapped),
                span,
            );
            (Operand::move_local(key), Operand::move_local(mapped))
        };
        let next = self.b.new_temp(out_ty, None, span);
        self.emit_runtime_call(
            symbols::RT_DICT_INSERT,
            vec![Operand::copy_local(result), key, value],
            Some(Place::local(next)),
            span,
        );
        self.b
            .assign(result, Rvalue::Use(Operand::move_local(next)), span);
        self.b.goto(advance, span);
        self.b.switch_to_block(advance);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_set_from(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let Some(array) = self.collection_argument(&args[0]) else {
            return Operand::const_void();
        };
        let source = self.resolve_ty(&args[0].ty);
        let element = self.seq_elem_mty(&source);
        let ty = self.lower_ty(ret_ty);
        let result = self.empty_buffer(ty.clone(), span);
        let scan = self.begin_array_loop(array, span);
        let item = self.array_item(array, scan.index, element, span);
        let next = self.b.new_temp(ty, None, span);
        self.emit_runtime_call(
            symbols::RT_SET_INSERT,
            vec![Operand::copy_local(result), Operand::move_local(item)],
            Some(Place::local(next)),
            span,
        );
        self.b
            .assign(result, Rvalue::Use(Operand::move_local(next)), span);
        self.finish_indexed_loop(scan, span);
        Operand::move_local(result)
    }

    fn lower_stream_builtin(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let out_resolved = self.resolve_ty(ret_ty);
        let out_mty = self.ctx.lower_ty(&out_resolved);
        match wk {
            WellKnown::ArrayStreamMethod
            | WellKnown::SetStreamMethod
            | WellKnown::RangeStreamMethod
            | WellKnown::ClosedRangeStreamMethod
            | WellKnown::StreamStreamMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand("missing .stream() receiver", ret_ty, span);
                };
                self.ensure_stream_operand(rec, &rec_ty, span)
            }
            WellKnown::StreamBufferMethod | WellKnown::ArrayBufferMethod => {
                let cap_op = args
                    .first()
                    .map(|a| self.lower_expr(a))
                    .unwrap_or_else(|| Operand::const_i64(1));
                if !self.is_live() {
                    return Operand::const_void();
                }
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand("missing .buffer() receiver", ret_ty, span);
                };
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self.b.new_temp(out_mty, Some("buf_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_BUFFER,
                    vec![up, cap_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamLatestMethod | WellKnown::ArrayLatestMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand("missing .latest() receiver", ret_ty, span);
                };
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self.b.new_temp(out_mty, Some("latest_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_LATEST,
                    vec![up],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamToArrayMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing .toArray() receiver",
                        ret_ty,
                        span,
                    );
                };
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self.b.new_temp(out_mty, Some("stream_arr".into()), span);
                let bb_ok = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::runtime(symbols::RT_STREAM_TO_ARRAY),
                    vec![up],
                    Some(Place::local(out)),
                    bb_ok,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                Operand::move_local(out)
            }
            WellKnown::StreamMapMethod | WellKnown::StreamFilterMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Stream.map/filter receiver",
                        ret_ty,
                        span,
                    );
                };
                let cb_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self.b.new_temp(out_mty, Some("stream_op".into()), span);
                let sym = if wk == WellKnown::StreamMapMethod {
                    symbols::RT_STREAM_MAP
                } else {
                    symbols::RT_STREAM_FILTER
                };
                self.emit_runtime_call(sym, vec![up, cb_op], Some(Place::local(out)), span);
                Operand::move_local(out)
            }
            WellKnown::StreamBatchedMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Stream.batched receiver",
                        ret_ty,
                        span,
                    );
                };
                let size_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let flush_op = if args.len() >= 2 {
                    self.lower_expr(&args[1])
                } else {
                    Operand::const_i64(0)
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self
                    .b
                    .new_temp(out_mty, Some("batched_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_BATCHED,
                    vec![up, size_op, flush_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamParMapMethod | WellKnown::StreamParMapOrderedMethod => {
                let ordered = wk == WellKnown::StreamParMapOrderedMethod;
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Stream.parMap receiver",
                        ret_ty,
                        span,
                    );
                };
                let (limit_op, max_op, cb_expr) = match args.len() {
                    1 => (Operand::const_i64(0), Operand::const_i64(0), &args[0]),
                    2 => (self.lower_expr(&args[0]), Operand::const_i64(0), &args[1]),
                    _ => (
                        self.lower_expr(&args[0]),
                        self.lower_expr(&args[1]),
                        &args[2],
                    ),
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let cb_op = self.lower_expr(cb_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self
                    .b
                    .new_temp(out_mty, Some("par_map_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_PAR_MAP,
                    vec![up, limit_op, max_op, Operand::const_bool(ordered), cb_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamTryMapMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Stream.tryMap receiver",
                        ret_ty,
                        span,
                    );
                };
                let cb_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let rec_resolved = self.resolve_ty(&rec_ty);
                let in_res_ty = match &rec_resolved {
                    Ty::Opaque { args: targs, .. } => targs.first().cloned().unwrap_or(Ty::Void),
                    _ => Ty::Void,
                };
                let out_resolved = self.resolve_ty(ret_ty);
                let out_res_ty = match &out_resolved {
                    Ty::Opaque { args: targs, .. } => targs.first().cloned().unwrap_or(Ty::Void),
                    _ => Ty::Void,
                };
                let cb_ty = self.resolve_ty(&args[0].ty);
                let wrapped =
                    self.wrap_try_map_closure(cb_op, &cb_ty, &in_res_ty, &out_res_ty, span);
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self
                    .b
                    .new_temp(out_mty, Some("try_map_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_MAP,
                    vec![up, wrapped],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamTryParMapMethod | WellKnown::StreamTryParMapOrderedMethod => {
                let ordered = wk == WellKnown::StreamTryParMapOrderedMethod;
                let Some((rec, rec_ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing Stream.tryParMap receiver",
                        ret_ty,
                        span,
                    );
                };
                let (limit_op, max_op, cb_expr) = match args.len() {
                    1 => (Operand::const_i64(0), Operand::const_i64(0), &args[0]),
                    2 => (self.lower_expr(&args[0]), Operand::const_i64(0), &args[1]),
                    _ => (
                        self.lower_expr(&args[0]),
                        self.lower_expr(&args[1]),
                        &args[2],
                    ),
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let cb_op = self.lower_expr(cb_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let rec_resolved = self.resolve_ty(&rec_ty);
                let in_res_ty = match &rec_resolved {
                    Ty::Opaque { args: targs, .. } => targs.first().cloned().unwrap_or(Ty::Void),
                    _ => Ty::Void,
                };
                let out_resolved = self.resolve_ty(ret_ty);
                let out_res_ty = match &out_resolved {
                    Ty::Opaque { args: targs, .. } => targs.first().cloned().unwrap_or(Ty::Void),
                    _ => Ty::Void,
                };
                let cb_ty = self.resolve_ty(&cb_expr.ty);
                let wrapped =
                    self.wrap_try_map_closure(cb_op, &cb_ty, &in_res_ty, &out_res_ty, span);
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let out = self
                    .b
                    .new_temp(out_mty, Some("try_par_map_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_PAR_MAP,
                    vec![up, limit_op, max_op, Operand::const_bool(ordered), wrapped],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamParEachMethod => {
                let Some((rec, rec_ty)) = eval_rec else {
                    return Operand::const_void();
                };
                let (limit_op, cb_expr) = if args.len() >= 2 {
                    (self.lower_expr(&args[0]), &args[1])
                } else {
                    (Operand::const_i64(0), &args[0])
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let cb_op = self.lower_expr(cb_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let up = self.ensure_stream_operand(rec, &rec_ty, span);
                let bb_ok = self.b.new_block();
                let cancel = Some(self.make_cancel_block(span));
                self.b.call(
                    MirCallee::runtime(symbols::RT_STREAM_PAR_EACH),
                    vec![up, limit_op, cb_op],
                    None,
                    bb_ok,
                    None,
                    cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                Operand::const_void()
            }
            WellKnown::StreamsChain | WellKnown::StreamsMerge | WellKnown::StreamsZip => {
                let left_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let right_op = self.lower_expr(&args[1]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let left_s = self.ensure_stream_operand(left_op, &args[0].ty, span);
                let right_s = self.ensure_stream_operand(right_op, &args[1].ty, span);
                let sym = match wk {
                    WellKnown::StreamsChain => symbols::RT_STREAM_CHAIN,
                    WellKnown::StreamsMerge => symbols::RT_STREAM_MERGE_TWO,
                    _ => symbols::RT_STREAM_ZIP,
                };
                let out = self.b.new_temp(out_mty, Some("comb_stream".into()), span);
                self.emit_runtime_call(sym, vec![left_s, right_s], Some(Place::local(out)), span);
                Operand::move_local(out)
            }
            WellKnown::StreamsMergeCollection => {
                let feeds_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let feeds_ty = self.resolve_ty(&args[0].ty);
                let inner_ty = self.seq_elem_ty(&feeds_ty);
                let elem_mty = self.seq_elem_mty(&out_resolved);
                let streams_arr_op = if matches!(
                    &inner_ty,
                    Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id()
                ) {
                    feeds_op
                } else {
                    // Convert `[Array<T>]` / `[Set<T>]` / `[Range<Int>]` -> `[Stream<T>]`.
                    let feeds_mty = self.ctx.lower_ty(&feeds_ty);
                    let feeds_tmp = self.b.new_temp(feeds_mty, None, span);
                    self.b.assign(feeds_tmp, Rvalue::Use(feeds_op), span);
                    let stream_arr_mty = MirType::array(MirType::stream(elem_mty));
                    let s_arr = self.empty_buffer(stream_arr_mty, span);
                    let item_mty = self.ctx.lower_ty(&inner_ty);
                    let scan = self.begin_array_loop(feeds_tmp, span);
                    let item = self.array_item(feeds_tmp, scan.index, item_mty, span);
                    let stream =
                        self.ensure_stream_operand(Operand::move_local(item), &inner_ty, span);
                    self.push_array_item(s_arr, stream, span);
                    self.finish_indexed_loop(scan, span);
                    Operand::move_local(s_arr)
                };
                let out = self.b.new_temp(out_mty, Some("merge_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_MERGE_ARRAY,
                    vec![streams_arr_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamsWorklist => {
                let seeds_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let (limit_op, max_op, worker_expr) = match args.len() {
                    2 => (Operand::const_i64(0), Operand::const_i64(0), &args[1]),
                    3 => (self.lower_expr(&args[1]), Operand::const_i64(0), &args[2]),
                    _ => (
                        self.lower_expr(&args[1]),
                        self.lower_expr(&args[2]),
                        &args[3],
                    ),
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let worker_op = self.lower_expr(worker_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let out = self
                    .b
                    .new_temp(out_mty, Some("worklist_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_WORKLIST,
                    vec![seeds_op, limit_op, max_op, worker_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamsWorklistDedup => {
                if let Ty::Fn { ret, .. } = self.resolve_ty(&args[1].ty) {
                    self.ctx.lower_key_type(&ret);
                }
                let seeds_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let key_op = self.lower_expr(&args[1]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let (limit_op, max_op, worker_expr) = match args.len() {
                    3 => (Operand::const_i64(0), Operand::const_i64(0), &args[2]),
                    4 => (self.lower_expr(&args[2]), Operand::const_i64(0), &args[3]),
                    _ => (
                        self.lower_expr(&args[2]),
                        self.lower_expr(&args[3]),
                        &args[4],
                    ),
                };
                if !self.is_live() {
                    return Operand::const_void();
                }
                let worker_op = self.lower_expr(worker_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let out = self
                    .b
                    .new_temp(out_mty, Some("worklist_stream".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STREAM_WORKLIST,
                    vec![seeds_op, limit_op, max_op, key_op, worker_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::FeederPushMethod => {
                let Some((rec, _)) = eval_rec else {
                    return Operand::const_bool(false);
                };
                let item_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let out = self.b.new_temp(MirType::Bool, Some("pushed".into()), span);
                self.emit_runtime_call(
                    symbols::RT_FEEDER_PUSH,
                    vec![rec, item_op],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::FeederPushAllMethod => {
                let Some((rec, _)) = eval_rec else {
                    return Operand::const_void();
                };
                let items_op = self.lower_expr(&args[0]);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.emit_runtime_call(
                    symbols::RT_FEEDER_PUSH_ALL,
                    vec![rec, items_op],
                    None,
                    span,
                );
                Operand::const_void()
            }
            WellKnown::FeederCloseMethod => {
                if let Some((rec, _)) = eval_rec {
                    self.emit_runtime_call(symbols::RT_FEEDER_CLOSE, vec![rec], None, span);
                }
                Operand::const_void()
            }
            _ => {
                for a in args {
                    let _ = self.lower_expr(a);
                }
                let out = self
                    .b
                    .new_temp(out_mty.clone(), Some("stream".into()), span);
                self.b.assign(
                    out,
                    Rvalue::Use(self.ctx.default_const_operand(&out_mty)),
                    span,
                );
                Operand::move_local(out)
            }
        }
    }

    fn lower_io_builtin(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let mut call_args = Vec::new();
        if let Some((rec, _)) = eval_rec {
            call_args.push(rec);
        }
        for a in args {
            let op = self.lower_expr(a);
            if !self.is_live() {
                return Operand::const_void();
            }
            call_args.push(op);
        }

        if wk == WellKnown::ListenerConnectionsMethod {
            let Some(listener_op) = call_args.into_iter().next() else {
                return self.internal_error_operand(
                    "missing Listener.connections receiver",
                    ret_ty,
                    span,
                );
            };
            let box_cid = self.ctx.ensure_listener_box_class();
            let box_local =
                self.b
                    .new_temp(MirType::Class(box_cid), Some("listener_box".into()), span);
            self.b.assign(
                box_local,
                Rvalue::AllocClass {
                    class_id: box_cid,
                    fields: vec![listener_op],
                },
                span,
            );
            let out_mty = self.lower_ty(ret_ty);
            let out = self.b.new_temp(out_mty, Some("conn_stream".into()), span);
            self.emit_runtime_call(
                symbols::RT_LISTENER_CONNECTIONS_STREAM,
                vec![Operand::copy_local(box_local)],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }

        let (sym, is_cancellable_io) = match wk {
            WellKnown::ListenerBindMethod => ("rt_finch_listener_bind", true),
            WellKnown::ListenerAcceptMethod => ("rt_finch_listener_accept", true),
            WellKnown::ListenerLocalPortMethod => ("rt_finch_listener_local_port", false),
            WellKnown::ListenerCloseMethod => ("rt_finch_listener_close", false),
            WellKnown::UdpBind => ("rt_finch_udp_bind", true),
            WellKnown::UdpConnect => ("rt_finch_udp_connect", true),
            WellKnown::UdpLocal => ("rt_finch_udp_local", true),
            WellKnown::UdpPeer => ("rt_finch_udp_peer", true),
            WellKnown::UdpSend => ("rt_finch_udp_send", true),
            WellKnown::UdpSendTo => ("rt_finch_udp_send_to", true),
            WellKnown::UdpReceive => ("rt_finch_udp_receive", true),
            WellKnown::UdpClose => ("rt_finch_udp_close", false),
            WellKnown::SocketConnectMethod => ("rt_finch_socket_connect", true),
            WellKnown::SocketConnectHostMethod => ("rt_finch_socket_connect_host", true),
            WellKnown::SocketPeerEndpointMethod => ("rt_finch_socket_peer_endpoint", true),
            WellKnown::SocketReadMethod => ("rt_finch_socket_read", true),
            WellKnown::SocketReadByteMethod => ("rt_finch_socket_read_byte", true),
            WellKnown::SocketReadLineMethod => ("rt_finch_socket_read_line", true),
            WellKnown::SocketWriteAllMethod => ("rt_finch_socket_write_all", true),
            WellKnown::SocketWriteBytesMethod => ("rt_finch_socket_write_bytes", true),
            WellKnown::SocketCloseMethod => ("rt_finch_socket_close", false),
            WellKnown::FileOpenMethod => ("rt_finch_file_open", true),
            WellKnown::FileOpenReadOnlyMethod => ("rt_finch_file_open_read_only", true),
            WellKnown::FileReadLineMethod => ("rt_finch_file_read_line", true),
            WellKnown::FileReadAllMethod => ("rt_finch_file_read_all", true),
            WellKnown::FileWriteAllMethod => ("rt_finch_file_write_all", true),
            WellKnown::FileWriteBytesMethod => ("rt_finch_file_write_bytes", true),
            WellKnown::FileReaderMethod => ("rt_finch_file_reader", true),
            WellKnown::FileCloseMethod => ("rt_finch_file_close", false),
            WellKnown::ReaderReadLineMethod => ("rt_finch_reader_read_line", true),
            WellKnown::ReaderReadBytesMethod => ("rt_finch_reader_read_bytes", true),
            _ => {
                let out_mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(out_mty.clone(), None, span);
                self.b.assign(
                    out,
                    Rvalue::Use(self.ctx.default_const_operand(&out_mty)),
                    span,
                );
                return Operand::move_local(out);
            }
        };

        let out_mty = self.lower_ty(ret_ty);
        let dest = if out_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(out_mty, Some("io_res".into()), span))
        };
        let bb_ok = self.b.new_block();
        let cancel = if is_cancellable_io && self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };
        self.b.call(
            MirCallee::runtime(sym),
            call_args,
            dest.map(Place::local),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        dest.map_or_else(Operand::const_void, Operand::move_local)
    }
}

#[derive(Clone, Copy)]
enum OptComb {
    Map,
    AndThen,
    UnwrapOr,
}

#[derive(Clone, Copy)]
enum ResComb {
    Map,
    MapError,
    AndThen,
    UnwrapOr,
}

#[derive(Clone, Copy)]
enum CheckedOp {
    Add,
    Sub,
    Mul,
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers IEEE-754 `Float64` classification (`isNaN`, `isInfinite`,
    /// `isFinite`, `isSignNegative`) via zero-cost bitcast and integer masks.
    pub(super) fn lower_float64_classify(
        &mut self,
        val: Operand,
        kind: &str,
        span: Span,
    ) -> Operand {
        let bits = self
            .b
            .new_temp(MirType::u64(), Some("f64_bits".into()), span);
        self.b.assign(
            bits,
            Rvalue::UnaryOp {
                op: UnaryOp::FloatToBits,
                operand: val,
            },
            span,
        );
        let out = self.b.new_temp(MirType::Bool, None, span);
        if kind == "isSignNegative" {
            let sign = self.b.new_temp(MirType::u64(), None, span);
            self.b.assign(
                sign,
                Rvalue::BinaryOp {
                    op: BinaryOp::Shr,
                    lhs: Operand::move_local(bits),
                    rhs: Operand::Const(MirConst::u64(63)),
                },
                span,
            );
            self.b.assign(
                out,
                Rvalue::BinaryOp {
                    op: BinaryOp::Ne,
                    lhs: Operand::move_local(sign),
                    rhs: Operand::Const(MirConst::u64(0)),
                },
                span,
            );
            return Operand::move_local(out);
        }
        let abs_bits = self.b.new_temp(MirType::u64(), None, span);
        self.b.assign(
            abs_bits,
            Rvalue::BinaryOp {
                op: BinaryOp::BitAnd,
                lhs: Operand::move_local(bits),
                rhs: Operand::Const(MirConst::u64(0x7FFF_FFFF_FFFF_FFFF)),
            },
            span,
        );
        let cmp_op = match kind {
            "isNaN" => BinaryOp::Gt,
            "isInfinite" => BinaryOp::Eq,
            _ => BinaryOp::Lt, // isFinite
        };
        self.b.assign(
            out,
            Rvalue::BinaryOp {
                op: cmp_op,
                lhs: Operand::move_local(abs_bits),
                rhs: Operand::Const(MirConst::u64(0x7FF0_0000_0000_0000)),
            },
            span,
        );
        Operand::move_local(out)
    }
}
