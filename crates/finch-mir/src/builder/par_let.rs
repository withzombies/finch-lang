//! The lowering template for `par let`, plain and with `?`: the child thunk,
//! the spawn and the lazy first read (`guide/src/green-threads.md`;
//! internal MIR lowering in historical design archive `book/mir.md`).

use finch_abi::symbols;
use finch_diagnostics::Span;

use super::MirBuilder;
use crate::ir::{
    BlockId, FuncId, HandoffArg, HandoffMeta, LocalId, LocalKind, MirCallee, MirConst, MirModule,
    MirType, Operand, Place, Rvalue,
};

impl MirBuilder {
    /// Lowers a `par let x = callee(args...)` (or `par let x = callee(args...)?`)
    /// declaration following `guide/src/green-threads.md#structured-parallelism-with-par-let`
    /// (internal MIR lowering in historical design archive `book/mir.md#lowering-a-parallel-initializer`):
    ///
    /// - Synthesizes the child entry thunk in `module`:
    ///   - When `propagate_err == true`: inspects the `Result` discriminant inside
    ///     the child thunk and immediately calls `rt_scope_signal_err` on `.err`
    ///     before finishing child cleanup!
    ///   - When `propagate_err == false`: publishes the entire result value
    ///     without signalling failure.
    /// - In the parent function: allocates a lazy first-read `ParLetSlot`
    ///   (`resolved_flag`, `task_handle`, `value_local`) and spawns the child
    ///   via `rt_scope_spawn` (recording `HandoffMeta` on the spawn block).
    pub fn lower_par_let(&mut self, module: &mut MirModule, spec: ParLetSpec) -> ParLetSlot {
        let span = spec.span;

        // 1. Build child entry thunk function in `module`.
        let thunk_id = module.next_func_id();
        let thunk_symbol = format!("{}$par_thunk_{}", self.func.symbol, thunk_id.raw());

        let mut thunk_params = Vec::with_capacity(1 + spec.arg_tys.len());
        thunk_params.push((Some("scope".into()), MirType::RawPtr, span));
        for (i, ty) in spec.arg_tys.iter().enumerate() {
            thunk_params.push((Some(format!("arg{i}")), ty.clone(), span));
        }

        let mut tb = MirBuilder::new_function(
            thunk_id,
            thunk_symbol,
            thunk_params,
            spec.resolved_ty.clone(),
            span,
        );
        tb.func.parent_waits = spec.parent_waits;
        let thunk_scope_param = LocalId::new(1);
        let forwarded_args: Vec<Operand> = (0..spec.arg_tys.len())
            .map(|i| Operand::move_local(LocalId::new((i + 2) as u32)))
            .collect();

        if let Some(err_spec) = spec.propagate_err {
            // The typed failure travels in the scope's error slot. Keep the
            // thunk's Err status visible to the scheduler so a failing child
            // can interrupt an owner blocked on a different dependency.
            tb.func.error_ty = Some(MirType::Void);
            // `par let x = f()?`: evaluate f(), inspect Result inside child thunk,
            // and call `rt_scope_signal_err` immediately on `.err`!
            let raw_res = tb.new_temp(err_spec.result_enum_ty, Some("par_raw_res".into()), span);
            let discr = tb.new_temp(MirType::i64(), Some("par_tag".into()), span);
            let err_val = tb.new_temp(err_spec.err_ty, Some("par_err".into()), span);

            let bb_check = tb.new_block();
            let bb_ok = tb.new_block();
            let bb_err = tb.new_block();
            let bb_cancel = tb.new_block();

            tb.call(
                spec.callee,
                forwarded_args,
                Some(Place::local(raw_res)),
                bb_check,
                None,
                Some(bb_cancel),
                false,
                span,
            );

            tb.switch_to_block(bb_check);
            tb.assign(discr, Rvalue::Discriminant(Place::local(raw_res)), span);
            tb.switch_int(
                Operand::move_local(discr),
                vec![(i128::from(err_spec.ok_tag), bb_ok)],
                bb_err,
                span,
            );

            tb.switch_to_block(bb_ok);
            tb.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::Copy(
                    Place::local(raw_res).variant_payload(err_spec.ok_tag, 0),
                )),
                span,
            );
            tb.ret(span);

            tb.switch_to_block(bb_err);
            tb.assign(
                err_val,
                Rvalue::Use(Operand::Copy(
                    Place::local(raw_res).variant_payload(err_spec.err_tag, 0),
                )),
                span,
            );
            tb.call_next(
                MirCallee::runtime(symbols::RT_SCOPE_SIGNAL_ERR),
                vec![
                    Operand::copy_local(thunk_scope_param),
                    Operand::move_local(err_val),
                ],
                None,
                span,
            );
            tb.propagate_error(None, span);

            tb.switch_to_block(bb_cancel);
            tb.propagate_cancel(span);
        } else {
            // Plain `par let x = f()`: publish entire result value without signalling failure.
            // A new thunk is cancellable, so a cancelled call leaves it.
            let dest = Some(Place::local(LocalId::RETURN_PLACE));
            tb.call_finch(spec.callee, forwarded_args, dest, None, span);
            tb.ret(span);
        }

        let actual_thunk_id = module.add_function(tb.finish());
        debug_assert_eq!(actual_thunk_id, thunk_id);

        // 2. In parent: allocate lazy JoinSlot fields & spawn child via `rt_scope_spawn`.
        let value_local = self.new_local(
            spec.resolved_ty,
            true,
            Some(spec.binding_name.clone()),
            span,
        );
        // Starting a new child invalidates the cache. ARC still owns the
        // previous value until it is replaced or the function exits.
        let resolved_flag = self.func.add_local(
            MirType::Bool,
            LocalKind::JoinFlag {
                tracked: value_local,
            },
            true,
            Some(format!("{}_resolved", spec.binding_name)),
            span,
            self.current_scope,
        );
        let task_handle = self.new_temp(
            MirType::RawPtr,
            Some(format!("{}_task", spec.binding_name)),
            span,
        );

        self.set(resolved_flag, Operand::const_bool(false), span);

        let bb_after_spawn = self.new_block();

        let mut spawn_args = Vec::with_capacity(2 + spec.args.len());
        spawn_args.push(Operand::copy_local(spec.scope_local));
        spawn_args.push(Operand::Const(MirConst::FnPtr(actual_thunk_id)));
        spawn_args.extend(spec.args);

        // The runtime prefixes the user arguments with the scope and thunk.
        let mut args = spec.handoff_args;
        for arg in &mut args {
            arg.arg_index += 2;
        }
        self.publish(
            MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
            spawn_args,
            Some(Place::local(task_handle)),
            bb_after_spawn,
            None,
            Some(spec.outer_cancel),
            (!args.is_empty()).then_some(HandoffMeta { args }),
            span,
        );

        self.switch_to_block(bb_after_spawn);

        ParLetSlot {
            thunk_id: actual_thunk_id,
            scope_local: spec.scope_local,
            resolved_flag,
            task_handle,
            value_local,
        }
    }

    /// Emits a lazy first-read join for a [`ParLetSlot`]:
    /// if `resolved_flag` is `false`, calls `rt_task_join(task_handle)`,
    /// installs the value into `value_local`, and marks `resolved_flag = true`;
    /// subsequent reads bypass the join and reuse `value_local` (`guide/src/green-threads.md#structured-parallelism-with-par-let`).
    pub fn emit_par_let_read(
        &mut self,
        slot: &ParLetSlot,
        outer_err: Option<BlockId>,
        outer_cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let bb_join = self.new_block();
        let bb_store = self.new_block();
        let bb_ready = self.new_block();

        self.branch(
            Operand::copy_local(slot.resolved_flag),
            bb_ready,
            bb_join,
            span,
        );

        self.switch_to_block(bb_join);
        self.call(
            MirCallee::runtime(symbols::RT_TASK_JOIN),
            vec![Operand::copy_local(slot.task_handle)],
            Some(Place::local(slot.value_local)),
            bb_store,
            outer_err,
            outer_cancel,
            false,
            span,
        );

        self.switch_to_block(bb_store);
        self.set(slot.resolved_flag, Operand::const_bool(true), span);
        self.goto(bb_ready, span);

        self.switch_to_block(bb_ready);
        slot.value_local
    }
}

/// Error-propagation specification for `par let x = f()?`.
#[derive(Debug, Clone)]
pub struct ParLetPropagateErr {
    /// Full `Result<T, E>` enum type returned by `f()`.
    pub result_enum_ty: MirType,
    /// Error payload type `E`.
    pub err_ty: MirType,
    /// Discriminant tag for `.ok(T)`.
    pub ok_tag: u32,
    /// Discriminant tag for `.err(E)`.
    pub err_tag: u32,
}

/// Configuration for [`MirBuilder::lower_par_let`].
#[derive(Debug, Clone)]
pub struct ParLetSpec {
    /// Source binding name (e.g. `"left"`, `"user"`).
    pub binding_name: String,
    /// Enclosing runtime scope handle local (`rt_scope_begin`).
    pub scope_local: LocalId,
    /// Child target callee (`f`).
    pub callee: MirCallee,
    /// Evaluated argument operands transferred/copied to the child thunk.
    pub args: Vec<Operand>,
    /// Concrete types of `args` (for generating thunk parameters).
    pub arg_tys: Vec<MirType>,
    /// Handoff metadata for `args` (0-indexed relative to `args`).
    pub handoff_args: Vec<HandoffArg>,
    /// Type `T` stored in the parent's `ParLetSlot` once resolved.
    pub resolved_ty: MirType,
    /// `Some(...)` for `par let x = f()?` (signals `rt_scope_signal_err` inside child thunk);
    /// `None` for plain `par let x = f()`.
    pub propagate_err: Option<ParLetPropagateErr>,
    /// The parent has no work of its own before it reads this child.
    pub parent_waits: bool,
    /// Cleanup block that drains this scope if admission is interrupted.
    pub outer_cancel: BlockId,
    /// Source span of the `par let` declaration.
    pub span: Span,
}

/// Shared lazy first-read join slot produced by [`MirBuilder::lower_par_let`].
#[derive(Debug, Clone, Copy)]
pub struct ParLetSlot {
    /// Generated child entry thunk [`FuncId`] inside `MirModule`.
    pub thunk_id: FuncId,
    /// Enclosing scope handle local.
    pub scope_local: LocalId,
    /// Boolean local recording whether `rt_task_join` has already completed.
    pub resolved_flag: LocalId,
    /// Runtime child task handle local returned by `rt_scope_spawn`.
    pub task_handle: LocalId,
    /// Local holding the resolved value once joined.
    pub value_local: LocalId,
}
