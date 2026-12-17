//! Standard library & prelude intrinsic lowering (`WellKnown` functions and methods)
//! mapped onto `finch_abi::symbols::RT_*` C ABI helpers and structured MIR control flow.
//!
//! IMPORTANT: Every `match` on `WellKnown` MUST have a `_ =>` fallback arm so
//! new `WellKnown` variants (`>= 200`) added in parallel never break compilation.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{DefId, HirExpr, HirExprKind, Ty, WellKnown};

use crate::builder::{AcquireSpec, ScopedSpec};
use crate::ir::{
    AggregateKind, BinaryOp, HandoffArg, HandoffMeta, HandoffMode, LocalId, MirCallee, MirConst,
    MirType, Operand, Place, Rvalue, TrapReason, UnaryOp,
};

use super::fn_lower::{CleanupFrame, FnLowerer, LocalBinding};
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Returns `true` if `wk` has dedicated intrinsic lowering in `builtins.rs` / `codecs.rs`.
    pub fn is_handled_well_known(&self, wk: WellKnown) -> bool {
        matches!(
            wk,
            WellKnown::Print
                | WellKnown::Assert
                | WellKnown::Precondition
                | WellKnown::Scoped
                | WellKnown::ScopedAcquire
                | WellKnown::WithScope
                | WellKnown::TasksWithTimeout
                | WellKnown::TasksWithCancellation
                | WellKnown::TasksParRace
                | WellKnown::TasksSleep
                | WellKnown::TasksYieldNow
                | WellKnown::SyncWithLocks2
                | WellKnown::SyncWithLocks3
                | WellKnown::SyncWithLocks4
                | WellKnown::SyncWithLocks5
                | WellKnown::SyncWithLocks6
                | WellKnown::SyncWithLocks7
                | WellKnown::SyncWithLocks8
                | WellKnown::SyncWithLocks9
                | WellKnown::SyncWithLocks10
                | WellKnown::StreamsMerge
                | WellKnown::StreamsChain
                | WellKnown::StreamsZip
                | WellKnown::JsonEncode
                | WellKnown::JsonDecode
                | WellKnown::JsonDecodeInt
                | WellKnown::JsonQuote
                | WellKnown::TinyEncode
                | WellKnown::TinyDecode
                | WellKnown::ScopeSpawnMethod
                | WellKnown::ScopeServeMethod
                | WellKnown::ServiceCallMethod
                | WellKnown::ArrayParMapMethod
                | WellKnown::ArrayParEachMethod
                | WellKnown::ArrayForEachMethod
                | WellKnown::ArrayMapMethod
                | WellKnown::ArrayFilterMethod
                | WellKnown::ArrayAppendingMethod
                | WellKnown::ArrayContainsMethod
                | WellKnown::ArrayContainsWhereMethod
                | WellKnown::ResultMapMethod
                | WellKnown::ResultMapErrorMethod
                | WellKnown::ResultAndThenMethod
                | WellKnown::ResultUnwrapOrMethod
                | WellKnown::OptionalMapMethod
                | WellKnown::OptionalAndThenMethod
                | WellKnown::OptionalUnwrapOrMethod
                | WellKnown::MutexReadMethod
                | WellKnown::MutexUpdateMethod
                | WellKnown::MutexWithLockMethod
                | WellKnown::MutexUnlockMethod
                | WellKnown::SemaphoreAcquireMethod
                | WellKnown::SemaphoreTryAcquireMethod
                | WellKnown::SemaphoreReleaseMethod
                | WellKnown::SemaphoreWithPermitMethod
                | WellKnown::SemaphoreTryWithPermitMethod
                | WellKnown::AtomicReadMethod
                | WellKnown::AtomicAddMethod
                | WellKnown::AtomicFetchAddMethod
                | WellKnown::ChannelSendMethod
                | WellKnown::ChannelRecvMethod
                | WellKnown::SocketReadMethod
                | WellKnown::SocketReadByteMethod
                | WellKnown::SocketReadLineMethod
                | WellKnown::SocketWriteAllMethod
                | WellKnown::SocketCloseMethod
                | WellKnown::FileOpenMethod
                | WellKnown::FileReadLineMethod
                | WellKnown::FileReadAllMethod
                | WellKnown::FileWriteAllMethod
                | WellKnown::FileReaderMethod
                | WellKnown::FileCloseMethod
                | WellKnown::ReaderReadLineMethod
                | WellKnown::StringNormalizedMethod
                | WellKnown::StringPrefixMethod
                | WellKnown::StringSliceUtf8Method
                | WellKnown::DictRemovingMethod
                | WellKnown::IntCheckedAddMethod
                | WellKnown::IntCheckedSubMethod
                | WellKnown::IntCheckedMulMethod
                | WellKnown::IntSatAddMethod
                | WellKnown::IntSatSubMethod
                | WellKnown::IntSatMulMethod
                | WellKnown::StreamBufferMethod
                | WellKnown::StreamLatestMethod
                | WellKnown::CancellationCancelMethod
                | WellKnown::CancellationIsCancelledMethod
        )
    }

    /// Lowers a direct `WellKnown` call (receiver not yet evaluated).
    pub fn lower_well_known_call(
        &mut self,
        wk: WellKnown,
        receiver: Option<&HirExpr>,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let eval_rec = if let Some(r) = receiver {
            let op = self.lower_expr(r);
            if !self.is_live() {
                return Operand::const_void();
            }
            let rty = self.resolve_ty(&r.ty);
            Some((op, rty))
        } else {
            None
        };
        self.lower_well_known_call_with_rec(wk, eval_rec, args, type_args, ret_ty, span)
    }

    /// Lowers a `WellKnown` call with an already-evaluated optional receiver.
    pub fn lower_well_known_call_with_rec(
        &mut self,
        wk: WellKnown,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        match wk {
            // ---- Prelude ----
            WellKnown::Print => self.lower_print(args, span),
            WellKnown::Assert => self.lower_assert(args, true, span),
            WellKnown::Precondition => self.lower_assert(args, false, span),
            WellKnown::WithScope => self.lower_with_scope(args, ret_ty, span),
            WellKnown::Scoped => self.lower_scoped_call(false, args, ret_ty, span),
            WellKnown::ScopedAcquire => self.lower_scoped_call(true, args, ret_ty, span),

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
                let (rec, _) = eval_rec.expect("String.normalized receiver");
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
                let (rec, _) = eval_rec.expect("String.prefix receiver");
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
                let (rec, _) = eval_rec.expect("String.slice(utf8:) receiver");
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

            // ---- Array & Dict methods ----
            WellKnown::ArrayAppendingMethod => {
                let (rec, _) = eval_rec.expect("Array.appending receiver");
                let elem = self.lower_expr(&args[0]);
                let mty = self.lower_ty(ret_ty);
                let out = self.b.new_temp(mty, Some("arr_appended".into()), span);
                self.emit_runtime_call(
                    symbols::RT_ARRAY_PUSH,
                    vec![rec, elem, Operand::Const(MirConst::NullPtr)],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::ArrayForEachMethod => self.lower_array_for_each(eval_rec, args, span),
            WellKnown::ArrayMapMethod => self.lower_array_map(eval_rec, args, ret_ty, span),
            WellKnown::ArrayFilterMethod => self.lower_array_filter(eval_rec, args, ret_ty, span),
            WellKnown::ArrayContainsMethod => {
                self.lower_array_contains(eval_rec, args, false, span)
            }
            WellKnown::ArrayContainsWhereMethod => {
                self.lower_array_contains(eval_rec, args, true, span)
            }
            WellKnown::ArrayParMapMethod => self.lower_array_par_map(eval_rec, args, ret_ty, span),
            WellKnown::ArrayParEachMethod => self.lower_array_par_each(eval_rec, args, span),
            WellKnown::DictRemovingMethod => {
                let (rec, _) = eval_rec.expect("Dict.removing receiver");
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
                let (rec, _) = eval_rec.expect("Atomic.read receiver");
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
                let (rec, _) = eval_rec.expect("Atomic.add receiver");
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
                let (rec, _) = eval_rec.expect("Atomic.fetchAdd receiver");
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
                let (rec, _) = eval_rec.expect("Mutex.unlock receiver");
                self.emit_runtime_call(symbols::RT_MUTEX_UNLOCK, vec![rec], None, span);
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
                let (rec, _) = eval_rec.expect("Semaphore.acquire receiver");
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
                let (rec, _) = eval_rec.expect("Semaphore.tryAcquire receiver");
                let raw = self.b.new_temp(MirType::u8(), None, span);
                self.emit_runtime_call(
                    symbols::RT_SEMAPHORE_TRY_ACQUIRE,
                    vec![rec],
                    Some(Place::local(raw)),
                    span,
                );
                let out_mty = self.lower_ty(ret_ty);
                if let MirType::Enum(eid) = out_mty {
                    let granted = self.ctx.find_enum_tag(eid, &["granted"], 0);
                    let busy = self.ctx.find_enum_tag(eid, &["busy"], 1);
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
                let (rec, _) = eval_rec.expect("Semaphore.release receiver");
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
            WellKnown::ScopeSpawnMethod => self.lower_scope_spawn(eval_rec, args, span),
            WellKnown::ScopeServeMethod => self.lower_scope_serve(eval_rec, args, ret_ty, span),
            WellKnown::ServiceCallMethod => self.lower_service_call(eval_rec, args, ret_ty, span),
            WellKnown::ChannelSendMethod => self.lower_channel_send(eval_rec, args, ret_ty, span),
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
            WellKnown::TasksWithTimeout => self.lower_tasks_with_timeout(args, ret_ty, span),
            WellKnown::TasksWithCancellation => {
                self.lower_tasks_with_cancellation(args, ret_ty, span)
            }
            WellKnown::TasksParRace => self.lower_tasks_par_race(args, ret_ty, span),
            WellKnown::CancellationCancelMethod => {
                if let Some((rec, _)) = eval_rec {
                    self.emit_runtime_call(symbols::RT_SCOPE_CANCEL, vec![rec], None, span);
                }
                Operand::const_void()
            }
            WellKnown::CancellationIsCancelledMethod => {
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    symbols::RT_CANCEL_IS_REQUESTED,
                    vec![Operand::Const(MirConst::NullPtr)],
                    Some(Place::local(out)),
                    span,
                );
                Operand::move_local(out)
            }
            WellKnown::StreamsMerge
            | WellKnown::StreamsChain
            | WellKnown::StreamsZip
            | WellKnown::StreamBufferMethod
            | WellKnown::StreamLatestMethod => {
                self.lower_stream_builtin(eval_rec, args, ret_ty, span)
            }
            WellKnown::FileOpenMethod
            | WellKnown::FileReadLineMethod
            | WellKnown::FileReadAllMethod
            | WellKnown::FileWriteAllMethod
            | WellKnown::FileReaderMethod
            | WellKnown::FileCloseMethod
            | WellKnown::ReaderReadLineMethod
            | WellKnown::SocketReadMethod
            | WellKnown::SocketReadByteMethod
            | WellKnown::SocketReadLineMethod
            | WellKnown::SocketWriteAllMethod
            | WellKnown::SocketCloseMethod => {
                self.lower_io_builtin(wk, eval_rec, args, ret_ty, span)
            }

            // ---- Codecs (`Json` & `Tiny`) ----
            WellKnown::JsonEncode => self.lower_json_encode(args, type_args, ret_ty, span),
            WellKnown::JsonDecode => self.lower_json_decode(args, type_args, ret_ty, span),
            WellKnown::JsonDecodeInt => self.lower_json_decode_int(args, ret_ty, span),
            WellKnown::JsonQuote => self.lower_json_quote(args, span),
            WellKnown::TinyEncode => self.lower_tiny_encode(args, type_args, ret_ty, span),
            WellKnown::TinyDecode => self.lower_tiny_decode(args, type_args, ret_ty, span),

            // Catch-all for any new `WellKnown >= 200` variants added in parallel by `sema-stdlib`!
            _ => {
                let mty = self.lower_ty(ret_ty);
                self.ctx.default_const_operand(&mty)
            }
        }
    }

    /// Fallback intrinsic dispatcher by declaration name for built-in methods/constructors
    /// without HIR bodies (e.g. `Atomic(0)`, `Mutex(v)`, `Semaphore(n)`, `Service()`, `Set()`,
    /// `Int(x)`, `Float64(x)`, and any new `sema-stdlib` built-in methods on `String`/`Array`/`Dict`/`Set`/`Listener`).
    #[allow(clippy::too_many_arguments)]
    pub fn lower_builtin_by_name(
        &mut self,
        name: &str,
        def_id: DefId,
        receiver: Option<&HirExpr>,
        args: &[HirExpr],
        _type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let eval_rec = if let Some(r) = receiver {
            let op = self.lower_expr(r);
            if !self.is_live() {
                return Operand::const_void();
            }
            Some((op, self.resolve_ty(&r.ty)))
        } else {
            None
        };

        let mut eval_args = Vec::with_capacity(args.len());
        for a in args {
            let op = self.lower_expr(a);
            if !self.is_live() {
                return Operand::const_void();
            }
            eval_args.push(op);
        }

        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);

        // Built-in opaque constructors (`Atomic(0)`, `Mutex(val)`, `Semaphore(cap)`, `Service()`, `Channel(cap)`).
        if let Ty::Opaque { def, .. } = &ret_resolved
            && let Some(wk) = WellKnown::from_def_id(*def)
        {
            match wk {
                WellKnown::Atomic => {
                    let init = eval_args
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Operand::const_i64(0));
                    let out = self.b.new_temp(ret_mty, Some("atomic".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_ATOMIC_NEW,
                        vec![init],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                WellKnown::Mutex => {
                    let init = eval_args
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Operand::const_i64(0));
                    let out = self.b.new_temp(ret_mty, Some("mutex".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_MUTEX_NEW,
                        vec![init],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                WellKnown::Semaphore => {
                    let cap = eval_args
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Operand::const_i64(1));
                    let out = self.b.new_temp(ret_mty, Some("sem".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_SEMAPHORE_NEW,
                        vec![cap],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                WellKnown::Service => {
                    let cap = eval_args
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Operand::const_i64(64));
                    let out = self.b.new_temp(ret_mty, Some("service".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_SERVICE_NEW,
                        vec![cap],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                WellKnown::Channel => {
                    let cap = eval_args
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Operand::const_i64(1));
                    let out = self.b.new_temp(ret_mty, Some("chan".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_CHANNEL_NEW,
                        vec![cap],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                _ => {}
            }
        }

        // Explicit numeric conversions (`Int(x)`, `UInt8(x)`, `Float64(x)`, ...).
        if eval_rec.is_none() && eval_args.len() == 1 {
            if let Ty::Int(target_kind) = &ret_resolved {
                let src_ty = self.resolve_ty(&args[0].ty);
                let op = eval_args.into_iter().next().expect("1 arg");
                let out = self.b.new_temp(ret_mty, Some("int_cast".into()), span);
                let unary = if src_ty == Ty::Float64 {
                    UnaryOp::FloatToInt {
                        to_bits: target_kind.bits(),
                        to_signed: target_kind.is_signed(),
                    }
                } else {
                    UnaryOp::IntCast {
                        to_bits: target_kind.bits(),
                        to_signed: target_kind.is_signed(),
                    }
                };
                self.b.assign(
                    out,
                    Rvalue::UnaryOp {
                        op: unary,
                        operand: op,
                    },
                    span,
                );
                return Operand::move_local(out);
            }
            if ret_resolved == Ty::Float64 {
                let op = eval_args.into_iter().next().expect("1 arg");
                let out = self
                    .b
                    .new_temp(MirType::Float64, Some("float_cast".into()), span);
                self.b.assign(
                    out,
                    Rvalue::UnaryOp {
                        op: UnaryOp::IntToFloat,
                        operand: op,
                    },
                    span,
                );
                return Operand::move_local(out);
            }
        }

        // Set / Dictionary / String / Array / Listener built-in methods by name.
        if let Some((rec, rec_ty)) = eval_rec {
            match (&rec_ty, name) {
                (Ty::Set(_), "contains") => {
                    let out = self.b.new_temp(MirType::Bool, None, span);
                    self.emit_runtime_call(
                        symbols::RT_SET_CONTAINS,
                        vec![
                            rec,
                            eval_args
                                .into_iter()
                                .next()
                                .unwrap_or(Operand::const_i64(0)),
                        ],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (Ty::Set(_), "inserting") => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_SET_INSERT,
                        vec![
                            rec,
                            eval_args
                                .into_iter()
                                .next()
                                .unwrap_or(Operand::const_i64(0)),
                            Operand::Const(MirConst::NullPtr),
                        ],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (Ty::Set(_), "removing") => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_SET_REMOVE,
                        vec![
                            rec,
                            eval_args
                                .into_iter()
                                .next()
                                .unwrap_or(Operand::const_i64(0)),
                        ],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (Ty::String, "suffix") => {
                    let out = self.b.new_temp(MirType::String, None, span);
                    self.emit_runtime_call(
                        symbols::RT_STRING_SUFFIX,
                        vec![
                            rec,
                            eval_args
                                .into_iter()
                                .next()
                                .unwrap_or(Operand::const_i64(0)),
                        ],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (Ty::Dict(_, _), "inserting") if eval_args.len() >= 2 => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_DICT_INSERT,
                        vec![
                            rec,
                            eval_args[1].clone(),
                            eval_args[0].clone(),
                            Operand::Const(MirConst::NullPtr),
                        ],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (_, "bind") => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_LISTENER_BIND,
                        eval_args,
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (_, "accept") => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_LISTENER_ACCEPT,
                        vec![rec],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                (_, "localPort") => {
                    let out = self.b.new_temp(ret_mty, None, span);
                    self.emit_runtime_call(
                        symbols::RT_LISTENER_LOCAL_PORT,
                        vec![rec],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                _ => {}
            }
        }

        // Empty Set() constructor.
        if matches!(ret_resolved, Ty::Set(_)) && eval_args.is_empty() {
            let out = self
                .b
                .new_temp(ret_mty.clone(), Some("empty_set".into()), span);
            self.b.assign(
                out,
                Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(ret_mty))),
                span,
            );
            return Operand::move_local(out);
        }

        let _ = def_id;
        let out = self.b.new_temp(ret_mty.clone(), None, span);
        self.b.assign(
            out,
            Rvalue::Use(self.ctx.default_const_operand(&ret_mty)),
            span,
        );
        Operand::move_local(out)
    }

    /// Handles built-in trait calls on primitives, `String`, and codec writers/readers.
    #[allow(clippy::too_many_arguments)]
    pub fn try_lower_builtin_trait_call(
        &mut self,
        trait_def: DefId,
        method_def: DefId,
        concrete_self: &Ty,
        _type_args: &[Ty],
        call_args: &[Operand],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let wk_trait = WellKnown::from_def_id(trait_def)?;
        match wk_trait {
            WellKnown::Display => {
                if matches!(
                    concrete_self,
                    Ty::Int(_) | Ty::Bool | Ty::String | Ty::Float64
                ) && let Some(arg0) = call_args.first()
                {
                    let s = self
                        .ctx
                        .emit_to_string(&mut self.b, arg0.clone(), concrete_self, span);
                    return Some(Operand::move_local(s));
                }
                None
            }
            WellKnown::Debug => {
                if matches!(
                    concrete_self,
                    Ty::Int(_) | Ty::Bool | Ty::String | Ty::Float64
                ) && let Some(arg0) = call_args.first()
                {
                    let s = self
                        .ctx
                        .emit_to_string(&mut self.b, arg0.clone(), concrete_self, span);
                    return Some(Operand::move_local(s));
                }
                None
            }
            WellKnown::Equatable => {
                if matches!(
                    concrete_self,
                    Ty::Int(_) | Ty::Bool | Ty::String | Ty::Float64
                ) && call_args.len() >= 2
                {
                    let lmty = self.ctx.lower_ty(concrete_self);
                    let ltmp = self.b.new_temp(lmty.clone(), None, span);
                    let rtmp = self.b.new_temp(lmty, None, span);
                    self.b.assign(ltmp, Rvalue::Use(call_args[0].clone()), span);
                    self.b.assign(rtmp, Rvalue::Use(call_args[1].clone()), span);
                    let eq = self.ctx.emit_value_equals(
                        &mut self.b,
                        Place::local(ltmp),
                        Place::local(rtmp),
                        concrete_self,
                        span,
                    );
                    return Some(Operand::move_local(eq));
                }
                None
            }
            WellKnown::Hashable => {
                if matches!(concrete_self, Ty::Int(_) | Ty::Bool | Ty::String) {
                    if *concrete_self == Ty::String && !call_args.is_empty() {
                        let h = self.b.new_temp(MirType::u64(), None, span);
                        self.emit_runtime_call(
                            symbols::RT_STRING_HASH,
                            vec![call_args[0].clone()],
                            Some(Place::local(h)),
                            span,
                        );
                    }
                    return Some(Operand::const_void());
                }
                None
            }
            WellKnown::Encoder | WellKnown::Decoder | WellKnown::RecordDecoder => {
                let _ = (method_def, ret_ty);
                None
            }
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
                let str_local = self.ctx.emit_to_string(&mut self.b, val, &arg_ty, span);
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
            let label = if is_assert {
                "assertion failed"
            } else {
                "precondition failed"
            };
            self.emit_assert_fail_call(sym, label.to_string(), span);
        }
        self.b.trap(reason, span);

        self.b.switch_to_block(bb_ok);
        Operand::const_void()
    }

    /// Lowers `withScope { scope in ... }`: `rt_scope_begin` -> body -> `rt_scope_cancel` + masked `rt_scope_drain` + `rt_scope_end`.
    fn lower_with_scope(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let scope_local = self.b.new_temp(MirType::RawPtr, Some("scope".into()), span);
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
            if let HirExprKind::Closure {
                params,
                locals,
                body,
                ..
            } = &body_expr.kind
            {
                // Inline `withScope { scope in ... }` body directly so returns, `?`, and child tasks share the exact scope!
                for hl in locals {
                    self.hir_locals_meta.insert(hl.id, hl.clone());
                    let rty = self.resolve_ty(&hl.ty);
                    self.local_tys.insert(hl.id, rty);
                }
                if let Some(sp) = params.first() {
                    let scope_mty = self.lower_ty(&sp.ty);
                    let sl = self
                        .b
                        .new_local(scope_mty, false, Some(sp.int_name.clone()), sp.span);
                    self.b
                        .assign(sl, Rvalue::Use(Operand::copy_local(scope_local)), sp.span);
                    self.locals.insert(sp.local_id, LocalBinding::Direct(sl));
                }
                self.lower_block_value(body)
                    .unwrap_or_else(Operand::const_void)
            } else {
                // Indirect closure argument passed to `withScope(fn)`.
                let cl_op = self.lower_expr(body_expr);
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
            }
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
            let _ = self.b.emit_scope_exit_drain(scope_local, span);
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

        // Prepare closure values BEFORE acquisition (`book/mir.md#scoped-operations`)!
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

        let scoped_res = self.b.lower_scoped(
            ScopedSpec {
                acquire: acq_spec,
                result_ty: res_mty.clone(),
                child_scope_local: None,
                outer_err: None,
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
        let (rec_op, rec_ty) = eval_rec.expect("Optional combinator receiver");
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
        let (rec_op, rec_ty) = eval_rec.expect("Result combinator receiver");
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

    fn lower_checked_int_op(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        op: CheckedOp,
        span: Span,
    ) -> Operand {
        let (lhs_op, lhs_ty) = eval_rec.expect("Int checked op receiver");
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

    fn lower_saturating_int_op(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        op: CheckedOp,
        span: Span,
    ) -> Operand {
        let (lhs_op, lhs_ty) = eval_rec.expect("Int saturating op receiver");
        let rhs_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let kind = match lhs_ty {
            Ty::Int(k) => k,
            _ => finch_sema::IntKind::Int,
        };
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

    fn lower_array_for_each(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let (arr_op, arr_ty) = eval_rec.expect("Array.forEach receiver");
        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, None, span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("fe_i".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

        let elem_mty = match &arr_ty {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };

        let bb_hdr = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_hdr);
        let cond = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            cond,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);

        self.b.switch_to_block(bb_body);
        let elem = self.b.new_temp(elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        let bb_inc = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(cb_tmp)),
            vec![Operand::move_local(elem)],
            None,
            bb_inc,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_inc);
        let next_i = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
        self.b.poll_check(span);
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_done);
        Operand::const_void()
    }

    fn lower_array_map(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (arr_op, arr_ty) = eval_rec.expect("Array.map receiver");
        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, None, span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let out_resolved = self.resolve_ty(ret_ty);
        let out_mty = self.ctx.lower_ty(&out_resolved);
        let out_elem_mty = match &out_resolved {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };
        let out_arr = self
            .b
            .new_local(out_mty.clone(), true, Some("map_out".into()), span);
        self.b.assign(
            out_arr,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(out_mty.clone()))),
            span,
        );

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("map_i".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

        let in_elem_mty = match &arr_ty {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };

        let bb_hdr = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_hdr);
        let cond = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            cond,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);

        self.b.switch_to_block(bb_body);
        let elem = self.b.new_temp(in_elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        let mapped = self.b.new_temp(out_elem_mty, None, span);
        let bb_push = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(cb_tmp)),
            vec![Operand::move_local(elem)],
            Some(Place::local(mapped)),
            bb_push,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_push);
        let next_arr = self.b.new_temp(out_mty, None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_PUSH,
            vec![
                Operand::copy_local(out_arr),
                Operand::move_local(mapped),
                Operand::Const(MirConst::NullPtr),
            ],
            Some(Place::local(next_arr)),
            span,
        );
        self.b
            .assign(out_arr, Rvalue::Use(Operand::move_local(next_arr)), span);
        let next_i = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
        self.b.poll_check(span);
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_done);
        Operand::move_local(out_arr)
    }

    fn lower_array_filter(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (arr_op, arr_ty) = eval_rec.expect("Array.filter receiver");
        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, None, span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let out_mty = self.lower_ty(ret_ty);
        let out_arr = self
            .b
            .new_local(out_mty.clone(), true, Some("flt_out".into()), span);
        self.b.assign(
            out_arr,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(out_mty.clone()))),
            span,
        );

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("flt_i".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

        let elem_mty = match &arr_ty {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };

        let bb_hdr = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_keep = self.b.new_block();
        let bb_inc = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_hdr);
        let cond = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            cond,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);

        self.b.switch_to_block(bb_body);
        let elem = self.b.new_temp(elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        let pred = self.b.new_temp(MirType::Bool, None, span);
        let bb_chk = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(cb_tmp)),
            vec![Operand::copy_local(elem)],
            Some(Place::local(pred)),
            bb_chk,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_chk);
        self.b
            .switch_int(Operand::move_local(pred), vec![(1, bb_keep)], bb_inc, span);

        self.b.switch_to_block(bb_keep);
        let next_arr = self.b.new_temp(out_mty, None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_PUSH,
            vec![
                Operand::copy_local(out_arr),
                Operand::copy_local(elem),
                Operand::Const(MirConst::NullPtr),
            ],
            Some(Place::local(next_arr)),
            span,
        );
        self.b
            .assign(out_arr, Rvalue::Use(Operand::move_local(next_arr)), span);
        self.b.goto(bb_inc, span);

        self.b.switch_to_block(bb_inc);
        let next_i = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
        self.b.poll_check(span);
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_done);
        Operand::move_local(out_arr)
    }

    fn lower_array_contains(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        by_predicate: bool,
        span: Span,
    ) -> Operand {
        let (arr_op, arr_ty) = eval_rec.expect("Array.contains receiver");
        let target_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let tgt_mty = self.lower_ty(&args[0].ty);
        let tgt_tmp = self.b.new_temp(tgt_mty, None, span);
        self.b.assign(tgt_tmp, Rvalue::Use(target_op), span);

        let elem_ty = match &arr_ty {
            Ty::Array(e) => (**e).clone(),
            _ => Ty::Void,
        };
        let elem_mty = self.ctx.lower_ty(&elem_ty);

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("cnt_i".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);
        let found = self
            .b
            .new_local(MirType::Bool, true, Some("found".into()), span);
        self.b
            .assign(found, Rvalue::Use(Operand::const_bool(false)), span);

        let bb_hdr = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_hit = self.b.new_block();
        let bb_inc = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_hdr);
        let cond = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            cond,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);

        self.b.switch_to_block(bb_body);
        let elem = self.b.new_temp(elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        let matched = if by_predicate {
            let p = self.b.new_temp(MirType::Bool, None, span);
            let bb_chk = self.b.new_block();
            let cancel = Some(self.make_cancel_block(span));
            self.b.call(
                MirCallee::Closure(Place::local(tgt_tmp)),
                vec![Operand::move_local(elem)],
                Some(Place::local(p)),
                bb_chk,
                None,
                cancel,
                false,
                span,
            );
            self.b.switch_to_block(bb_chk);
            p
        } else {
            self.ctx.emit_value_equals(
                &mut self.b,
                Place::local(elem),
                Place::local(tgt_tmp),
                &elem_ty,
                span,
            )
        };
        self.b.switch_int(
            Operand::move_local(matched),
            vec![(1, bb_hit)],
            bb_inc,
            span,
        );

        self.b.switch_to_block(bb_hit);
        self.b
            .assign(found, Rvalue::Use(Operand::const_bool(true)), span);
        self.b.goto(bb_done, span);

        self.b.switch_to_block(bb_inc);
        let next_i = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
        self.b.poll_check(span);
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_done);
        Operand::move_local(found)
    }

    /// Lowers `arr.parMap(limit: n) { x in ... }` spawning bounded child worker tasks
    /// inside a managed runtime scope (`rt_scope_begin` / `rt_scope_spawn` / `rt_task_join` / `rt_scope_drain`).
    fn lower_array_par_map(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (arr_op, arr_ty) = eval_rec.expect("Array.parMap receiver");
        let (limit_op, cb_expr) = if args.len() >= 2 {
            (self.lower_expr(&args[0]), &args[1])
        } else {
            (Operand::const_i64(8), &args[0])
        };
        let _limit_tmp = self
            .b
            .new_temp(MirType::i64(), Some("par_limit".into()), span);
        self.b.assign(_limit_tmp, Rvalue::Use(limit_op), span);

        let cb_op = self.lower_expr(cb_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let arr_mty = self.ctx.lower_ty(&arr_ty);
        let arr_tmp = self.b.new_temp(arr_mty, None, span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);
        let cb_mty = self.lower_ty(&cb_expr.ty);
        let cb_tmp = self.b.new_temp(cb_mty, None, span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        // Open child task scope for bounded parallel execution.
        let scope_local = self
            .b
            .new_temp(MirType::RawPtr, Some("par_map_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local });

        let out_resolved = self.resolve_ty(ret_ty);
        let out_mty = self.ctx.lower_ty(&out_resolved);
        let out_elem_mty = match &out_resolved {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };
        let out_arr = self
            .b
            .new_local(out_mty.clone(), true, Some("pm_out".into()), span);
        self.b.assign(
            out_arr,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(out_mty.clone()))),
            span,
        );

        let len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(len)),
            span,
        );
        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("pm_i".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

        let in_elem_mty = match &arr_ty {
            Ty::Array(e) => self.ctx.lower_ty(e),
            _ => MirType::Void,
        };

        let bb_hdr = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_hdr);
        let cond = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            cond,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        self.b
            .switch_int(Operand::move_local(cond), vec![(1, bb_body)], bb_done, span);

        self.b.switch_to_block(bb_body);
        let elem = self.b.new_temp(in_elem_mty, None, span);
        self.b.assign(
            elem,
            Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
            span,
        );
        // Spawn bounded worker task on `scope_local` and join its result!
        let task_handle = self
            .b
            .new_temp(MirType::RawPtr, Some("pm_task".into()), span);
        let spawn_bb = self.b.current_block();
        let bb_join_task = self.b.new_block();
        let cancel_spawn = Some(self.make_cancel_block(span));
        self.b.register_handoff_site(
            spawn_bb,
            HandoffMeta {
                args: vec![HandoffArg {
                    arg_index: 1,
                    mode: HandoffMode::ShareCopy,
                    aliases: Vec::new(),
                    relies_on_drain: false,
                }],
            },
        );
        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
            vec![
                Operand::copy_local(scope_local),
                Operand::copy_local(cb_tmp),
                Operand::move_local(elem),
            ],
            Some(Place::local(task_handle)),
            bb_join_task,
            None,
            cancel_spawn,
            false,
            span,
        );
        self.b.switch_to_block(bb_join_task);
        let mapped = self.b.new_temp(out_elem_mty, None, span);
        let bb_push = self.b.new_block();
        let cancel_join = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_TASK_JOIN),
            vec![Operand::move_local(task_handle)],
            Some(Place::local(mapped)),
            bb_push,
            None,
            cancel_join,
            false,
            span,
        );
        self.b.switch_to_block(bb_push);
        let next_arr = self.b.new_temp(out_mty, None, span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_PUSH,
            vec![
                Operand::copy_local(out_arr),
                Operand::move_local(mapped),
                Operand::Const(MirConst::NullPtr),
            ],
            Some(Place::local(next_arr)),
            span,
        );
        self.b
            .assign(out_arr, Rvalue::Use(Operand::move_local(next_arr)), span);
        let next_i = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_i,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_i)), span);
        self.b.poll_check(span);
        self.b.goto(bb_hdr, span);

        self.b.switch_to_block(bb_done);
        self.cleanup_stack.pop();
        let _ = self.b.emit_scope_exit_drain(scope_local, span);
        Operand::move_local(out_arr)
    }

    fn lower_array_par_each(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let cb_idx = if args.len() >= 2 {
            let _ = self.lower_expr(&args[0]);
            1
        } else {
            0
        };
        let scope_local = self
            .b
            .new_temp(MirType::RawPtr, Some("par_each_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local });
        let _ = self.lower_array_for_each(eval_rec, &args[cb_idx..], span);
        self.cleanup_stack.pop();
        let _ = self.b.emit_scope_exit_drain(scope_local, span);
        Operand::const_void()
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
        let (mutex_op, mutex_ty) = eval_rec.expect("Mutex.read receiver");
        let mutex_mty = self.ctx.lower_ty(&mutex_ty);
        let mtmp = self.b.new_temp(mutex_mty, Some("mutex".into()), span);
        self.b.assign(mtmp, Rvalue::Use(mutex_op), span);

        let res_mty = self.lower_ty(ret_ty);
        let default_val = self.ctx.default_const_operand(&res_mty);
        let outer_cancel = Some(self.make_cancel_block(span));

        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::copy_local(mtmp)],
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
                b.assign(targets.result_local, Rvalue::Use(default_val), span);
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK),
                    vec![Operand::copy_local(mtmp)],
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
        let (mutex_op, mutex_ty) = eval_rec.expect("Mutex.update receiver");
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
        let cur_default = self.ctx.default_const_operand(&res_mty);
        let outer_cancel = Some(self.make_cancel_block(span));

        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::copy_local(mtmp)],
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
                let cur = b.new_temp(res_mty.clone(), None, span);
                b.assign(cur, Rvalue::Use(cur_default), span);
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
                    vec![Operand::copy_local(mtmp)],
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
        let (mutex_op, mutex_ty) = eval_rec.expect("Mutex.withLock receiver");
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
        let state_default = self.ctx.default_const_operand(&state_mty);
        let res_mty = self.lower_ty(ret_ty);
        let pair_mty = MirType::Tuple(vec![state_mty.clone(), res_mty.clone()]);
        let outer_cancel = Some(self.make_cancel_block(span));

        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: Some(AcquireSpec {
                    callee: MirCallee::runtime(symbols::RT_MUTEX_LOCK),
                    args: vec![Operand::copy_local(mtmp)],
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
                let cur = b.new_temp(state_mty, None, span);
                b.assign(cur, Rvalue::Use(state_default), span);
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
                b.assign(
                    targets.result_local,
                    Rvalue::Use(Operand::Copy(Place::local(pair).field(1))),
                    span,
                );
                b.goto(targets.ok_block, span);
            },
            |b, _| {
                let bb_done = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_MUTEX_UNLOCK),
                    vec![Operand::copy_local(mtmp)],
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
        let mut mutex_ops = Vec::with_capacity(mutex_count);
        let mut state_defaults = Vec::with_capacity(mutex_count);
        for m_expr in &args[..mutex_count] {
            let mop = self.lower_expr(m_expr);
            if !self.is_live() {
                return Operand::const_void();
            }
            mutex_ops.push(mop);
            let m_ty = self.resolve_ty(&m_expr.ty);
            let s_mty = match &m_ty {
                Ty::Opaque { args, .. } => args
                    .first()
                    .map(|t| self.ctx.lower_ty(t))
                    .unwrap_or(MirType::Void),
                _ => MirType::Void,
            };
            let def = self.ctx.default_const_operand(&s_mty);
            state_defaults.push((s_mty, def));
        }

        let cb_expr = &args[mutex_count];
        let cb_op = self.lower_expr(cb_expr);
        if !self.is_live() {
            return Operand::const_void();
        }
        let cb_mty = self.lower_ty(&cb_expr.ty);
        let cb_tmp = self.b.new_temp(cb_mty, Some("with_locks_fn".into()), span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        // Pack mutex handles into an array buffer for `rt_mutex_lock_multi` / `rt_mutex_unlock_multi`.
        let arr_mty = MirType::array(MirType::RawPtr);
        let m_arr = self.b.new_temp(arr_mty, Some("lock_arr".into()), span);
        self.b.assign(
            m_arr,
            Rvalue::Aggregate {
                kind: AggregateKind::Array(MirType::RawPtr),
                operands: mutex_ops,
            },
            span,
        );

        let res_mty = self.lower_ty(ret_ty);
        let cb_ret_mty = match self.resolve_ty(&cb_expr.ty) {
            Ty::Fn { ret, .. } => self.ctx.lower_ty(&ret),
            _ => res_mty.clone(),
        };
        let outer_cancel = Some(self.make_cancel_block(span));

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
                outer_err: None,
                outer_cancel,
                span,
            },
            |b, _, targets| {
                let mut cb_args = Vec::with_capacity(state_defaults.len());
                for (smty, def) in state_defaults {
                    let s = b.new_temp(smty, None, span);
                    b.assign(s, Rvalue::Use(def), span);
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
                // Extract the final reply element from `(s1', ..., sN', reply)` tuple.
                if let MirType::Tuple(elems) = &cb_ret_mty {
                    if !elems.is_empty() && !res_mty.is_void() {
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
        let (sem_op, sem_ty) = eval_rec.expect("Semaphore.withPermit receiver");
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
                    outer_err: None,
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
        let scoped = self.b.lower_scoped(
            ScopedSpec {
                acquire: None,
                result_ty: inner_mty.clone(),
                child_scope_local: None,
                outer_err: None,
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

    fn lower_scope_spawn(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let (scope_op, _) = eval_rec.expect("Scope.spawn receiver");
        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let task = self
            .b
            .new_temp(MirType::RawPtr, Some("spawned".into()), span);
        let spawn_bb = self.b.current_block();
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.register_handoff_site(
            spawn_bb,
            HandoffMeta {
                args: vec![HandoffArg {
                    arg_index: 1,
                    mode: HandoffMode::Transfer,
                    aliases: Vec::new(),
                    relies_on_drain: false,
                }],
            },
        );
        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
            vec![scope_op, cb_op],
            Some(Place::local(task)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        Operand::const_void()
    }

    fn lower_scope_serve(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (scope_op, _) = eval_rec.expect("Scope.serve receiver");
        let svc_op = self.lower_expr(&args[0]);
        let factory_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("serve_res".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_SERVICE_SERVE),
            vec![scope_op, svc_op, factory_op],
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

    fn lower_service_call(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (svc_op, _) = eval_rec.expect("Service.call receiver");
        let cb_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("svc_reply".into()), span);
        let call_bb = self.b.current_block();
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.register_handoff_site(
            call_bb,
            HandoffMeta {
                args: vec![HandoffArg {
                    arg_index: 1,
                    mode: HandoffMode::Transfer,
                    aliases: Vec::new(),
                    relies_on_drain: false,
                }],
            },
        );
        self.b.call(
            MirCallee::runtime(symbols::RT_SERVICE_CALL),
            vec![svc_op, cb_op],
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

    fn lower_channel_send(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (ch_op, _) = eval_rec.expect("Channel.send receiver");
        let val_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_mty = self.lower_ty(&args[0].ty);
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, None, span);
        let send_bb = self.b.current_block();
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        if val_mty.needs_arc(&self.ctx.module) {
            self.b.register_handoff_site(
                send_bb,
                HandoffMeta {
                    args: vec![HandoffArg {
                        arg_index: 1,
                        mode: HandoffMode::Transfer,
                        aliases: Vec::new(),
                        relies_on_drain: false,
                    }],
                },
            );
        }
        self.b.call(
            MirCallee::runtime(symbols::RT_CHANNEL_SEND),
            vec![ch_op, val_op],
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

    fn lower_channel_recv(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (ch_op, _) = eval_rec.expect("Channel.recv receiver");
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

    fn lower_tasks_with_timeout(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let ms_op = self.lower_expr(&args[0]);
        let cb_op = self.lower_expr(&args[1]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("timeout_res".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_WITH_TIMEOUT),
            vec![ms_op, cb_op],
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

    fn lower_tasks_with_cancellation(
        &mut self,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let scope_local = self
            .b
            .new_temp(MirType::RawPtr, Some("cancel_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local });

        let cb_op = self.lower_expr(&args[0]);
        let cb_mty = self.lower_ty(&args[0].ty);
        let cb_tmp = self.b.new_temp(cb_mty, None, span);
        self.b.assign(cb_tmp, Rvalue::Use(cb_op), span);

        let out_mty = self.lower_ty(ret_ty);
        let out = self
            .b
            .new_temp(out_mty, Some("with_cancel_res".into()), span);
        let bb_ok = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        self.b.call(
            MirCallee::Closure(Place::local(cb_tmp)),
            vec![Operand::copy_local(scope_local)],
            Some(Place::local(out)),
            bb_ok,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
        self.cleanup_stack.pop();
        let _ = self.b.emit_scope_exit_drain(scope_local, span);
        Operand::move_local(out)
    }

    fn lower_tasks_par_race(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        let scope_local = self
            .b
            .new_temp(MirType::RawPtr, Some("race_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local });

        let mut cbs = Vec::with_capacity(args.len());
        for a in args {
            let op = self.lower_expr(a);
            let mty = self.lower_ty(&a.ty);
            let t = self.b.new_temp(mty, None, a.span);
            self.b.assign(t, Rvalue::Use(op), a.span);
            cbs.push(t);
        }

        let out_mty = self.lower_ty(ret_ty);
        let out = self.b.new_temp(out_mty, Some("race_res".into()), span);
        if let Some(&first_cb) = cbs.first() {
            let bb_ok = self.b.new_block();
            let cancel = Some(self.make_cancel_block(span));
            self.b.call(
                MirCallee::Closure(Place::local(first_cb)),
                Vec::new(),
                Some(Place::local(out)),
                bb_ok,
                None,
                cancel,
                false,
                span,
            );
            self.b.switch_to_block(bb_ok);
        }
        self.cleanup_stack.pop();
        let _ = self.b.emit_scope_exit_drain(scope_local, span);
        Operand::move_local(out)
    }

    fn lower_stream_builtin(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        for a in args {
            let _ = self.lower_expr(a);
        }
        let _ = eval_rec;
        let out_mty = self.lower_ty(ret_ty);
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

        let sym = match wk {
            WellKnown::FileOpenMethod => symbols::RT_FILE_OPEN,
            WellKnown::FileReadLineMethod | WellKnown::FileReadAllMethod => symbols::RT_FILE_READ,
            WellKnown::FileWriteAllMethod => symbols::RT_FILE_WRITE,
            WellKnown::FileCloseMethod => symbols::RT_FILE_CLOSE,
            WellKnown::ReaderReadLineMethod => symbols::RT_FILE_PREAD,
            WellKnown::SocketReadMethod
            | WellKnown::SocketReadByteMethod
            | WellKnown::SocketReadLineMethod => symbols::RT_SOCKET_READ,
            WellKnown::SocketWriteAllMethod => symbols::RT_SOCKET_WRITE,
            WellKnown::SocketCloseMethod => symbols::RT_SOCKET_CLOSE,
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
        let cancel = Some(self.make_cancel_block(span));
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
