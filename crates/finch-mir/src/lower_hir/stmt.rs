//! Statement and control-flow lowering: `let`, `var`, `par let`, assignments &
//! tuple swaps, `guard`, `while`, `for` (direct `Range`/`Array` SROA cursors +
//! general `Iterable.cursor(in:)`), `break`, `continue`, `return`.

use std::collections::BTreeSet;

use finch_diagnostics::Span;
use finch_sema::hir::{AssignOp, HirAssignTarget, HirPattern};
use finch_sema::{
    CaptureMode, HirExpr, HirExprKind, HirPatternKind, HirStmt, HirStmtKind,
    LocalId as SemaLocalId, Ty,
};

use crate::builder::{ParLetPropagateErr, ParLetSpec};
use crate::ir::{HandoffArg, HandoffMode, LocalId, MirCallee, MirType, Operand, Place};

use super::fn_lower::{FnLowerer, LocalBinding, LoopFrame};
use super::types::{RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers a single `HirStmt`.
    pub fn lower_stmt(&mut self, stmt: &HirStmt, active_par_scope: Option<LocalId>) {
        let span = stmt.span;
        let self_is_built = self.self_is_built();
        match &stmt.kind {
            HirStmtKind::Expr(value)
            | HirStmtKind::Let {
                pattern:
                    HirPattern {
                        kind: HirPatternKind::Wildcard,
                        ..
                    },
                init: Some(value),
            }
            | HirStmtKind::Assign {
                target: HirAssignTarget::Wildcard,
                op: AssignOp::Assign,
                value,
            } if self.lower_discarded_update(value) => {}

            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(init_expr) = init {
                    let raw_val = self.lower_expr(init_expr);
                    if !self.is_live() {
                        return;
                    }
                    let val = self.coerce_to_expected(raw_val, &init_expr.ty, &pattern.ty, span);
                    if let HirPatternKind::Binding(local_id) = pattern.kind {
                        self.init_local(local_id, val, span);
                    } else {
                        let mty = self.lower_ty(&pattern.ty);
                        let tmp = self.b.save_as("pat_init", val, mty, span);
                        self.bind_irrefutable_pattern(pattern, Place::local(tmp));
                        self.b.storage_dead(tmp, span);
                    }
                } else if let HirPatternKind::Binding(local_id) = pattern.kind {
                    self.declared_empty.insert(local_id);
                    let _ = self.ensure_local(local_id, span);
                }
            }

            HirStmtKind::ParLet {
                local,
                init,
                propagates,
                ..
            } => {
                self.lower_par_let_stmt(*local, init, *propagates, active_par_scope, span);
            }

            HirStmtKind::Assign { target, op, value } => {
                self.lower_assign_stmt(target, *op, value, span);
                self.build_self_at(span);
            }

            HirStmtKind::Return(expr_opt) => {
                let val = expr_opt.as_ref().map(|e| {
                    let raw = self.lower_result(e);
                    let ret_ty = self.ret_ty.clone();
                    self.coerce_to_expected(raw, &e.ty, &ret_ty, span)
                });
                if self.is_live() {
                    self.emit_return(val, span);
                }
            }

            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let bb_cont = self.b.new_block();
                let bb_else = self.b.new_block();
                let depth = self.binding_depth();
                self.lower_conditions(conditions, bb_cont, bb_else, span);

                self.b.switch_to_block(bb_else);
                self.end_bindings_on_edge(depth, span);
                let _ = self.lower_block_value(else_body);
                if self.is_live() {
                    self.b
                        .trap(crate::ir::TrapReason::Unreachable, else_body.span);
                }

                self.b.switch_to_block(bb_cont);
            }

            HirStmtKind::While { conditions, body } => {
                let binding_depth = self.binding_depth();
                let bb_header = self.b.new_block();
                let bb_body = self.b.new_block();
                let bb_continue = self.b.new_block();
                let bb_after = self.b.new_block();

                self.b.goto(bb_header, span);
                self.b.switch_to_block(bb_header);
                // The front end treats a literal true loop with no break as
                // diverging. A synthetic false edge would give the verifier
                // a path to return without initializing the return place.
                if matches!(conditions.as_slice(), [finch_sema::hir::HirCondition::Expr(e)]
                    if matches!(e.kind, HirExprKind::BoolLit(true)))
                {
                    self.b.goto(bb_body, span);
                } else {
                    self.lower_conditions(conditions, bb_body, bb_after, span);
                }

                let cleanup_depth = self.cleanup_stack.len();
                self.loop_stack.push(LoopFrame {
                    continue_block: bb_continue,
                    break_block: bb_after,
                    cleanup_depth,
                    binding_depth,
                });

                self.b.switch_to_block(bb_body);
                self.lower_unused_block(body);
                self.end_bindings_on_edge(binding_depth, body.span);
                if self.is_live() {
                    self.b.goto(bb_continue, body.span);
                }

                self.loop_stack.pop();

                self.b.switch_to_block(bb_continue);
                self.poll_loop_back_edge(bb_header, span);

                self.b.switch_to_block(bb_after);
                self.leave_bindings(binding_depth, span);
            }

            HirStmtKind::For {
                pattern,
                iterable,
                item_ty,
                body,
                ..
            } => {
                self.lower_for_stmt(pattern, iterable, item_ty, body, span);
            }

            HirStmtKind::Break => {
                if let Some(&lf) = self.loop_stack.last() {
                    self.drain_child_scopes_to(lf.cleanup_depth, span);
                    self.end_bindings_on_edge(lf.binding_depth, span);
                    self.b.goto(lf.break_block, span);
                }
            }

            HirStmtKind::Continue => {
                if let Some(&lf) = self.loop_stack.last() {
                    self.drain_child_scopes_to(lf.cleanup_depth, span);
                    self.end_bindings_on_edge(lf.binding_depth, span);
                    self.b.goto(lf.continue_block, span);
                }
            }

            HirStmtKind::Expr(expr) => {
                let value = self.lower_expr(expr);
                self.discard_result(value, span);
            }
        }
        // The code after a loop or a `guard` can be reached without its body.
        if matches!(
            stmt.kind,
            HirStmtKind::Guard { .. } | HirStmtKind::While { .. } | HirStmtKind::For { .. }
        ) {
            self.set_self_built(self_is_built);
        }
    }

    /// Lowers `par let x = f(args...)` or `par let x = f(args...)?` via `MirBuilder::lower_par_let`.
    fn lower_par_let_stmt(
        &mut self,
        local: SemaLocalId,
        init: &HirExpr,
        propagates: bool,
        active_par_scope: Option<LocalId>,
        span: Span,
    ) {
        let parent_waits = std::mem::take(&mut self.parent_waits);
        let scope_local = active_par_scope.unwrap_or_else(|| self.enter_par_scope(span));

        let source_ty = self.resolve_ty(&init.ty);
        let binding_name = self
            .hir_locals_meta
            .get(&local)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("par_{}", local.raw()));

        // A propagating child publishes its success to the binding and its
        // error to the parent scope. Both slots must use the receiving type.
        let (init_ty, resolved_ty, propagate_err) = if propagates
            && let Ty::Result { ok, .. } = &source_ty
            && let Ty::Result { err, .. } = self.resolve_ty(&self.ret_ty)
        {
            let binding = self.local_tys.get(&local).unwrap_or(ok).clone();
            let err_ty = self.ctx.lower_ty(&err);
            let result = Ty::result(binding.clone(), *err);
            let spec = ParLetPropagateErr {
                result_enum_ty: self.ctx.lower_ty(&result),
                err_ty,
                ok_tag: RES_OK_TAG,
                err_tag: RES_ERR_TAG,
            };
            (result, binding, Some(spec))
        } else {
            (source_ty.clone(), source_ty.clone(), None)
        };
        let resolved_mty = self.ctx.lower_ty(&resolved_ty);

        // Evaluate the entire expression on the child. In particular, a
        // projection like book(flight).isSome must not run book on the parent.
        let mut retired = BTreeSet::new();
        let mut captures = self.par_captures(init, &mut retired);
        // If the child also reads an invalidated alias, it must receive
        // that claim intact and retire it at the move inside its own body.
        for (id, mode) in &mut captures {
            if retired.remove(id) {
                *mode = HandoffMode::Transfer;
            }
        }
        let mut args = Vec::with_capacity(captures.len());
        let mut arg_tys = Vec::with_capacity(captures.len());
        let mut handoff_args = Vec::new();
        for &(id, mode) in &captures {
            let ty = self.local_tys.get(&id).cloned().unwrap_or(Ty::Error);
            let mty = self.lower_ty(&ty);
            let arg = match mode {
                HandoffMode::Transfer => self.take_local(id, span),
                HandoffMode::ShareCopy => self.read_local(id, span),
            };
            if mty.needs_arc(&self.ctx.module) {
                handoff_args.push(HandoffArg {
                    arg_index: args.len(),
                    mode,
                    // Use StorageDead below so ARC can guard each release.
                    // A raw handoff alias would decrement an empty slot too.
                    aliases: Vec::new(),
                    relies_on_drain: false,
                });
            }
            args.push(arg);
            arg_tys.push(mty);
        }
        if self.retire_aliases(retired.into_iter().rev(), span) {
            for arg in &mut handoff_args {
                arg.relies_on_drain = true;
            }
        }
        let callee = self.par_initializer(init, &source_ty, &init_ty, &captures, &arg_tys);

        let outer_cancel = self.make_cancel_block(span);
        let slot = self.b.lower_par_let(
            &mut self.ctx.module,
            ParLetSpec {
                binding_name,
                scope_local,
                callee,
                args,
                arg_tys,
                handoff_args,
                resolved_ty: resolved_mty,
                propagate_err,
                parent_waits,
                outer_cancel,
                span,
            },
        );

        self.track_binding(slot.value_local);
        self.locals.insert(local, LocalBinding::ParLet { slot });
        self.local_tys.insert(local, resolved_ty);
    }

    /// Capture parent locals once, in source order. Variables introduced by
    /// a block, pattern, or lambda inside the initializer belong to the child.
    fn par_captures(
        &self,
        init: &HirExpr,
        retired: &mut BTreeSet<SemaLocalId>,
    ) -> Vec<(SemaLocalId, HandoffMode)> {
        let mut captures: Vec<(SemaLocalId, HandoffMode)> = Vec::new();
        let mut add = |id, moved| {
            if !self.locals.contains_key(&id) {
                return;
            }
            if let Some((_, mode)) = captures.iter_mut().find(|(local, _)| *local == id) {
                if moved {
                    *mode = HandoffMode::Transfer;
                }
            } else {
                captures.push((
                    id,
                    if moved {
                        HandoffMode::Transfer
                    } else {
                        HandoffMode::ShareCopy
                    },
                ));
            }
        };
        finch_sema::visit::visit_expr(init, &mut |expr: &HirExpr| {
            match &expr.kind {
                HirExprKind::Local(id) => add(*id, false),
                HirExprKind::Move { local, aliases, .. } => {
                    add(*local, true);
                    retired.extend(aliases);
                }
                HirExprKind::Closure { captures, .. } => {
                    for cap in captures {
                        if let Some(aliases) = &cap.transfer_aliases {
                            retired.extend(aliases);
                        }
                        add(
                            cap.local,
                            cap.mode == CaptureMode::ConsumingSend
                                || cap.transfer_aliases.is_some(),
                        );
                    }
                    return false;
                }
                _ => {}
            }
            true
        });
        captures
    }

    /// Reuse ordinary call lowering so that task initializers and synchronous
    /// expressions agree on dispatch, argument packing and error handling.
    fn par_initializer(
        &mut self,
        init: &HirExpr,
        source_ty: &Ty,
        target_ty: &Ty,
        captures: &[(SemaLocalId, HandoffMode)],
        arg_tys: &[MirType],
    ) -> MirCallee {
        let span = init.span;
        let mty = self.ctx.lower_ty(target_ty);
        let params = captures
            .iter()
            .zip(arg_tys)
            .map(|((id, _), ty)| {
                (
                    self.hir_locals_meta.get(id).map(|m| m.name.clone()),
                    ty.clone(),
                    span,
                )
            })
            .collect();
        let symbol = format!(
            "{}$par_body_{}",
            self.b.func().symbol,
            self.ctx.fresh_synthetic_id()
        );
        let fid = self.ctx.reserve_func(symbol, params, mty, span);
        let mut builder =
            crate::builder::MirBuilder::new(self.ctx.module.functions[fid.index()].clone());
        builder.func_mut().is_cancellable = true;
        let mut child = FnLowerer::new(
            self.ctx,
            builder,
            self.subst.clone(),
            self.self_ty.clone(),
            target_ty.clone(),
            false,
        );
        child.hir_locals_meta.clone_from(&self.hir_locals_meta);
        child.local_tys.clone_from(&self.local_tys);
        for ((id, _), slot) in captures.iter().zip(&child.b.func().params) {
            child.locals.insert(*id, LocalBinding::Direct(*slot));
        }
        // Preserve the actual first admission, handoff, join and cancellation
        // edge. Only the child can evaluate the recursive arguments.
        if let Some(call) = self.par_tail {
            child.lower_tail_loop(call);
        } else {
            let value = if source_ty != target_ty
                && let Ty::Result { ok, .. } = target_ty
                && let MirType::Enum(enum_id) = child.b.func().return_ty
            {
                let payload = child.lower_propagate_expr(init, ok, span);
                let out = child.b.new_temp(MirType::Enum(enum_id), None, span);
                if child.is_live() {
                    child
                        .b
                        .set_variant(out, enum_id, RES_OK_TAG, vec![payload], span);
                }
                Operand::move_local(out)
            } else {
                child.lower_expr(init)
            };
            if child.is_live() {
                child.emit_return(Some(value), span);
            }
        }
        let body = child.finish();
        self.ctx.module.functions[fid.index()] = body;
        MirCallee::Direct(fid)
    }
}
