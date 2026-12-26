//! Control-flow dataflow pass for definite initialization, single initialization
//! of `let` bindings & fields, complete `init` field initialization without escaping
//! partial `self`, `guard ... else` divergence, and missing returns
//! (`guide/src/structs-and-classes.md`, `guide/src/enums-and-matching.md`).

use std::collections::{HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::{FieldInfo, SemaContext};
use crate::first_stores::FirstStores;
use crate::hir::{
    FuncKind, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirFunction,
    HirPattern, HirStmt, HirStmtKind,
};
use crate::ids::LocalId;
use crate::self_builds::{Completions, SelfBuilds};
use crate::ty::Ty;
use crate::visit::{Visitor, visit_block};

/// Per-path initialization state for a local variable or `self` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitState {
    /// Definitely uninitialized on all incoming paths.
    Uninit,
    /// Initialized on some paths, uninitialized on others.
    MaybeInit,
    /// Definitely initialized on all incoming paths.
    Init,
}

impl InitState {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Init, Self::Init) => Self::Init,
            (Self::Uninit, Self::Uninit) => Self::Uninit,
            _ => Self::MaybeInit,
        }
    }

    const fn is_definitely_init(self) -> bool {
        matches!(self, Self::Init)
    }

    const fn may_be_init(self) -> bool {
        matches!(self, Self::Init | Self::MaybeInit)
    }
}

#[derive(Debug, Clone)]
struct FlowState {
    /// Whether this program point is reachable (not after `return`/`break`/`continue`/`Never`).
    reachable: bool,
    /// Initialization state of each local variable.
    locals: HashMap<LocalId, InitState>,
    /// Initialization state of each stored field of `self` (only populated in `init`).
    self_fields: Vec<InitState>,
    /// The statements that set the last of these fields.
    completed: Completions,
}

impl FlowState {
    fn join(a: &Self, b: &Self, builds: &mut SelfBuilds) -> Self {
        match (a.reachable, b.reachable) {
            (false, false) => a.clone(),
            (true, false) => a.clone(),
            (false, true) => b.clone(),
            (true, true) => {
                let mut locals = HashMap::new();
                for (&id, &st_a) in &a.locals {
                    let st_b = b.locals.get(&id).copied().unwrap_or(InitState::Uninit);
                    locals.insert(id, st_a.join(st_b));
                }
                for (&id, &st_b) in &b.locals {
                    locals
                        .entry(id)
                        .or_insert_with(|| InitState::Uninit.join(st_b));
                }
                let self_fields = a
                    .self_fields
                    .iter()
                    .zip(b.self_fields.iter())
                    .map(|(x, y)| x.join(*y))
                    .collect();
                Self {
                    reachable: true,
                    locals,
                    self_fields,
                    completed: builds.join(&a.completed, &b.completed),
                }
            }
        }
    }
}

struct InitChecker<'a> {
    ctx: &'a SemaContext,
    func: &'a HirFunction,
    local_is_var: HashMap<LocalId, bool>,
    local_is_param: HashMap<LocalId, bool>,
    local_names: HashMap<LocalId, String>,
    self_local: Option<LocalId>,
    init_fields: Vec<FieldInfo>,
    is_init: bool,
    /// Which enclosing callable forbids a normal return, if any.
    never_kind: Option<&'static str>,
    continue_states: Vec<Vec<FlowState>>,
    /// Whether every field is set before each enclosing loop.
    complete_loops: Vec<bool>,
    self_builds: SelfBuilds,
    first_stores: &'a mut FirstStores,
    bag: &'a mut DiagnosticBag,
}

/// Runs definite initialization, `let` single-assignment, `guard` divergence,
/// `init` field coverage, partial-`self` escape, and return coverage checks on `func`.
pub(crate) fn check_function_definite_init(
    ctx: &SemaContext,
    func: &HirFunction,
    bag: &mut DiagnosticBag,
) -> FirstStores {
    let mut first_stores = FirstStores::default();
    let Some(body) = &func.body else {
        return first_stores;
    };

    let is_init = func.kind == FuncKind::Init;
    let owner = func.owner_ty.as_ref().and_then(Ty::nominal_def);
    let init_fields = match owner {
        Some(owner) if is_init => ctx.stored_fields(owner).to_vec(),
        _ => Vec::new(),
    };

    let mut local_is_var = HashMap::new();
    let mut local_is_param = HashMap::new();
    let mut local_names = HashMap::new();
    let mut self_local = None;
    let mut initial_locals = HashMap::new();

    for loc in &func.locals {
        local_is_var.insert(loc.id, loc.is_var);
        local_is_param.insert(loc.id, loc.is_param);
        local_names.insert(loc.id, loc.name.clone());
        if loc.is_self {
            self_local = Some(loc.id);
        }
        if loc.is_param || loc.is_self {
            initial_locals.insert(loc.id, InitState::Init);
        }
    }

    // In explicit `init`, stored fields with declaration defaults are ALREADY initialized
    // before the body runs (`guide/src/structs-and-classes.md#pattern-2-explicit-init`).
    let self_fields: Vec<InitState> = init_fields
        .iter()
        .map(|f| {
            if f.default_expr.is_some() {
                InitState::Init
            } else {
                InitState::Uninit
            }
        })
        .collect();

    // With a default for every field, `self` is complete from the start.
    let complete = is_init && self_fields.iter().all(|field| field.is_definitely_init());
    let state = FlowState {
        reachable: true,
        locals: initial_locals,
        self_fields,
        completed: complete.then_some(func.span).into_iter().collect(),
    };
    let errors = bag.len();

    let mut checker = InitChecker {
        ctx,
        func,
        local_is_var,
        local_is_param,
        local_names,
        self_local,
        init_fields,
        is_init,
        never_kind: None,
        continue_states: Vec::new(),
        complete_loops: Vec::new(),
        self_builds: SelfBuilds::default(),
        first_stores: &mut first_stores,
        bag,
    };

    checker.check_callable_body(body, state, &func.ret_ty, func.span, Some(&func.name));
    let builds = std::mem::take(&mut checker.self_builds);
    // Another error about a field explains more than its effect on `self`.
    if bag.len() == errors
        && let Some(id) = self_local
    {
        for span in builds.finish(bag) {
            first_stores.record(id, span, true, false);
        }
    }
    first_stores
}

/// A statement that cannot reach the next statement also cannot contribute
/// a value to a surrounding expression. Nested branches carry this fact in
/// their type. A `guard` can succeed and a `par let` runs in a child.
pub(crate) fn statement_diverges(stmt: &HirStmt) -> bool {
    match &stmt.kind {
        HirStmtKind::Return(_) | HirStmtKind::Break | HirStmtKind::Continue => true,
        HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
            init.as_ref().is_some_and(|expr| expr.ty.is_never())
        }
        HirStmtKind::Assign { op, value, .. } => value.ty.is_never() && !op.is_lazy(),
        HirStmtKind::Expr(value) => value.ty.is_never(),
        HirStmtKind::While { conditions, body } => {
            matches!(
                conditions.as_slice(),
                [HirCondition::Expr(HirExpr {
                    kind: HirExprKind::BoolLit(true),
                    ..
                })]
            ) && !block_contains_break(body)
        }
        HirStmtKind::ParLet { .. } | HirStmtKind::Guard { .. } | HirStmtKind::For { .. } => false,
    }
}

impl<'a> InitChecker<'a> {
    /// A closure has its own exit paths, even when its return type comes from
    /// the surrounding call. Consume the local state so it cannot leak out.
    fn check_callable_body(
        &mut self,
        body: &HirBlock,
        mut state: FlowState,
        ret_ty: &Ty,
        span: Span,
        name: Option<&str>,
    ) {
        // An explicit return exits the innermost callable. A Void closure
        // can return normally even when its enclosing function never does.
        let kind = if name.is_some() {
            "function"
        } else {
            "closure"
        };
        let outer = std::mem::replace(&mut self.never_kind, ret_ty.is_never().then_some(kind));
        self.check_block(body, &mut state);
        self.never_kind = outer;
        if !state.reachable {
            return;
        }
        let owner = || name.map_or_else(|| "closure".to_owned(), |n| format!("function `{n}`"));
        if self.is_init {
            self.check_all_self_fields_init(&state, span);
        } else if ret_ty.is_never() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "{} returning `Never` cannot finish normally",
                    owner()
                ))
                .with_code("E0320")
                .with_primary_label(
                    span,
                    format!("this path reaches the end of a `Never`-returning {kind}"),
                ),
            );
        } else if *ret_ty != Ty::Void && !ret_ty.is_error() && body.tail_expr.is_none() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "missing return in {} expected to return `{}`",
                    owner(),
                    self.ctx.display_ty(ret_ty)
                ))
                .with_code("E0321")
                .with_primary_label(span, "not all control paths return a value"),
            );
        }
    }

    fn check_block(&mut self, block: &HirBlock, state: &mut FlowState) {
        for stmt in &block.stmts {
            if !state.reachable {
                break;
            }
            self.check_stmt(stmt, state);
        }
        if state.reachable
            && let Some(tail) = &block.tail_expr
        {
            self.check_expr(tail, state);
            if tail.ty.is_never() {
                state.reachable = false;
            }
        }
    }

    fn check_stmt(&mut self, stmt: &HirStmt, state: &mut FlowState) {
        let diverges = statement_diverges(stmt);
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(expr) = init {
                    self.check_expr(expr, state);
                    if !diverges {
                        self.mark_pattern_init(pattern, InitState::Init, state);
                    }
                } else {
                    self.mark_pattern_init(pattern, InitState::Uninit, state);
                }
            }
            HirStmtKind::ParLet { local, init, .. } => {
                self.check_expr(init, state);
                state.locals.insert(*local, InitState::Init);
            }
            HirStmtKind::Assign { target, op, value } => {
                // Compound assignment reads target first!
                let is_compound = !matches!(op, finch_syntax::ast::AssignOp::Assign);
                if is_compound {
                    self.check_assign_target_read(target, stmt.span, state);
                }
                let skipped = op.is_lazy().then(|| state.clone());
                self.check_expr(value, state);
                if !diverges {
                    self.check_assign_target_write(target, stmt.span, state);
                    if self.is_init
                        && state.completed.is_empty()
                        && self.first_uninit_self_field(state).is_none()
                    {
                        state.completed.insert(stmt.span);
                    }
                }
                if let Some(skipped) = skipped {
                    self.join_skipped(value, state, &skipped);
                }
            }
            HirStmtKind::Return(opt_expr) => {
                if let Some(expr) = opt_expr {
                    self.check_expr(expr, state);
                }
                if self.is_init {
                    self.check_all_self_fields_init(state, stmt.span);
                }
                // An invalid expression already has a more specific diagnostic.
                if let Some(kind) = self.never_kind
                    && opt_expr
                        .as_ref()
                        .is_none_or(|e| !e.ty.is_never() && !e.ty.is_error())
                {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot return normally from a {kind} returning `Never`"
                        ))
                        .with_code("E0320")
                        .with_primary_label(stmt.span, "no value of type `Never` exists to return"),
                    );
                }
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let mut else_state = state.clone();
                for cond in conditions {
                    self.check_condition(cond, state);
                }
                self.check_block(else_body, &mut else_state);
                if else_state.reachable {
                    self.bag.emit(
                        Diagnostic::error("`guard` body may not fall through")
                            .with_code("E0322")
                            .with_primary_label(
                                else_body.span,
                                "must exit the enclosing scope via `return`, `break`, `continue`, or a `Never` call",
                            ),
                    );
                }
            }
            HirStmtKind::While { conditions, body } => {
                let after = self.check_loop(state, body, |checker, state| {
                    for cond in conditions {
                        checker.check_condition(cond, state);
                    }
                });
                if !diverges {
                    *state = after;
                }
            }
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.check_expr(iterable, state);
                *state = self.check_loop(state, body, |checker, state| {
                    checker.mark_pattern_init(pattern, InitState::Init, state);
                });
            }
            HirStmtKind::Break => {
                if self.complete_loops.last() == Some(&false) {
                    self.self_builds.leave(&state.completed);
                }
            }
            HirStmtKind::Continue => {
                if let Some(top) = self.continue_states.last_mut() {
                    top.push(state.clone());
                }
            }
            HirStmtKind::Expr(expr) => self.check_expr(expr, state),
        }
        if diverges {
            state.reachable = false;
        }
    }

    /// Check two turns of a loop and return the state after it. `enter` runs
    /// at the start of each turn. The second turn starts from every state that
    /// can reach it, including through `continue`, so it finds a `let` that is
    /// assigned again. A declaration in the body starts over on each turn.
    fn check_loop(
        &mut self,
        before: &FlowState,
        body: &HirBlock,
        enter: impl Fn(&mut Self, &mut FlowState),
    ) -> FlowState {
        let first_new = self.bag.len();
        let mut after = before.clone();
        self.continue_states.push(Vec::new());
        self.complete_loops.push(!before.completed.is_empty());
        enter(self, &mut after);
        self.check_block(body, &mut after);
        let continues = self.continue_states.pop().unwrap_or_default();

        let mut again = continues
            .iter()
            .fold(after.clone(), |state, next| self.join(&state, next));
        again = self.join(before, &again);
        again
            .locals
            .retain(|local, _| before.locals.contains_key(local));
        let outer_continues = std::mem::take(&mut self.continue_states);
        let reported = std::mem::take(self.bag);
        enter(self, &mut again);
        self.check_block(body, &mut again);
        self.continue_states = outer_continues;
        self.complete_loops.pop();
        let repeated = std::mem::replace(self.bag, reported);

        let key = |d: &Diagnostic| {
            let code = d.code.map(|code| code.as_str());
            (d.primary_span(), code, d.message.clone())
        };
        let seen: HashSet<_> = self.bag.diagnostics()[first_new..]
            .iter()
            .map(key)
            .collect();
        for diagnostic in repeated.into_vec() {
            if !seen.contains(&key(&diagnostic)) {
                self.bag.emit(diagnostic);
            }
        }
        // The body might not run at all.
        self.join(before, &after)
    }

    fn join(&mut self, a: &FlowState, b: &FlowState) -> FlowState {
        FlowState::join(a, b, &mut self.self_builds)
    }

    /// `&&`, `||`, `??` and their assignments can skip `value`.
    fn join_skipped(&mut self, value: &HirExpr, state: &mut FlowState, skipped: &FlowState) {
        state.reachable &= !value.ty.is_never();
        *state = self.join(state, skipped);
    }

    fn check_condition(&mut self, cond: &HirCondition, state: &mut FlowState) {
        match cond {
            HirCondition::Expr(e) => self.check_expr(e, state),
            HirCondition::Let { local, value } => {
                self.check_expr(value, state);
                state.locals.insert(*local, InitState::Init);
            }
            HirCondition::Case { pattern, value } => {
                self.check_expr(value, state);
                self.mark_pattern_init(pattern, InitState::Init, state);
            }
        }
    }

    fn mark_pattern_init(&self, pat: &HirPattern, init_state: InitState, state: &mut FlowState) {
        pat.for_each_binding(&mut |local| {
            state.locals.insert(local, init_state);
        });
    }

    fn check_assign_target_read(
        &mut self,
        target: &HirAssignTarget,
        span: Span,
        state: &mut FlowState,
    ) {
        match target {
            HirAssignTarget::Local(loc) => self.check_local_read(*loc, span, state),
            HirAssignTarget::Field {
                receiver,
                field_index,
                field_name,
                ..
            } => {
                if self.is_init && self.is_self_expr(receiver) {
                    if let Some(st) = state.self_fields.get(*field_index)
                        && !st.is_definitely_init()
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "field `self.{field_name}` used before being initialized"
                            ))
                            .with_code("E0323")
                            .with_primary_label(span, "read before initialization"),
                        );
                    }
                } else {
                    self.check_expr(receiver, state);
                }
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                self.check_expr(receiver, state);
                self.check_expr(index, state);
            }
            HirAssignTarget::Tuple(elems) => {
                for e in elems {
                    self.check_assign_target_read(e, span, state);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }

    fn check_assign_target_write(
        &mut self,
        target: &HirAssignTarget,
        span: Span,
        state: &mut FlowState,
    ) {
        match target {
            HirAssignTarget::Local(loc) => {
                let is_var = self.local_is_var.get(loc).copied().unwrap_or(false);
                let is_param = self.local_is_param.get(loc).copied().unwrap_or(false);
                let name = self
                    .local_names
                    .get(loc)
                    .cloned()
                    .unwrap_or_else(|| format!("{loc}"));
                let prev = state.locals.get(loc).copied().unwrap_or(InitState::Uninit);
                if is_param {
                    self.bag.emit(
                        Diagnostic::error(format!("cannot assign to immutable parameter `{name}`"))
                            .with_code("E0324")
                            .with_primary_label(span, "parameters are immutable"),
                    );
                } else if !is_var && prev.may_be_init() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot assign to immutable `let` binding `{name}` more than once"
                        ))
                        .with_code("E0324")
                        .with_primary_label(span, "`let` binding was already initialized"),
                    );
                }
                self.first_stores.record(
                    *loc,
                    span,
                    prev == InitState::Uninit,
                    prev == InitState::MaybeInit,
                );
                state.locals.insert(*loc, InitState::Init);
            }
            HirAssignTarget::Field {
                receiver,
                field_index,
                field_name,
                ..
            } => {
                if self.is_init && self.is_self_expr(receiver) {
                    if let Some(finfo) = self.init_fields.get(*field_index) {
                        let prev = state
                            .self_fields
                            .get(*field_index)
                            .copied()
                            .unwrap_or(InitState::Uninit);
                        if !finfo.is_var && prev.may_be_init() {
                            let note = if finfo.default_expr.is_some() {
                                format!(
                                    "`let {field_name}` was already initialized by its declaration default"
                                )
                            } else {
                                format!(
                                    "`let {field_name}` was already initialized on an earlier path"
                                )
                            };
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot assign to immutable `let` field `self.{field_name}` more than once"
                                ))
                                .with_code("E0325")
                                .with_primary_label(span, note),
                            );
                        }
                        if let Some(slot) = state.self_fields.get_mut(*field_index) {
                            *slot = InitState::Init;
                        }
                    }
                } else {
                    self.check_expr(receiver, state);
                }
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                self.check_expr(receiver, state);
                self.check_expr(index, state);
            }
            HirAssignTarget::Tuple(elems) => {
                for e in elems {
                    self.check_assign_target_write(e, span, state);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }

    // Actor construction happens outside the turn queue. Even after the
    // last field receives a value, an initializer can still write to it.
    // Publishing an identity here would let a second task enter a method
    // and race that write. Direct access to self.field is checked separately.
    fn check_actor_init_escape(&mut self, span: Span) {
        if self
            .func
            .owner_ty
            .as_ref()
            .is_some_and(|ty| self.ctx.is_actor(ty))
        {
            self.bag.emit(
                Diagnostic::error("an actor initializer cannot publish `self` before it returns")
                    .with_code("E0326")
                    .with_primary_label(span, "the actor is still under construction")
                    .with_help("read or write stored fields through `self` here and call actor methods after construction"),
            );
        }
    }

    fn check_expr(&mut self, expr: &HirExpr, state: &mut FlowState) {
        match &expr.kind {
            HirExprKind::Local(loc) | HirExprKind::Move { local: loc, .. } => {
                if self.is_init && Some(*loc) == self.self_local {
                    // Bare `self` used outside direct `self.field` access -> check ALL fields initialized!
                    if let Some(missing) = self.first_uninit_self_field(state) {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot use `self` before all stored fields are initialized (missing `{missing}`)"
                            ))
                            .with_code("E0326")
                            .with_primary_label(
                                expr.span,
                                format!("partially initialized `self` escapes here (`{missing}` not yet initialized)"),
                            ),
                        );
                    } else {
                        self.self_builds.record_use(&state.completed, expr.span);
                        self.check_actor_init_escape(expr.span);
                    }
                } else {
                    self.check_local_read(*loc, expr.span, state);
                }
            }
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                field_name,
                ..
            } => {
                if self.is_init && self.is_self_expr(receiver) {
                    if let Some(st) = state.self_fields.get(*field_index)
                        && !st.is_definitely_init()
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "stored field `self.{field_name}` read before initialization"
                            ))
                            .with_code("E0323")
                            .with_primary_label(expr.span, "field may not be initialized here"),
                        );
                    }
                } else {
                    self.check_expr(receiver, state);
                }
            }
            HirExprKind::ComputedPropAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. } => {
                self.check_expr(receiver, state);
            }
            HirExprKind::Call {
                callee,
                receiver,
                args,
                ..
            } => {
                if let Some(c) = callee {
                    self.check_expr(c, state);
                }
                if let Some(r) = receiver {
                    self.check_expr(r, state);
                }
                for a in args {
                    self.check_expr(a, state);
                }
            }
            HirExprKind::Unary { operand, .. }
            | HirExprKind::Propagate(operand)
            | HirExprKind::ForceUnwrap(operand)
            | HirExprKind::Expect { expr: operand, .. }
            | HirExprKind::ConvertFunction(operand)
            | HirExprKind::BoxExistential { inner: operand, .. } => {
                self.check_expr(operand, state);
            }
            HirExprKind::Binary { op, lhs, rhs } => {
                self.check_expr(lhs, state);
                let skipped = op.is_lazy().then(|| state.clone());
                self.check_expr(rhs, state);
                if let Some(skipped) = skipped {
                    self.join_skipped(rhs, state, &skipped);
                }
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                self.check_expr(receiver, state);
                self.check_expr(index, state);
            }
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                for e in elems {
                    self.check_expr(e, state);
                }
            }
            HirExprKind::DictLit(pairs) => {
                for (k, v) in pairs {
                    self.check_expr(k, state);
                    self.check_expr(v, state);
                }
            }
            HirExprKind::InterpolatedString(parts) => {
                for p in parts {
                    for e in p.expressions() {
                        self.check_expr(e, state);
                    }
                }
            }
            HirExprKind::FuncRef { receiver, .. } => {
                if let Some(r) = receiver {
                    self.check_expr(r, state);
                }
            }
            HirExprKind::Closure {
                captures,
                locals,
                ret_ty,
                body,
                ..
            } => {
                // Capturing `self` inside `init` before all fields are initialized is forbidden!
                for cap in captures {
                    if self.is_init && Some(cap.local) == self.self_local {
                        if let Some(missing) = self.first_uninit_self_field(state) {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot capture partially initialized `self` in closure (missing `{missing}`)"
                                ))
                                .with_code("E0326")
                                .with_primary_label(expr.span, "closure captures `self` before all fields are initialized"),
                            );
                        } else {
                            self.self_builds.record_use(&state.completed, cap.span);
                            self.check_actor_init_escape(cap.span);
                        }
                    } else {
                        self.check_local_read(cap.local, cap.span, state);
                    }
                }
                let mut inner_state = state.clone();
                for loc in locals {
                    if loc.is_param {
                        inner_state.locals.insert(loc.id, InitState::Init);
                    }
                }
                let saved_is_init = self.is_init;
                self.is_init = false;
                self.check_callable_body(body, inner_state, ret_ty, expr.span, None);
                self.is_init = saved_is_init;
            }
            HirExprKind::Block(b) => {
                self.check_block(b, state);
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let mut then_state = state.clone();
                let mut else_state = state.clone();
                for cond in conditions {
                    self.check_condition(cond, &mut then_state);
                    // Also check condition expressions on pre-branch state
                    if let HirCondition::Expr(e) = cond {
                        self.check_expr(e, &mut else_state);
                    }
                }
                self.check_block(then_branch, &mut then_state);
                if let Some(eb) = else_branch {
                    self.check_expr(eb, &mut else_state);
                    if eb.ty.is_never() {
                        else_state.reachable = false;
                    }
                }
                *state = self.join(&then_state, &else_state);
            }
            HirExprKind::Match { subject, arms } => {
                self.check_expr(subject, state);
                if arms.is_empty() {
                    if subject.ty.is_never() {
                        state.reachable = false;
                    }
                    return;
                }
                let mut joined: Option<FlowState> = None;
                for arm in arms {
                    let mut arm_state = state.clone();
                    self.mark_pattern_init(&arm.pattern, InitState::Init, &mut arm_state);
                    if let Some(g) = &arm.guard {
                        self.check_expr(g, &mut arm_state);
                    }
                    self.check_expr(&arm.body, &mut arm_state);
                    if arm.body.ty.is_never() {
                        arm_state.reachable = false;
                    }
                    joined = Some(match joined {
                        None => arm_state,
                        Some(prev) => self.join(&prev, &arm_state),
                    });
                }
                if let Some(j) = joined {
                    *state = j;
                }
            }
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::Constant(_)
            | HirExprKind::ModuleLet(_)
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => {}
        }
    }

    fn check_local_read(&mut self, loc: LocalId, span: Span, state: &FlowState) {
        if let Some(st) = state.locals.get(&loc)
            && !st.is_definitely_init()
        {
            let name = self
                .local_names
                .get(&loc)
                .cloned()
                .unwrap_or_else(|| format!("{loc}"));
            self.bag.emit(
                Diagnostic::error(format!("variable `{name}` used before being initialized"))
                    .with_code("E0327")
                    .with_primary_label(
                        span,
                        format!("`{name}` may not be initialized on all paths"),
                    ),
            );
        }
    }

    fn is_self_expr(&self, expr: &HirExpr) -> bool {
        matches!(expr.kind, HirExprKind::Local(loc) if Some(loc) == self.self_local)
    }

    fn first_uninit_self_field(&self, state: &FlowState) -> Option<String> {
        for (idx, st) in state.self_fields.iter().enumerate() {
            if !st.is_definitely_init() {
                return Some(
                    self.init_fields
                        .get(idx)
                        .map(|f| f.name.clone())
                        .unwrap_or_else(|| format!("field#{idx}")),
                );
            }
        }
        None
    }

    fn check_all_self_fields_init(&mut self, state: &FlowState, span: Span) {
        let mut missing = Vec::new();
        let mut reported_set = HashSet::new();
        for (idx, st) in state.self_fields.iter().enumerate() {
            if !st.is_definitely_init()
                && let Some(f) = self.init_fields.get(idx)
                && reported_set.insert(idx)
            {
                missing.push(f.name.clone());
            }
        }
        if !missing.is_empty() {
            let owner_name = self
                .func
                .owner_ty
                .as_ref()
                .map(|t| self.ctx.display_ty(t))
                .unwrap_or_else(|| "Self".to_string());
            self.bag.emit(
                Diagnostic::error(format!(
                    "initializer of `{owner_name}` returns without initializing stored field(s): {}",
                    missing.join(", ")
                ))
                .with_code("E0328")
                .with_primary_label(
                    span,
                    format!(
                        "missing initialization for `{}` on all paths",
                        missing.join("`, `")
                    ),
                ),
            );
        }
    }
}

fn block_contains_break(blk: &HirBlock) -> bool {
    struct BreakFinder {
        found: bool,
    }

    impl Visitor<'_> for BreakFinder {
        fn statement(&mut self, stmt: &HirStmt) {
            self.found |= matches!(stmt.kind, HirStmtKind::Break);
        }

        fn loop_body(&mut self, _body: &HirBlock) -> bool {
            false
        }

        fn expression(&mut self, expr: &HirExpr) -> bool {
            !self.found && !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }

    let mut finder = BreakFinder { found: false };
    visit_block(blk, &mut finder);
    finder.found
}
