//! `if` and `match`.
//!
//! Each branch leaves its value in a slot that the code after them reads. An
//! assignment such as `cart.items = if big { cart.items.appending(x) } else {
//! cart.items }` can store in each branch instead. Every update then knows
//! which storage it replaces and can reuse it, as in a direct assignment.

use finch_diagnostics::Span;
use finch_sema::hir::{HirCondition, HirMatchArm, HirStmtKind};
use finch_sema::{HirBlock, HirExpr, HirExprKind};

use super::assignment::{Store, Target};
use super::fn_lower::{BlockUse, FnLowerer};
use crate::ir::{BlockId, LocalId, Operand, Place, TerminatorKind};

/// What becomes of the value of an `if` or a `match`.
#[derive(Clone, Copy)]
pub(super) enum Use<'t> {
    Value,
    /// The function returns it. See [`FnLowerer::lower_result`].
    Result,
    Store(Store<'t>),
}

/// Where the value of each branch goes.
#[derive(Clone, Copy)]
enum Output<'t> {
    /// `Void` has no slot.
    Slot(Option<LocalId>),
    Result(Option<LocalId>),
    Store(Store<'t>),
}

#[derive(Clone, Copy)]
enum Branch<'e> {
    Block(&'e HirBlock),
    Value(&'e HirExpr),
    Arm(&'e HirMatchArm),
}

impl FnLowerer<'_, '_> {
    /// Lower an `if` or a `match`. The result is void if it is stored.
    pub(super) fn lower_branches(&mut self, expr: &HirExpr, purpose: Use<'_>) -> Operand {
        match &expr.kind {
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let otherwise = else_branch.as_deref();
                self.lower_if(expr, conditions, then_branch, otherwise, purpose)
            }
            HirExprKind::Match { subject, arms } => self.lower_match(expr, subject, arms, purpose),
            _ => self.internal_error_operand("expected branches", &expr.ty, expr.span),
        }
    }

    fn lower_if(
        &mut self,
        expr: &HirExpr,
        conditions: &[HirCondition],
        then_branch: &HirBlock,
        else_branch: Option<&HirExpr>,
        purpose: Use<'_>,
    ) -> Operand {
        let span = expr.span;
        let bb_then = self.b.new_block();
        let bb_else = self.b.new_block();
        let join = self.b.new_block();

        let depth = self.binding_depth();
        self.lower_conditions(conditions, bb_then, bb_else, span);
        let output = self.branch_output(expr, "if_res", purpose);

        self.b.switch_to_block(bb_then);
        let then_branch = Branch::Block(then_branch);
        let mut reached = self.finish_branch(then_branch, output, depth, join);

        self.b.switch_to_block(bb_else);
        self.leave_bindings(depth, span);
        if let Some(value) = else_branch {
            let otherwise = self.finish_branch(Branch::Value(value), output, depth, join);
            reached = reached.or(otherwise);
        } else {
            self.b.goto(join, span);
            reached = Some(self.self_is_built());
        }
        self.b.switch_to_block(join);
        self.join_branches(output, reached, span)
    }

    fn lower_match(
        &mut self,
        expr: &HirExpr,
        subject: &HirExpr,
        arms: &[HirMatchArm],
        purpose: Use<'_>,
    ) -> Operand {
        let span = expr.span;
        let Some(value) = self.eval(subject) else {
            return Operand::const_void();
        };
        let ty = self.resolve_ty(&subject.ty);
        let mty = self.ctx.lower_ty(&ty);
        let value = self.b.save_as("match_subj", value, mty, subject.span);

        // Matching an uninhabited `Never` with 0 arms is statically unreachable.
        if arms.is_empty() || ty.is_never() {
            self.b.terminate(TerminatorKind::Unreachable, span);
            return Operand::const_void();
        }

        let output = self.branch_output(expr, "match_res", purpose);
        let join = self.b.new_block();
        let mut reached = None;

        // The names in the pattern hold what a branch needs. The subject must
        // not pin the collection that the branch updates.
        let ends_early = match purpose {
            Use::Value => false,
            Use::Store(_) => true,
            Use::Result => {
                !self.result_owners.is_empty()
                    && !self.b.func().locals[value.index()]
                        .ty
                        .release_is_observable(&self.ctx.module)
            }
        };
        let match_depth = self.binding_depth();
        self.track_binding(value);
        let depth = self.binding_depth();
        for (i, arm) in arms.iter().enumerate() {
            let body = self.b.new_block();
            let next = self.b.new_block();
            self.test_and_bind_pattern(&arm.pattern, Place::local(value), body, next);

            self.b.switch_to_block(body);
            if let Some(guard) = &arm.guard
                && let Some(passes) = self.eval(guard)
            {
                let guarded = self.b.new_block();
                self.b.branch(passes, guarded, next, guard.span);
                self.b.switch_to_block(guarded);
            }
            if self.is_live() {
                if ends_early {
                    self.b.storage_dead(value, arm.span);
                }
                let arm = self.finish_branch(Branch::Arm(arm), output, depth, join);
                reached = reached.or(arm);
            }

            self.b.switch_to_block(next);
            self.leave_bindings(depth, arm.span);
            if i + 1 == arms.len() {
                // Exhaustive match fallback (statically unreachable per exhaustiveness checker).
                self.b.terminate(TerminatorKind::Unreachable, span);
            }
        }

        self.b.switch_to_block(join);
        self.leave_bindings(match_depth, span);
        self.join_branches(output, reached, span)
    }

    fn branch_output<'t>(&mut self, expr: &HirExpr, name: &str, purpose: Use<'t>) -> Output<'t> {
        if let Use::Store(store) = purpose {
            return Output::Store(store);
        }
        let ty = self.lower_ty(&expr.ty);
        let slot = self.result_slot(ty, Some(name), expr.span);
        if matches!(purpose, Use::Result) {
            Output::Result(slot)
        } else {
            Output::Slot(slot)
        }
    }

    /// `reached` is what a branch that gets here returned, if there is one.
    fn join_branches(&mut self, output: Output<'_>, reached: Option<bool>, span: Span) -> Operand {
        let Some(built) = reached else {
            self.b.terminate(TerminatorKind::Unreachable, span);
            return Operand::const_void();
        };
        self.set_self_built(built);
        match output {
            Output::Slot(slot) | Output::Result(slot) => Operand::result(slot),
            Output::Store(_) => Operand::const_void(),
        }
    }

    /// Lower one branch up to its edge to `join`. If it gets there, return
    /// whether an initializer has built `self` by then. All branches that get
    /// there agree. The next branch starts with the state before this one.
    fn finish_branch(
        &mut self,
        branch: Branch<'_>,
        output: Output<'_>,
        depth: usize,
        join: BlockId,
    ) -> Option<bool> {
        let before = self.self_is_built();
        let reached = self.lower_branch(branch, output, depth, join);
        let built = self.self_is_built();
        self.set_self_built(before);
        reached.then_some(built)
    }

    /// The bindings since `depth` end on the edge to `join`.
    fn lower_branch(
        &mut self,
        branch: Branch<'_>,
        output: Output<'_>,
        depth: usize,
        join: BlockId,
    ) -> bool {
        let span = branch.span();
        let value = match output {
            Output::Slot(slot) => {
                if slot.is_none() && matches!(branch, Branch::Block(_)) {
                    self.block_use = BlockUse::Unused;
                }
                self.branch_value(branch)
            }
            Output::Result(_) => self.branch_result(branch),
            Output::Store(store) => self.store_branch(store, branch, depth),
        };
        if !self.is_live() {
            return false;
        }
        if let (Output::Slot(Some(slot)) | Output::Result(Some(slot)), Some(value)) =
            (output, &value)
        {
            self.b.set(slot, value.clone(), span);
        }
        self.end_bindings_on_edge(depth, span);
        if let (Output::Store(store), Some(value)) = (output, value) {
            self.store_target(store.place.clone(), value, store.span);
        }
        self.b.goto(join, span);
        true
    }

    fn branch_value(&mut self, branch: Branch<'_>) -> Option<Operand> {
        match branch {
            Branch::Block(block) => self.lower_block_value(block),
            Branch::Value(value) => self.eval(value),
            Branch::Arm(arm) => self.eval(&arm.body),
        }
    }

    fn branch_result(&mut self, branch: Branch<'_>) -> Option<Operand> {
        let value = match branch {
            Branch::Block(block) => return self.lower_block_result(block),
            Branch::Value(value) => value,
            Branch::Arm(arm) => &arm.body,
        };
        let value = self.lower_result(value);
        self.is_live().then_some(value)
    }

    /// Store the value of a branch, or return it if the caller has to end the
    /// bindings since `depth` first. That is the case if doing so can run a
    /// user method, which must still find the old value.
    fn store_branch(
        &mut self,
        store: Store<'_>,
        branch: Branch<'_>,
        depth: usize,
    ) -> Option<Operand> {
        let value = match branch {
            Branch::Block(block) if !has_children(block) => {
                let inner = self.binding_depth();
                self.lower_statements(block, None);
                let value = match &block.tail_expr {
                    Some(tail) if self.is_live() => {
                        self.store_branch(store, Branch::Value(tail), depth)
                    }
                    _ => None,
                };
                self.leave_bindings(inner, block.span);
                return value;
            }
            Branch::Block(block) => return self.lower_block_value(block),
            Branch::Value(value) => value,
            Branch::Arm(arm) => &arm.body,
        };
        if let HirExprKind::Block(block) = &value.kind {
            return self.store_branch(store, Branch::Block(block), depth);
        }
        if self.bindings_are_observable(depth) {
            // The value needs its own claim to outlive the bindings.
            return self.save_expr(value).map(Operand::move_local);
        }
        self.replace(store, value);
        None
    }

    /// Whether an assignment of `value` stores in its branches. This only
    /// pays off if one of them can reuse the storage of the old value.
    /// Updating in place can delay the `drop` of an element that a branch
    /// removes, so a value that runs one is still built first.
    pub(super) fn stores_in_branches(&mut self, place: &Target, value: &HirExpr) -> bool {
        let ty = self.lower_ty(&value.ty);
        match place {
            // The last use of a plain local moves its value already, unless it
            // contains objects.
            Target::Store(place)
                if !place.is_local() || ty.release_is_observable(&self.ctx.module) => {}
            Target::Dictionary { .. } => {}
            _ => return false,
        }
        let branches = matches!(
            value.kind,
            HirExprKind::If { .. } | HirExprKind::Match { .. }
        );
        branches && !ty.release_runs_a_method(&self.ctx.module) && self.a_branch_updates(value)
    }

    fn a_branch_updates(&mut self, value: &HirExpr) -> bool {
        let in_block = |this: &mut Self, block: &HirBlock| {
            let tail = block.tail_expr.as_ref();
            !has_children(block) && tail.is_some_and(|tail| this.a_branch_updates(tail))
        };
        match &value.kind {
            HirExprKind::If {
                then_branch,
                else_branch: Some(otherwise),
                ..
            } => in_block(self, then_branch) || self.a_branch_updates(otherwise),
            HirExprKind::Match { subject, arms } => {
                // The subject ends after the branches. A user method that runs
                // then must not find the new value yet.
                let ty = self.lower_ty(&subject.ty);
                !ty.release_runs_a_method(&self.ctx.module)
                    && arms.iter().any(|arm| self.a_branch_updates(&arm.body))
            }
            HirExprKind::Block(block) => in_block(self, block),
            _ => !self.steps(value).origins.is_empty(),
        }
    }
}

impl Branch<'_> {
    fn span(self) -> Span {
        match self {
            Self::Block(block) => block.span,
            Self::Value(value) => value.span,
            Self::Arm(arm) => arm.span,
        }
    }
}

/// The children of a block end after its value is known.
fn has_children(block: &HirBlock) -> bool {
    let is_child = |kind: &HirStmtKind| matches!(kind, HirStmtKind::ParLet { .. });
    block.stmts.iter().any(|stmt| is_child(&stmt.kind))
}
