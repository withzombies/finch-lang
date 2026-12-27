//! Compute callback effects in synchronous rounds. Preserving the round
//! boundary preserves which diagnostic trace appears first. A changed
//! summary can only affect bodies which read that callee's contract.

use std::collections::{HashMap, HashSet};

use super::{
    assigned_local, callback_def,
    calls::{CallTargets, is_item_of, needs_contract},
    is_send_projection, trait_methods,
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirFunction,
    HirParam, HirPattern, HirPatternKind, HirStmt, HirStmtKind, MaxInvocations, ParamSummary,
    ShareRequirement,
};
use crate::ids::{ClosureId, DefId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;
use crate::visit::{Visitor, visit_block};

mod origins;
use super::dispatchers::{self, Receives};
use origins::{Origin, Origins, Projection, Sources};

fn initial(n: usize) -> Vec<ParamSummary> {
    vec![
        ParamSummary {
            max_invocations: MaxInvocations::Zero,
            ..ParamSummary::default()
        };
        n
    ]
}

pub(super) fn infer<'a>(ctx: &mut SemaContext, functions: impl Iterator<Item = &'a HirFunction>) {
    let mut bodies = Vec::new();
    for f in functions {
        ctx.callback_summaries.entry(f.def_id).or_insert_with(|| {
            let mut bottom = initial(f.params.len());
            trait_methods::declare(f, &mut bottom);
            bottom
        });
        if !f.params.is_empty()
            && let Some(body) = &f.body
        {
            bodies.push((f, body));
        }
    }
    solve(ctx, &bodies);
}

/// Record writes during the existing dependency scan. Without a write,
/// local bindings can only refer to earlier bindings.
struct Readers<'a> {
    id: usize,
    readers: &'a mut HashMap<DefId, Vec<usize>>,
    has_writes: bool,
}

pub(super) fn is_write(stmt: &HirStmt) -> bool {
    matches!(&stmt.kind, HirStmtKind::Assign { target, .. } if !matches!(target, HirAssignTarget::Wildcard))
}

impl Visitor<'_> for Readers<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        self.has_writes |= is_write(stmt);
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        let referenced = match &expr.kind {
            HirExprKind::Call { target, .. } => callback_def(target),
            // An indirect call can read this declaration's summary via a let alias.
            HirExprKind::FuncRef { def_id, .. } => Some(*def_id),
            _ => None,
        };
        if let Some(callee) = referenced {
            let users = self.readers.entry(callee).or_default();
            if users.last() != Some(&self.id) {
                users.push(self.id);
            }
        }
        true
    }
}

/// Return the count of body visits so the regression test can bound work
/// without relying on wall-clock timings.
fn solve(ctx: &mut SemaContext, bodies: &[(&HirFunction, &HirBlock)]) -> usize {
    let mut readers: HashMap<DefId, Vec<usize>> = HashMap::new();
    let mut has_writes = Vec::with_capacity(bodies.len());
    for (id, (_, body)) in bodies.iter().enumerate() {
        let mut scan = Readers {
            id,
            readers: &mut readers,
            has_writes: false,
        };
        visit_block(body, &mut scan);
        has_writes.push(scan.has_writes);
    }

    let mut visits = 0;
    let mut pending: Vec<usize> = (0..bodies.len()).collect();
    let mut queued = vec![false; bodies.len()];
    let mut updates = Vec::with_capacity(bodies.len());
    while !pending.is_empty() {
        visits += pending.len();
        for id in pending.drain(..) {
            queued[id] = false;
            let (function, body) = bodies[id];
            updates.push((
                function.def_id,
                Summary::compute(ctx, function, body, has_writes[id]),
            ));
        }
        // All bodies in this round read the same immutable summary table.
        // Publish after reading so a recursive call cannot see a partial update.
        for (callee, computed) in updates.drain(..) {
            if let Some(old) = ctx.callback_summaries.get_mut(&callee)
                && merge(old, computed)
            {
                for &id in readers.get(&callee).into_iter().flatten() {
                    if !queued[id] {
                        pending.push(id);
                        queued[id] = true;
                    }
                }
            }
        }
    }
    visits
}

fn merge(previous: &mut [ParamSummary], computed: Vec<ParamSummary>) -> bool {
    let mut changed = false;
    for (old, new) in previous.iter_mut().zip(computed) {
        for (dest, incoming) in [
            (&mut old.escapes, new.escapes),
            (&mut old.crosses_task, new.crosses_task),
            (&mut old.reaches_task, new.reaches_task),
            (&mut old.called_unchecked, new.called_unchecked),
            (
                &mut old.forwards_scoped_exit_arg,
                new.forwards_scoped_exit_arg,
            ),
            (&mut old.feeds_result_back, new.feeds_result_back),
            (&mut old.retains_env_in_return, new.retains_env_in_return),
        ] {
            if incoming && !*dest {
                *dest = true;
                changed = true;
            }
        }
        if old.required_sharing < new.required_sharing {
            old.required_sharing = new.required_sharing;
            changed = true;
        }
        let merged = old.max_invocations.branch_max(new.max_invocations);
        if old.max_invocations != merged {
            old.max_invocations = merged;
            changed = true;
        }
        for trace in new.trace {
            if !old.trace.contains(&trace) {
                old.trace.push(trace);
                changed = true;
            }
        }
    }
    changed
}

pub(super) struct Summary<'a> {
    ctx: &'a SemaContext,
    where_env: &'a WhereEnv,
    name: &'a str,
    params: &'a [HirParam],
    calls: &'a CallTargets,
    origins: Origins<'a>,
    computed: Vec<ParamSummary>,
    /// Closures called only with elements that a caller has checked.
    receives_elements: HashSet<ClosureId>,
}

impl<'a> Summary<'a> {
    fn compute(
        ctx: &SemaContext,
        func: &HirFunction,
        body: &HirBlock,
        has_writes: bool,
    ) -> Vec<ParamSummary> {
        let mut computed = Summary::inferred(ctx, func, body, has_writes);
        trait_methods::keep_declared(func, &mut computed);
        computed
    }

    pub(super) fn inferred(
        ctx: &SemaContext,
        func: &HirFunction,
        body: &HirBlock,
        has_writes: bool,
    ) -> Vec<ParamSummary> {
        let where_env = ctx.where_env_for(func);
        let calls = CallTargets::collect(ctx, func, body, &where_env);
        Summary::for_params(
            ctx,
            &where_env,
            &func.name,
            Receives {
                receiver: func.locals.iter().find(|l| l.is_self).map(|l| l.id),
                params: &func.params,
            },
            body,
            &calls,
            has_writes,
        )
        .0
    }

    pub(super) fn for_params(
        ctx: &'a SemaContext,
        where_env: &'a WhereEnv,
        name: &'a str,
        receives: Receives<'a>,
        body: &'a HirBlock,
        calls: &'a CallTargets,
        has_writes: bool,
    ) -> (Vec<ParamSummary>, usize) {
        let params = receives.params;
        let mut summary = Self {
            ctx,
            where_env,
            name,
            params,
            calls,
            origins: Origins::new(ctx, params, has_writes),
            computed: initial(params.len()),
            receives_elements: HashSet::new(),
        };
        for (param, effects) in params.iter().zip(&mut summary.computed) {
            effects.called_unchecked = calls.is_confined(param.local_id);
        }
        if let Some(receiver) = receives.receiver {
            summary.origins.mark_unchecked(receiver);
        }

        // A later assignment may reach an earlier read through a loop or a
        // stored closure. Solve just those local dependencies before counting
        // effects. During discovery no parameter origins reach a call site.
        let edge_visits = if has_writes {
            summary.block(body, &mut [], false, false);
            summary.origins.propagate()
        } else {
            0
        };
        let mut counts = vec![MaxInvocations::Zero; params.len()];
        let returned = summary.block(body, &mut counts, false, false);
        summary.record_return(returned);
        for (param, calls) in summary.computed.iter_mut().zip(counts) {
            param.max_invocations = calls;
        }
        (summary.computed, edge_visits)
    }

    fn block(
        &mut self,
        blk: &'a HirBlock,
        inv_counts: &mut [MaxInvocations],
        in_loop: bool,
        in_cross_task: bool,
    ) -> Sources {
        for stmt in &blk.stmts {
            self.stmt(stmt, inv_counts, in_loop, in_cross_task);
        }
        blk.tail_expr
            .as_ref()
            .map_or_else(Sources::default, |expr| {
                self.expr(expr, inv_counts, in_loop, in_cross_task)
            })
    }

    /// A dispatcher can consume a projected item while its producing cursor
    /// stays local. Conversely, when a caller builds `[job]`, an obligation for
    /// those elements applies to the original job itself.
    fn require(&mut self, origin: Origin, supplied: &Ty, need: ShareRequirement) {
        if need == ShareRequirement::Local
            || self.computed[origin.param].required_sharing == ShareRequirement::Value
        {
            return;
        }
        let source = &self.params[origin.param].ty;
        let projected = match need {
            _ if origin.element => ShareRequirement::Elements,
            ShareRequirement::Value
                if source != supplied && is_item_of(self.ctx, source, supplied) =>
            {
                ShareRequirement::Elements
            }
            ShareRequirement::Elements
                if source != supplied && is_item_of(self.ctx, supplied, source) =>
            {
                ShareRequirement::Value
            }
            _ => need,
        };
        let prior = &mut self.computed[origin.param].required_sharing;
        *prior = (*prior).max(projected);
    }

    fn crosses(&mut self, param: usize) {
        let summary = &mut self.computed[param];
        summary.crosses_task = true;
        summary.reaches_task = true;
        summary.required_sharing = ShareRequirement::Value;
    }

    /// A function read back from a collection or a pattern has no known
    /// origin, so its later calls check nothing.
    fn hides(&mut self, value: &Sources, ty: &Ty) {
        if matches!(ty, Ty::Fn { .. }) {
            for origin in &value.params {
                self.computed[origin.param].called_unchecked = true;
            }
        }
    }

    /// A caller sees only the type of its argument. It can miss a closure
    /// inside a class or tuple, or one that a method of the argument makes.
    fn unchecked(&self, value: &Sources, ty: &Ty) -> bool {
        needs_contract(ty, true)
            && !is_ty_send(self.ctx, ty, self.where_env)
            && (value.unchecked
                || value.params.iter().any(|origin| {
                    !origin.element
                        && !dispatchers::shows(self.ctx, &self.params[origin.param].ty, ty)
                }))
    }

    fn reaches_task(&self, callback: &HirExpr, param: usize) -> bool {
        self.calls.reaches_task(self.ctx, callback, param)
            || (self.calls.is_literal_param(callback) && self.is_captured(callback))
    }

    /// A parameter that belongs to an enclosing or a nested literal.
    fn is_captured(&self, value: &HirExpr) -> bool {
        matches!(value.kind, HirExprKind::Local(id) if self.params.iter().all(|p| p.local_id != id))
    }

    fn record_return(&mut self, origins: Sources) {
        for origin in origins.params {
            let p_idx = origin.param;
            self.computed[p_idx].escapes = true;
            self.computed[p_idx].retains_env_in_return = true;
            self.computed[p_idx].called_unchecked = true;
            self.computed[p_idx]
                .trace
                .push(format!("returned from `{}`", self.name));
        }
    }

    fn bind_pattern(
        &mut self,
        pattern: &HirPattern,
        origins: &Sources,
        projection: Option<Projection<'a>>,
    ) {
        if origins.is_empty() {
            return;
        }
        let is_whole = projection.is_none() && matches!(pattern.kind, HirPatternKind::Binding(_));
        pattern.for_each_binding(&mut |id, ty| {
            // As with a field, a Send part leaves the value that it was in behind.
            // The whole value under a second name is still that value.
            if is_whole || !is_ty_send(self.ctx, ty, self.where_env) {
                self.origins.bind(id, origins, projection);
            }
        });
    }

    fn assign(
        &mut self,
        target: &'a HirAssignTarget,
        rhs: &Sources,
        inv_counts: &mut [MaxInvocations],
        in_loop: bool,
        in_cross_task: bool,
    ) {
        let local = match target {
            HirAssignTarget::Local(id) => Some(*id),
            HirAssignTarget::Field { receiver, .. } => {
                self.expr(receiver, inv_counts, in_loop, in_cross_task);
                for &origin in &rhs.params {
                    let p_idx = origin.param;
                    self.computed[p_idx].escapes = true;
                    self.computed[p_idx].called_unchecked = true;
                    self.computed[p_idx]
                        .trace
                        .push(format!("stored in field inside `{}`", self.name));
                }
                assigned_local(receiver)
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                self.expr(receiver, inv_counts, in_loop, in_cross_task);
                self.expr(index, inv_counts, in_loop, in_cross_task);
                assigned_local(receiver)
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.assign(part, rhs, inv_counts, in_loop, in_cross_task);
                }
                None
            }
            HirAssignTarget::Wildcard => None,
        };
        if let Some(id) = local {
            self.origins.bind(id, rhs, None);
        }
    }

    fn stmt(
        &mut self,
        stmt: &'a HirStmt,
        inv_counts: &mut [MaxInvocations],
        in_loop: bool,
        in_cross_task: bool,
    ) {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                let rhs = init
                    .as_ref()
                    .map(|e| self.expr(e, inv_counts, in_loop, in_cross_task))
                    .unwrap_or_default();
                self.bind_pattern(pattern, &rhs, None);
            }
            HirStmtKind::ParLet { init, .. } => {
                // Anything referenced in a `par let` initializer crosses a task boundary.
                let used = self.expr(init, inv_counts, in_loop, true);
                for origin in used.params {
                    let p_idx = origin.param;
                    self.crosses(p_idx);
                    self.computed[p_idx]
                        .trace
                        .push(format!("crossed `par let` boundary in `{}`", self.name));
                }
            }
            HirStmtKind::Assign { target, value, .. } => {
                let rhs = self.expr(value, inv_counts, in_loop, in_cross_task);
                self.assign(target, &rhs, inv_counts, in_loop, in_cross_task);
            }
            HirStmtKind::Return(Some(e)) => {
                let returned = self.expr(e, inv_counts, in_loop, in_cross_task);
                self.record_return(returned);
            }
            HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.cond(c, inv_counts, in_loop, in_cross_task);
                }
                let mut else_inv = vec![MaxInvocations::Zero; inv_counts.len()];
                self.block(else_body, &mut else_inv, in_loop, in_cross_task);
                for (i, ei) in else_inv.into_iter().enumerate() {
                    inv_counts[i] = inv_counts[i].seq(ei);
                }
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    self.cond(c, inv_counts, true, in_cross_task);
                }
                self.block(body, inv_counts, true, in_cross_task);
            }
            HirStmtKind::For {
                pattern,
                iterable,
                item_ty,
                body,
                ..
            } => {
                let items = self.expr(iterable, inv_counts, in_loop, in_cross_task);
                self.bind_pattern(
                    pattern,
                    &items,
                    Some(Projection {
                        iterable: &iterable.ty,
                        item: item_ty,
                    }),
                );
                self.block(body, inv_counts, true, in_cross_task);
            }
            HirStmtKind::Expr(e) => {
                let _ = self.expr(e, inv_counts, in_loop, in_cross_task);
            }
        }
    }

    fn cond(
        &mut self,
        cond: &'a HirCondition,
        inv_counts: &mut [MaxInvocations],
        in_loop: bool,
        in_cross_task: bool,
    ) {
        match cond {
            HirCondition::Expr(e) => {
                self.expr(e, inv_counts, in_loop, in_cross_task);
            }
            HirCondition::Let { local, value } => {
                let origins = self.expr(value, inv_counts, in_loop, in_cross_task);
                self.origins.bind(*local, &origins, None);
            }
            HirCondition::Case { pattern, value } => {
                let origins = self.expr(value, inv_counts, in_loop, in_cross_task);
                self.hides(&origins, &value.ty);
                self.bind_pattern(pattern, &origins, None);
            }
        }
    }

    fn expr(
        &mut self,
        expr: &'a HirExpr,
        inv_counts: &mut [MaxInvocations],
        in_loop: bool,
        in_cross_task: bool,
    ) -> Sources {
        match &expr.kind {
            HirExprKind::Local(loc) => {
                let set = self.origins.read(*loc);
                if in_cross_task {
                    for &origin in &set.params {
                        let p_idx = origin.param;
                        self.crosses(p_idx);
                        self.computed[p_idx]
                            .trace
                            .push(format!("used across task boundary in `{}`", self.name));
                    }
                }
                set
            }
            HirExprKind::Call {
                target,
                args,
                callee,
                receiver,
            } => {
                let mut result_origins = Sources::default();
                let callee = callee.as_deref();
                let mut called = HashSet::new();
                if let Some(c) = callee {
                    let c_origins = self.expr(c, inv_counts, in_loop, in_cross_task);
                    let step = if in_loop {
                        MaxInvocations::Many
                    } else {
                        MaxInvocations::ZeroOrOne
                    };
                    for &origin in &c_origins.params {
                        let p_idx = origin.param;
                        inv_counts[p_idx] = inv_counts[p_idx].seq(step);
                        if in_cross_task {
                            self.crosses(p_idx);
                        }
                    }
                    called = c_origins.params;
                }

                // A collection method gives its callback only the elements
                // and arguments, so those decide what the callback receives.
                let feeds = dispatchers::feeds_elements(target, receiver.as_deref());
                let mut unchecked = false;
                if let Some(r) = receiver {
                    let r_origins = self.expr(r, inv_counts, in_loop, in_cross_task);
                    if !r_origins.params.is_empty()
                        && self.calls.shares_elements(self.ctx, target, r, args)
                    {
                        let reaches = self.calls.uses_elements(
                            self.ctx,
                            target,
                            r,
                            args,
                            |callback, index| self.reaches_task(callback, index),
                        );
                        for &origin in &r_origins.params {
                            self.require(origin, &r.ty, ShareRequirement::Elements);
                            self.computed[origin.param].reaches_task |= reaches;
                        }
                    }
                    unchecked = self.unchecked(&r_origins, &r.ty);
                    // As with a field, a Send result leaves its receiver behind.
                    if !is_ty_send(self.ctx, &expr.ty, self.where_env) {
                        result_origins.extend(r_origins);
                    }
                }

                let contract = self.calls.resolve(self.ctx, target, callee, args);
                let callee_def = contract.def;
                let callee_name = callee_def
                    .map(|d| self.ctx.def_name(d))
                    .unwrap_or_else(|| "<call>".to_string());

                // Check if this is `scoped(_:onExit:)` / `scoped(acquire:_:onExit:)` called directly.
                let is_direct_scoped = callee_def.is_some_and(|d| {
                    d == WellKnown::Scoped.def_id() || d == WellKnown::ScopedAcquire.def_id()
                });

                let constructs = matches!(
                    target,
                    CallTarget::StructInit { .. }
                        | CallTarget::ClassInit { .. }
                        | CallTarget::StructCopy { .. }
                        | CallTarget::EnumVariant { .. }
                );
                // The callee can hand an argument that it does not share
                // itself to a callback in the same call.
                let relays = args.iter().any(|a| match &a.ty {
                    Ty::Fn { params, .. } => (0..params.len()).any(|i| self.reaches_task(a, i)),
                    _ => false,
                });
                let mut relays_unchecked = false;
                let mut callbacks = Vec::new();
                for (ai, a) in args.iter().enumerate() {
                    if let HirExprKind::Closure { id, .. } = &a.kind
                        && feeds
                        && !unchecked
                    {
                        self.receives_elements.insert(*id);
                    }
                    let ps = contract.argument(ai, &a.ty);
                    let arg_cross = in_cross_task
                        || (ps.is_some_and(|s| s.crosses_task)
                            && !is_send_projection(self.ctx, self.where_env, a));
                    let arg_loop =
                        in_loop || ps.is_some_and(|s| s.max_invocations == MaxInvocations::Many);
                    let arg_origins = self.expr(a, inv_counts, arg_loop, arg_cross);
                    let is_callback = matches!(a.ty, Ty::Fn { .. });
                    if !is_callback {
                        unchecked |= self.unchecked(&arg_origins, &a.ty);
                    }
                    let keeps = ps.is_none_or(|s| s.called_unchecked)
                        || !dispatchers::checks_callbacks(target, receiver.as_deref());

                    // Aggregate constructors and retaining callees carry their inputs
                    // into the result in both the dependency and effect passes.
                    let retained = ps.map_or_else(|| constructs, |s| s.retains_env_in_return);

                    let relayed = ps.is_some_and(|s| s.required_sharing != ShareRequirement::Local);
                    relays_unchecked |= relayed && self.unchecked(&arg_origins, &a.ty);
                    let reaches = ps.is_some_and(|s| s.reaches_task)
                        || callee.is_some_and(|c| self.reaches_task(c, ai))
                        || (relayed && relays);

                    // Propagate callee's summary back to caller's forwarded parameter.
                    for &origin in &arg_origins.params {
                        let p_idx = origin.param;
                        self.computed[p_idx].called_unchecked |=
                            keeps || (is_callback && feeds && unchecked);
                        if let Some(s) = ps {
                            if s.escapes {
                                self.computed[p_idx].escapes = true;
                                self.computed[p_idx].trace.push(format!(
                                    "`{}` forwards to `{callee_name}` (escapes)",
                                    self.name
                                ));
                            }
                            if s.crosses_task || in_cross_task {
                                self.crosses(p_idx);
                                self.computed[p_idx].trace.push(format!(
                                    "`{}` forwards to `{callee_name}` (crosses task)",
                                    self.name
                                ));
                            }
                            self.computed[p_idx].reaches_task |= reaches;
                            if s.feeds_result_back {
                                self.computed[p_idx].feeds_result_back = true;
                            }
                            self.require(origin, &a.ty, s.required_sharing);
                            if (s.forwards_scoped_exit_arg
                                || (is_direct_scoped && ai + 1 == args.len()))
                                && self
                                    .params
                                    .get(p_idx)
                                    .is_some_and(|p| matches!(p.ty, Ty::Fn { .. }))
                            {
                                self.computed[p_idx].forwards_scoped_exit_arg = true;
                                self.computed[p_idx].trace.push(format!(
                                    "`{}` forwards argument to `onExit:` of `{callee_name}`",
                                    self.name
                                ));
                            }
                            let step = if in_loop && s.max_invocations != MaxInvocations::Zero {
                                MaxInvocations::Many
                            } else {
                                s.max_invocations
                            };
                            inv_counts[p_idx] = inv_counts[p_idx].seq(step);
                        } else if !retained && callee_def.is_none() {
                            // An unknown target can invoke the argument repeatedly.
                            inv_counts[p_idx] = MaxInvocations::Many;
                        }
                    }
                    if is_callback {
                        callbacks.extend(arg_origins.params.iter().copied());
                    }
                    if retained {
                        result_origins.extend(arg_origins);
                    }
                }
                if relays_unchecked {
                    called.extend(callbacks);
                }

                if unchecked || relays_unchecked {
                    for origin in called {
                        self.computed[origin.param].called_unchecked = true;
                    }
                }
                // Constructors return only their arguments. A collection
                // method without a callback returns those and its elements.
                if !constructs
                    && (!feeds || unchecked || args.iter().any(|a| matches!(a.ty, Ty::Fn { .. })))
                    && dispatchers::is_open(&expr.ty)
                {
                    result_origins.unchecked = true;
                }
                result_origins
            }
            HirExprKind::Closure {
                id,
                params,
                captures,
                body,
                ..
            } => {
                if !self.receives_elements.contains(id) {
                    for param in params {
                        self.origins.mark_unchecked(param.local_id);
                    }
                }
                // Any parameter captured by a nested closure inherits the nested closure's context.
                let mut cap_param_origins = Sources::default();
                for cap in captures {
                    cap_param_origins.extend(self.origins.read(cap.local));
                }
                self.block(body, inv_counts, in_loop, in_cross_task);
                cap_param_origins
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let out = self.expr(receiver, inv_counts, in_loop, in_cross_task);
                let _ = self.expr(index, inv_counts, in_loop, in_cross_task);
                out
            }
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::ComputedPropAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. } => {
                // Keep effects of evaluating the receiver in this task.
                // Passing the extracted Send value on to a child imposes no
                // callback obligation on the receiver or its other fields.
                let source = self.expr(receiver, inv_counts, in_loop, in_cross_task);
                if is_ty_send(self.ctx, &expr.ty, self.where_env) {
                    Sources::default()
                } else {
                    source
                }
            }
            HirExprKind::ConvertFunction(inner) => {
                // The result can be stored and called anywhere. A parameter
                // reaching it needs what a callback on several tasks needs.
                let adds_send = expr.ty.function_is_send() == Some(true);
                let origins = self.expr(inner, inv_counts, in_loop, in_cross_task || adds_send);
                if !adds_send {
                    return origins;
                }
                for origin in origins.params {
                    inv_counts[origin.param] = MaxInvocations::Many;
                    self.crosses(origin.param);
                    let summary = &mut self.computed[origin.param];
                    summary.escapes = true;
                    summary.called_unchecked = true;
                    summary
                        .trace
                        .push(format!("became a sendable closure in `{}`", self.name));
                }
                Sources::default()
            }
            HirExprKind::FuncRef {
                receiver: Some(receiver),
                ..
            }
            | HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::Propagate(receiver)
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Check { expr: receiver, .. }
            | HirExprKind::BoxExistential {
                inner: receiver, ..
            } => self.expr(receiver, inv_counts, in_loop, in_cross_task),
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                let mut out = Sources::default();
                for e in elems {
                    let item = self.expr(e, inv_counts, in_loop, in_cross_task);
                    self.hides(&item, &e.ty);
                    out.extend(item);
                }
                out
            }
            HirExprKind::DictLit(entries) => {
                let mut out = Sources::default();
                for (key, value) in entries {
                    for e in [key, value] {
                        let item = self.expr(e, inv_counts, in_loop, in_cross_task);
                        self.hides(&item, &e.ty);
                        out.extend(item);
                    }
                }
                out
            }
            HirExprKind::InterpolatedString(parts) => {
                for part in parts {
                    for e in part.expressions() {
                        self.expr(e, inv_counts, in_loop, in_cross_task);
                    }
                }
                Sources::default()
            }
            HirExprKind::Binary { lhs, rhs, .. } => {
                let mut out = self.expr(lhs, inv_counts, in_loop, in_cross_task);
                out.extend(self.expr(rhs, inv_counts, in_loop, in_cross_task));
                out
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                for c in conditions {
                    self.cond(c, inv_counts, in_loop, in_cross_task);
                }
                // Mutually exclusive branches take branch_max of invocation counts.
                let mut then_inv = vec![MaxInvocations::Zero; inv_counts.len()];
                let mut else_inv = vec![MaxInvocations::Zero; inv_counts.len()];
                let mut origins = self.block(then_branch, &mut then_inv, in_loop, in_cross_task);
                if let Some(eb) = else_branch {
                    origins.extend(self.expr(eb, &mut else_inv, in_loop, in_cross_task));
                }
                for i in 0..inv_counts.len() {
                    let bmax = then_inv[i].branch_max(else_inv[i]);
                    inv_counts[i] = inv_counts[i].seq(bmax);
                }
                origins
            }
            HirExprKind::Match { subject, arms } => {
                let mut origins = Sources::default();
                let ty = &subject.ty;
                let subject = self.expr(subject, inv_counts, in_loop, in_cross_task);
                self.hides(&subject, ty);
                let mut combined = vec![MaxInvocations::Zero; inv_counts.len()];
                for arm in arms {
                    let mut arm_inv = vec![MaxInvocations::Zero; inv_counts.len()];
                    self.bind_pattern(&arm.pattern, &subject, None);
                    if let Some(guard) = &arm.guard {
                        self.expr(guard, &mut arm_inv, in_loop, in_cross_task);
                    }
                    origins.extend(self.expr(&arm.body, &mut arm_inv, in_loop, in_cross_task));
                    for i in 0..inv_counts.len() {
                        combined[i] = combined[i].branch_max(arm_inv[i]);
                    }
                }
                for i in 0..inv_counts.len() {
                    inv_counts[i] = inv_counts[i].seq(combined[i]);
                }
                origins
            }
            HirExprKind::Block(b) => self.block(b, inv_counts, in_loop, in_cross_task),
            // A transfer to one task does not show that several may use it.
            HirExprKind::Move { .. } => Sources::from_elsewhere(),
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::IsQuiet(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::Constant(_)
            | HirExprKind::ModuleLet(_)
            | HirExprKind::FuncRef { receiver: None, .. }
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => Sources::default(),
        }
    }
}

#[cfg(test)]
mod tests;
