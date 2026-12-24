//! Flow-sensitive ownership and call-site transfer checks.
//!
//! A binding owns a set of possible identities, including those reached via
//! aggregates, weak references, mutable fields and captured environments.
//! Availability belongs to a *binding*, not an allocation. Reading a child
//! result can establish a new owner of the same object without ever making
//! an old name usable again. Sites and parameter indices form a finite domain
//! for loops, recursion and conditional aliases.

#[cfg(any(kani, test))]
mod forwarding;
mod references;
mod retire;
mod rust_calls;
mod scope_loans;
mod single_use;
mod stores;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{AssignOp, BinaryOp};
use references::References;
use retire::Retirements;
use scope_loans::ScopeLoan;
use serde::{Deserialize, Serialize};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, CaptureMode, FuncKind, HirAssignTarget, HirBlock, HirCondition, HirExpr,
    HirExprKind, HirFunction, HirLocal, HirModule, HirPattern, HirPatternKind, HirStmt,
    HirStmtKind, MaxInvocations, Vis,
};
use crate::ids::{ClosureId, DefId, LocalId, ModuleId, WellKnown};
use crate::isolation::StoredFields;
use crate::traits::is_ty_send;
use crate::ty::Ty;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    Input(LocalId),
    /// A same-task closure reads future assignments through this cell.
    /// Keep it distinct from any object previously held by the variable.
    MutableCell(LocalId),
    /// The same consuming callback can be reached through more than one
    /// storage path. A projection or forwarding helper cannot reset its use.
    OneShot(ClosureId),
    /// A stored method or closure may read an updated callback through a
    /// shared field or cell and invoke it twice in just one outer call.
    RepeatCalls(u32, u32),
    Site(u32, u32),
    ActorState,
    /// A scoped input can only be used before its owner finishes.
    Borrow(BorrowKind, LocalId),
    /// Stream element Send alone cannot certify the recipe's captured
    /// environment. Track private captures through factories and aliases.
    LocalCapture(u32, u32),
    LocalRecipe(u32, u32),
    Global,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BorrowKind {
    Supervisor,
    Traversal,
}

impl Origin {
    fn parameter(id: LocalId, ty: &Ty) -> Self {
        if ty.is_scope() {
            Self::Borrow(BorrowKind::Supervisor, id)
        } else {
            Self::Input(id)
        }
    }
}

type Roots = BTreeSet<Origin>;
type Origins = BTreeMap<LocalId, Roots>;

fn fresh(span: Span) -> Origin {
    Origin::Site(span.start.raw(), span.end.raw())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
    values: Origins,
    /// Definite aliases of the current actor. Reachability alone is not
    /// enough: a value containing self could also hold another actor.
    turn_names: BTreeSet<LocalId>,
    moved: BTreeMap<LocalId, Span>,
    invoked: BTreeMap<ClosureId, Span>,
    /// Calls through input aliases on this path, including the implicit receiver.
    input_calls: BTreeMap<Origin, MaxInvocations>,
    /// Aliases retained by an actor, a callback, or an opaque callee.
    retained: BTreeMap<Origin, Span>,
    /// A callee saved a value in a known owner. Both may move together,
    /// but moving the value alone would leave the owner behind.
    held_by: BTreeMap<(Origin, Origin), Span>,
    /// An existing owner, distinct from the returned wrapper, now holds
    /// the value. Returning a new closure over local state alone is legal.
    published: BTreeMap<Origin, Span>,
    /// Ordinary cross-task loans end at a guaranteed join.
    borrowed: Origins,
    /// The scope supplied to `spawn` owns the loan. Inside a nested
    /// `withScope` the caller can still name the outer supervisor.
    spawned: Origins,
    /// Pending exit actions and previously evaluated call arguments.
    cleanup: BTreeSet<LocalId>,
    arguments: Roots,
    ended: bool,
}

impl State {
    fn join(mut self, other: Self) -> Self {
        if self.ended {
            return other;
        }
        if other.ended {
            return self;
        }
        self.turn_names.retain(|id| other.turn_names.contains(id));
        merge_origins(&mut self.values, other.values);
        merge_origins(&mut self.borrowed, other.borrowed);
        merge_origins(&mut self.spawned, other.spawned);
        for (local, span) in other.moved {
            self.moved.entry(local).or_insert(span);
        }
        for (root, span) in other.retained {
            self.retained.entry(root).or_insert(span);
        }
        for (closure, span) in other.invoked {
            self.invoked.entry(closure).or_insert(span);
        }
        for (local, calls) in other.input_calls {
            self.input_calls
                .entry(local)
                .and_modify(|n| *n = n.branch_max(calls))
                .or_insert(calls);
        }
        self.published.extend(other.published);
        self.held_by.extend(other.held_by);
        self.arguments.extend(other.arguments);
        self.cleanup.extend(other.cleanup);
        self
    }

    fn bind(&mut self, local: LocalId, roots: Roots) {
        self.turn_names.remove(&local);
        self.moved.remove(&local);
        self.values.insert(local, roots);
    }

    fn roots(&self, local: LocalId) -> Roots {
        self.values.get(&local).cloned().unwrap_or_default()
    }

    fn retain(&mut self, roots: &Roots, span: Span) {
        for &r in roots {
            self.retained.entry(r).or_insert(span);
        }
    }

    fn connect(&mut self, owners: &Roots, stored: &Roots) {
        if owners.is_empty() || stored.is_empty() {
            return;
        }
        for roots in self
            .values
            .values_mut()
            .chain(self.borrowed.values_mut())
            .chain(self.spawned.values_mut())
            .chain([&mut self.arguments])
        {
            if !roots.is_disjoint(owners) {
                roots.extend(stored);
            }
        }
    }
}

fn merge_origins(into: &mut Origins, from: Origins) {
    for (local, roots) in from {
        into.entry(local).or_default().extend(roots);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct InputEffect {
    // A declaration records its ownership requirement on the parameter.
    // Source spans in the defining package do not identify client files.
    #[serde(skip)]
    required: Option<Span>,
    returned: bool,
    retained: bool,
    published: bool,
    /// A write through another parameter attaches this input to that
    /// particular owner. A call can resolve the owner to a fresh local.
    #[serde(default)]
    stored_in: BTreeSet<stores::Owner>,
    crosses_task: bool,
    #[serde(default)]
    invocations: MaxInvocations,
}

/// A new move obligation schedules the callers for another pass. Keep the
/// first witness for diagnostics, even if a later pass finds an earlier
/// source location. Changing the witness alone must never trigger a pass.
#[cfg_attr(kani, kani::modifies(first))]
#[cfg_attr(kani, kani::ensures(|grew: &bool| forwarding::valid(old(*first), incoming, *first, *grew)))]
fn merge_requirement(first: &mut Option<Span>, incoming: Option<Span>) -> bool {
    if first.is_some() {
        return false;
    }
    *first = incoming;
    incoming.is_some()
}

fn merge_set<T: Copy + Ord>(old: &mut BTreeSet<T>, new: &BTreeSet<T>) -> bool {
    if new.is_empty() {
        return false;
    }
    let before = old.len();
    old.extend(new);
    old.len() != before
}

fn merge_flag(old: &mut bool, new: bool) -> bool {
    let grew = !*old && new;
    *old |= new;
    grew
}

fn merge_bound(old: &mut MaxInvocations, new: MaxInvocations) -> bool {
    let bound = old.branch_max(new);
    let grew = *old != bound;
    *old = bound;
    grew
}

impl InputEffect {
    /// Join each fact in place without cloning the owner set to detect growth.
    fn merge(&mut self, new: &Self) -> bool {
        let mut changed = merge_requirement(&mut self.required, new.required);
        changed |= merge_set(&mut self.stored_in, &new.stored_in);
        changed |= merge_flag(&mut self.returned, new.returned);
        changed |= merge_flag(&mut self.retained, new.retained);
        changed |= merge_flag(&mut self.published, new.published);
        changed |= merge_flag(&mut self.crosses_task, new.crosses_task);
        changed |= merge_bound(&mut self.invocations, new.invocations);
        changed
    }

    fn may_retain(&self) -> bool {
        self.retained || !self.stored_in.is_empty()
    }
}

/// Ownership facts exported with an inferred function signature. A call
/// can save the receiver, return an alias, publish an argument or expose
/// shared state without declaring any closure or explicit ownership type.
/// Imported calls must apply exactly the same effects as local bodies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipSummary {
    params: Vec<InputEffect>,
    #[serde(default)]
    scope_loans: BTreeSet<ScopeLoan>,
    #[serde(default)]
    receiver_stored_in: BTreeSet<stores::Owner>,
    #[serde(default)]
    result_stored_in: BTreeSet<stores::Owner>,
    returns_receiver: bool,
    retains_receiver: bool,
    receiver_crosses_task: bool,
    /// An ordinary method may invoke a callback in a stored field. Its caller
    /// must account for those calls even when no callback argument is visible.
    #[serde(default)]
    receiver_invocations: MaxInvocations,
    /// A result can have owners unrelated to the arguments, e.g. a global
    /// handle or a reference copied out of an actor's private storage.
    shared_result: bool,
    published_result: bool,
    local_recipe: bool,
    private_capture: bool,
}

impl OwnershipSummary {
    fn empty(params: usize) -> Self {
        Self {
            params: vec![
                InputEffect {
                    invocations: MaxInvocations::Zero,
                    ..InputEffect::default()
                };
                params
            ],
            receiver_invocations: MaxInvocations::Zero,
            ..Self::default()
        }
    }

    /// An externally supplied signature can omit the body and its effects.
    /// The receiver, arguments and result could then share retained storage.
    /// Calls may still borrow them, but no later exclusive handoff may rely
    /// on a missing proof that the call left no other references.
    pub(crate) fn unknown_external(params: usize) -> Self {
        Self {
            params: vec![
                InputEffect {
                    returned: true,
                    retained: true,
                    ..InputEffect::default()
                };
                params
            ],
            returns_receiver: true,
            retains_receiver: true,
            shared_result: true,
            ..Self::default()
        }
    }

    fn requires_move(params: &[InputEffect]) -> bool {
        params.iter().any(|p| p.required.is_some())
    }

    fn merge_params(params: &mut [InputEffect], incoming: &[InputEffect]) -> bool {
        let mut changed = false;
        for (input, new) in params.iter_mut().zip(incoming) {
            changed |= input.merge(new);
        }
        changed
    }

    fn merge(&mut self, more: &Self) -> bool {
        let mut changed = merge_set(&mut self.scope_loans, &more.scope_loans);
        changed |= merge_set(&mut self.receiver_stored_in, &more.receiver_stored_in);
        changed |= merge_set(&mut self.result_stored_in, &more.result_stored_in);
        changed |= merge_bound(&mut self.receiver_invocations, more.receiver_invocations);
        changed |= Self::merge_params(&mut self.params, &more.params);
        changed |= merge_flag(&mut self.returns_receiver, more.returns_receiver);
        changed |= merge_flag(&mut self.retains_receiver, more.retains_receiver);
        changed |= merge_flag(&mut self.receiver_crosses_task, more.receiver_crosses_task);
        changed |= merge_flag(&mut self.shared_result, more.shared_result);
        changed |= merge_flag(&mut self.published_result, more.published_result);
        changed |= merge_flag(&mut self.local_recipe, more.local_recipe);
        changed |= merge_flag(&mut self.private_capture, more.private_capture);
        changed
    }
}

type Summaries = HashMap<DefId, OwnershipSummary>;

/// Dispatch through a generic bound or an existential can execute any
/// witness for this declaration. Union witness effects in the same fixed
/// point as ordinary calls, including calls back into a forwarding helper.
fn trait_witnesses(ctx: &SemaContext, summaries: &mut Summaries) -> Vec<(DefId, DefId)> {
    let mut edges = Vec::new();
    let mut complete = HashMap::new();
    for conformance in &ctx.conformances {
        let Some(tr) = ctx.traits.get(&conformance.trait_def) else {
            continue;
        };
        for &requirement in &tr.methods {
            if WellKnown::from_def_id(requirement).is_some() {
                continue;
            }
            let Some(req) = ctx.funcs.get(&requirement) else {
                continue;
            };
            let method = conformance
                .method_impls
                .get(&req.callable_key)
                .and_then(|id| ctx.funcs.get(id))
                .filter(|m| m.is_static == req.is_static && summaries.contains_key(&m.def_id));
            if tr.vis == Vis::Private {
                *complete.entry(requirement).or_insert(true) &= method.is_some_and(|m| m.has_body);
            }
            if let Some(m) = method
                && m.def_id != requirement
            {
                edges.push((requirement, m.def_id));
            }
        }
    }
    // Private traits cannot gain implementations from client modules. Start
    // known requirements at the same bottom as their selected bodies. A
    // temporary "unknown" would permanently mark callers as retaining aliases.
    // No conformance, an open trait, or a missing body keeps the fallback.
    for (id, known) in complete {
        if known && let Some(req) = ctx.funcs.get(&id) {
            summaries
                .entry(id)
                .or_insert_with(|| OwnershipSummary::empty(req.params.len()));
        }
    }
    edges
}

/// Reverse edges come from actual summary reads. This includes getters, stored
/// function references and missing trait witnesses as well as ordinary calls.
type Readers = HashMap<DefId, BTreeSet<usize>>;

enum Pass<'a> {
    Infer {
        caller: usize,
        readers: &'a mut Readers,
    },
    Diagnose(&'a mut DiagnosticBag, &'a mut Retirements),
}

/// Preserve the source-order sweep and the separate witness phase. When two
/// paths require a move, `merge` keeps the first source span it sees. A reader
/// after the writer therefore runs this round, an earlier reader next round.
/// Keeping old edges is conservative when a later pass takes a different path.
fn infer_summaries(
    ctx: &SemaContext,
    references: &References,
    bodies: &[(&HirFunction, WhereEnv)],
    summaries: &mut Summaries,
) {
    summaries.extend(
        bodies
            .iter()
            .map(|(f, _)| (f.def_id, OwnershipSummary::empty(f.params.len()))),
    );
    let witnesses = trait_witnesses(ctx, summaries);
    let mut readers = Readers::new();
    let mut pending: BTreeSet<_> = (0..bodies.len()).collect();
    loop {
        let mut next = BTreeSet::new();
        let mut changed = false;
        while let Some(caller) = pending.pop_first() {
            let (func, env) = &bodies[caller];
            let pass = Pass::Infer {
                caller,
                readers: &mut readers,
            };
            let effects = analyze(ctx, references, func, env, summaries, pass);
            if let Some(old) = summaries.get_mut(&func.def_id)
                && old.merge(&effects)
            {
                changed = true;
                for &reader in readers.get(&func.def_id).into_iter().flatten() {
                    if reader > caller {
                        pending.insert(reader);
                    } else {
                        next.insert(reader);
                    }
                }
            }
        }
        for &(requirement, method) in &witnesses {
            let Some(implementation) = summaries.get(&method).cloned() else {
                continue;
            };
            // The first resolved witness can replace an unknown call even if
            // its effects are empty. Revisit those readers on the next sweep.
            let missing = !summaries.contains_key(&requirement);
            let requirement_summary = summaries
                .entry(requirement)
                .or_insert_with(|| OwnershipSummary::empty(implementation.params.len()));
            let grew = requirement_summary.merge(&implementation);
            changed |= grew;
            if missing || grew {
                next.extend(readers.get(&requirement).into_iter().flatten().copied());
            }
        }
        if !changed {
            break;
        }
        pending = next;
    }
}

/// Compute ownership effects before diagnosing calls, independent of source
/// order and module boundaries. Every update adds facts to a finite lattice.
pub fn check_region_isolation(
    ctx: &mut SemaContext,
    modules: &mut BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // Actor state crosses tasks with the actor, even if constructed from
    // defaults. No task-bound resource can be hidden inside that state.
    for actor in ctx.classes.values().filter(|c| c.is_actor) {
        let env = WhereEnv::build(ctx, &actor.generics, &[], actor.span, bag);
        for field in &actor.fields {
            if !can_transfer(ctx, &env, &field.ty) {
                bag.emit(
                    Diagnostic::error(format!("actor field `{}` cannot change tasks", field.name))
                        .with_code("E0418")
                        .with_primary_label(
                            field.span,
                            "actor state cannot contain a task-local resource",
                        ),
                );
            }
        }
    }
    // Keep getters after *all* ordinary bodies, even across modules. An
    // earlier alias can change which move site becomes a caller's witness.
    let bodies: Vec<_> = modules
        .values()
        .flat_map(HirModule::functions_and_methods)
        .chain(modules.values().flat_map(HirModule::getters))
        .filter(|f| f.body.is_some())
        .map(|f| (f, WhereEnv::for_function(ctx, f)))
        .collect();
    let mut summaries = std::mem::take(&mut ctx.ownership_summaries);
    let references = References::new(ctx);
    infer_summaries(ctx, &references, &bodies, &mut summaries);
    // Diagnose all bodies exactly once, in declaration order, after convergence.
    let mut retirements = HashMap::new();
    for (func, env) in &bodies {
        let mut sites = Retirements::default();
        analyze(
            ctx,
            &references,
            func,
            env,
            &summaries,
            Pass::Diagnose(bag, &mut sites),
        );
        if !sites.is_empty() {
            retirements.insert(func.def_id, sites);
        }
    }
    for module in modules.values_mut() {
        for f in module.callables_mut() {
            if let Some(sites) = retirements.remove(&f.def_id) {
                sites.apply(f);
            }
            let Some(effects) = summaries.get(&f.def_id) else {
                continue;
            };
            let actor_boundary = !f.is_static
                && f.kind != FuncKind::Init
                && f.owner_ty.as_ref().is_some_and(|ty| ctx.is_actor(ty));
            let env = actor_boundary.then(|| WhereEnv::for_function(ctx, f));
            for (i, (p, effect)) in f.params.iter_mut().zip(&effects.params).enumerate() {
                if let Some(summary) = ctx
                    .callback_summaries
                    .get_mut(&f.def_id)
                    .and_then(|v| v.get_mut(i))
                {
                    summary.returns_reference = effect.returned;
                    summary.retains_reference = effect.may_retain();
                }
                let actor_input = env
                    .as_ref()
                    .is_some_and(|env| p.ty.is_noncopyable() || !is_ty_send(ctx, &p.ty, env));
                if let Some(span) = effect.required.or_else(|| actor_input.then_some(p.span)) {
                    p.move_origin = Some(span);
                    p.is_sending = true;
                    if let Some(l) = f.locals.get_mut(p.local_id.index()) {
                        l.is_sending = true;
                    }
                    if let Some(arg) = ctx
                        .funcs
                        .get_mut(&f.def_id)
                        .and_then(|sig| sig.params.get_mut(i))
                    {
                        arg.is_sending = true;
                    }
                    if matches!(f.kind, FuncKind::TraitImplMethod | FuncKind::TraitDefault) {
                        bag.emit(
                            Diagnostic::error(
                                "a trait method cannot require ownership of a borrowed parameter",
                            )
                            .with_code("E0417")
                            .with_primary_label(
                                span,
                                "this move would be hidden by the trait signature",
                            )
                            .with_secondary_label(p.span, "callers can supply a borrowed argument"),
                        );
                    }
                }
            }
        }
    }
    // Persist the alias and lifetime facts, with no dependency on source
    // positions. `HirParam::is_sending` carries required transfers in .meta.
    for summary in summaries.values_mut() {
        for param in &mut summary.params {
            param.required = None;
        }
    }
    ctx.ownership_summaries = summaries;
}

#[derive(Default)]
struct LoopFlow {
    body: Option<Span>,
    breaks: Option<State>,
    continues: Option<State>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CallbackUse {
    #[default]
    Stored,
    Immediate,
    Spawn,
    WithCursor,
    WithResponseBody,
    CursorFactory,
}

struct Checker<'a> {
    ctx: &'a SemaContext,
    references: &'a References,
    func: &'a HirFunction,
    env: &'a WhereEnv,
    summaries: &'a Summaries,
    effects: OwnershipSummary,
    pass: Pass<'a>,
    reported: HashSet<(Span, &'static str)>,
    child: Option<LocalId>,
    shared_classes: Roots,
    in_closure: bool,
    /// An early return ends the closure, while execution in its caller
    /// continues. Preserve writes and moves from every such exit.
    closure_returns: Option<State>,
    turn: bool,
    /// The permitted lifetime of the immediately evaluated closure literal.
    callback: CallbackUse,
    /// Resolve indirect helper usage only for functions that actually
    /// pass a consuming closure through a function value.
    callback_targets: Option<crate::closures::CallTargets>,
    /// Immutable tuple and array elements with a known source binding.
    callback_slots: HashMap<LocalId, std::rc::Rc<[LocalId]>>,
    /// Aliases of the elements supplied to a collection callback. Consumed
    /// by that literal only, before checking any nested expression.
    element_inputs: Roots,
    /// Only the toolchain stream factory may return the cursor it opens on
    /// this scope. Runtime ownership ends with that very traversal.
    factory_scope: Option<LocalId>,
    /// Captured raw storage can only be borrowed by the closure body.
    borrowed_captures: BTreeSet<LocalId>,
    /// These locals, or any of their reachable fields, can survive the
    /// traversal. A borrowed cursor cannot be stored through such an alias.
    outer_captures: BTreeSet<LocalId>,
    loops: Vec<LoopFlow>,
}

fn analyze(
    ctx: &SemaContext,
    references: &References,
    func: &HirFunction,
    env: &WhereEnv,
    summaries: &Summaries,
    pass: Pass<'_>,
) -> OwnershipSummary {
    let mut state = State::default();
    let mut checker = Checker {
        ctx,
        references,
        func,
        env,
        summaries,
        pass,
        effects: OwnershipSummary::empty(func.params.len()),
        reported: HashSet::new(),
        child: None,
        shared_classes: Roots::new(),
        in_closure: false,
        closure_returns: None,
        turn: func.owner_ty.as_ref().is_some_and(|ty| ctx.is_actor(ty))
            && (!func.is_static || func.kind == FuncKind::Init),
        loops: vec![],
        callback: CallbackUse::Stored,
        callback_targets: None,
        callback_slots: HashMap::new(),
        element_inputs: Roots::new(),
        factory_scope: None,
        borrowed_captures: BTreeSet::new(),
        outer_captures: BTreeSet::new(),
    };
    for local in &func.locals {
        if local.is_param || local.is_self {
            let origin = Origin::parameter(local.id, &local.ty);
            checker.note_shared_class(&local.ty, origin);
            state.bind(local.id, references.roots(&local.ty, origin));
            if local.is_self && checker.turn {
                state.turn_names.insert(local.id);
            }
        }
    }
    if let Some(body) = &func.body {
        let roots = checker.block(body, &mut state);
        if let Some(tail) = &body.tail_expr
            && !state.ended
        {
            checker.owned_storage(tail, &roots, &state, true);
            checker.returned(&roots, &state, tail.span);
        }
    }
    checker.effects
}

fn target_def(target: &CallTarget) -> Option<DefId> {
    match target {
        CallTarget::Direct { def_id, .. }
        | CallTarget::TraitConformance {
            method_def: def_id, ..
        }
        | CallTarget::GenericTrait {
            method_def: def_id, ..
        }
        | CallTarget::ExistentialWitness {
            method_def: def_id, ..
        } => Some(*def_id),
        _ => None,
    }
}

impl<'a> Checker<'a> {
    /// Record absence as well as presence. A trait requirement may acquire
    /// its first implementation summary after checking the caller.
    fn summary(&mut self, def: DefId) -> Option<&'a OwnershipSummary> {
        if let Pass::Infer { caller, readers } = &mut self.pass {
            readers.entry(def).or_default().insert(*caller);
        }
        self.summaries.get(&def)
    }

    fn emit(&mut self, span: Span, code: &'static str, diagnostic: Diagnostic) {
        if let Pass::Diagnose(bag, _) = &mut self.pass
            && self.reported.insert((span, code))
        {
            bag.emit(diagnostic.with_code(code));
        }
    }

    fn send(&self, ty: &Ty) -> bool {
        is_ty_send(self.ctx, ty, self.env)
    }

    fn identity(&self, ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::Class { .. } | Ty::Param { .. } | Ty::SelfTy | Ty::AssocProj { .. }
        ) || ty.is_noncopyable()
            || !self.send(ty)
    }

    fn local(&self, id: LocalId) -> Option<&HirLocal> {
        self.func.locals.get(id.index())
    }
    fn name(&self, id: LocalId) -> String {
        self.local(id)
            .map(|l| l.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// An owned result or fresh storage can initialize a binding. Returning
    /// a whole owned local is the sole implicit transfer out of a binding.
    fn owned_storage(&mut self, value: &HirExpr, roots: &Roots, state: &State, returning: bool) {
        if !value.ty.is_noncopyable() {
            return;
        }
        if returning
            && let HirExprKind::Local(id) = value.kind
            && self.local(id).is_some_and(|l| !l.is_param)
            && !self.borrowed_captures.contains(&id)
        {
            self.check_loans(id, value.span, state);
            return;
        }
        if self.fresh_argument(value, roots, state)
            && !matches!(
                value.kind,
                HirExprKind::FieldAccess { .. }
                    | HirExprKind::ComputedPropAccess { .. }
                    | HirExprKind::FuncRef { .. }
            )
        {
            return;
        }
        let operation = if returning {
            "return borrowed storage"
        } else {
            "copy storage"
        };
        let mut diagnostic = Diagnostic::error(format!(
            "cannot {operation} of noncopyable type `{}`",
            self.ctx.display_ty(&value.ty)
        ))
        .with_primary_label(value.span, "this storage already has an owner")
        .with_help("borrow it in a call, read a snapshot or return a reference to its owner");
        if let HirExprKind::Local(id) = value.kind
            && let Some(l) = self.local(id)
        {
            diagnostic = diagnostic.with_secondary_label(l.span, "the binding was introduced here");
        }
        self.emit(value.span, "E0442", diagnostic);
    }

    fn check_loans(&mut self, id: LocalId, span: Span, state: &State) {
        let all = state.roots(id);
        let roots = self
            .local(id)
            .map_or_else(|| all.clone(), |l| self.owner_region(&l.ty, &all));
        let name = self.name(id);
        if let Some((&scope, _)) = state.spawned.iter().find(|(_, r)| !roots.is_disjoint(r)) {
            self.emit(
                span,
                "E0412",
                Diagnostic::error(format!(
                    "cannot move or replace `{name}` while a scoped child may still be using it"
                ))
                .with_primary_label(
                    span,
                    format!("wait for scope `{}` to drain", self.name(scope)),
                ),
            );
        }
        if let Some((&borrower, _)) = state.borrowed.iter().find(|(_, r)| !r.is_disjoint(&roots)) {
            self.emit(
                span,
                "E0412",
                Diagnostic::error(format!(
                    "cannot move or replace `{name}` while child `{}` may still be using it",
                    self.name(borrower)
                ))
                .with_primary_label(span, "wait for the child before transferring ownership"),
            );
        }
    }

    fn check_read(&mut self, local: LocalId, span: Span, state: &mut State) {
        if let Some(&moved_at) = state.moved.get(&local) {
            let name = self.name(local);
            self.emit(
                span,
                "E0410",
                Diagnostic::error(format!(
                    "cannot use `{name}` after its region was transferred"
                ))
                .with_primary_label(span, format!("use of `{name}` after exclusive transfer"))
                .with_secondary_label(moved_at, "ownership transferred here"),
            );
        }
        state.borrowed.remove(&local);
    }

    fn effect(&mut self, local: LocalId) -> Option<&mut InputEffect> {
        let index = self.func.params.iter().position(|p| p.local_id == local)?;
        self.effects.params.get_mut(index)
    }

    fn check_task_boundary(&mut self, roots: &Roots, span: Span) {
        for &root in roots {
            match root {
                Origin::Input(id) => {
                    if let Some(effect) = self.effect(id) { effect.crosses_task = true; }
                    else if self.local(id).is_some_and(|l| l.is_self) { self.effects.receiver_crosses_task = true; }
                }
                Origin::LocalRecipe(..) => self.emit(span, "E0445", Diagnostic::error(
                    "a stream with a task-local source or callback cannot be shared across tasks"
                ).with_primary_label(span, "this stage may run the captured cursor on another task")
                 .with_help("consume it in this task, or capture a shareable snapshot before starting concurrent work")),
                _ => {}
            }
        }
    }

    /// A generic function can make a stream from its argument, or from a field
    /// of it, and run that on another task. Its body cannot tell whether the
    /// source allows that, so check the actual source at the call.
    fn check_generic_source(&mut self, declared: Option<&Ty>, actual: &Ty, span: Span) {
        let Some(chosen) =
            declared.and_then(|ty| crate::traits::match_conformance_head(ty, actual))
        else {
            return;
        };
        let iterable = WellKnown::Iterable.def_id();
        if chosen.values().any(|ty| {
            crate::traits::satisfies_trait(self.ctx, ty, iterable, self.env)
                && self.concrete_private(ty)
        }) {
            self.emit(
                span,
                "E0445",
                Diagnostic::error(
                    "a source that belongs to one task cannot be read on another task",
                )
                .with_primary_label(
                    span,
                    "the called function reads this source on another task",
                )
                .with_help("pass a source whose type is `Send`, such as an array of the items"),
            );
        }
    }

    fn concrete_private(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Param { .. } | Ty::SelfTy | Ty::Fn { .. } => false,
            Ty::AssocProj { base, .. }
                if matches!(base.as_ref(), Ty::Param { .. } | Ty::SelfTy) =>
            {
                false
            }
            Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id() => false,
            _ => !self.send(ty),
        }
    }

    fn check_scope_escape(&mut self, roots: &Roots, span: Span) {
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Supervisor, id) => self.local(*id).map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                "E0420",
                Diagnostic::error(
                    "`Scope` cannot escape its enclosing `withScope` or be stored in a field",
                )
                .with_primary_label(span, "this value keeps a reference to the supervisor")
                .with_secondary_label(origin, "scope borrowed here")
                .with_help("finish the work inside the scope and return its result"),
            );
        }
    }

    fn check_borrow_escape(&mut self, roots: &Roots, span: Span) {
        self.check_scope_escape(roots, span);
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Traversal, id) => self
                .local(*id)
                .filter(|l| is_response_body(self.ctx, &l.ty))
                .map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                "E0444",
                Diagnostic::error("a borrowed HTTP body cannot escape its callback")
                    .with_primary_label(span, "the body is closed when the callback ends")
                    .with_secondary_label(origin, "body reader borrowed here")
                    .with_help("read inside the block and return the bytes or a computed result"),
            );
            return;
        }
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Traversal, id) => self.local(*id).map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                "E0444",
                Diagnostic::error("a borrowed cursor cannot escape its traversal")
                    .with_primary_label(span, "the producer may stop when this traversal ends")
                    .with_secondary_label(origin, "cursor or traversal scope borrowed here")
                    .with_help(
                        "read and return an item, or use the cursor inside the owning scope",
                    ),
            );
        }
    }

    fn record_closure_exit(&mut self, state: &State) {
        if self.in_closure && !state.ended {
            self.closure_returns = Some(match self.closure_returns.take() {
                Some(previous) => previous.join(state.clone()),
                None => state.clone(),
            });
        }
    }

    fn returned(&mut self, roots: &Roots, state: &State, span: Span) {
        self.check_callback_escape(roots, span);
        let factory = !self.in_closure
            && self.func.trait_def == Some(WellKnown::Iterable.def_id())
            && self.func.name == "cursor";
        if factory {
            self.check_scope_escape(roots, span);
            // A factory transfers the open cursor to its caller. It must not
            // also save a reference in its source, e.g. in a cache field.
            if let Some(&at) = roots.iter().find_map(|r| state.published.get(r)) {
                self.emit(
                    span,
                    "E0444",
                    Diagnostic::error("an iterable cannot retain the cursor it opens")
                        .with_primary_label(span, "the cursor could outlive its traversal scope")
                        .with_secondary_label(at, "stored in independently reachable state here"),
                );
            }
        } else {
            self.check_borrow_escape(roots, span);
        }
        if self.in_closure {
            return;
        }
        let owners = self.owner_region(&self.func.ret_ty, roots);
        if owners.iter().any(|r| state.published.contains_key(r)) {
            self.effects.published_result = true;
            self.record_result_stores(&owners, state);
        }
        self.effects.local_recipe |= roots.iter().any(|r| matches!(r, Origin::LocalRecipe(..)));
        self.effects.private_capture |= roots.iter().any(|r| matches!(r, Origin::LocalCapture(..)));
        for &r in roots {
            if let Origin::Input(local) = r {
                if let Some(effect) = self.effect(local) {
                    effect.returned = true;
                } else if self.local(local).is_some_and(|l| l.is_self) {
                    self.effects.returns_receiver = true;
                }
            }
            if matches!(r, Origin::ActorState | Origin::Global)
                || (owners.contains(&r) && state.retained.contains_key(&r))
            {
                self.effects.shared_result = true;
            }
        }
    }

    fn retain(&mut self, roots: &Roots, span: Span, state: &mut State) {
        self.check_borrow_escape(roots, span);
        state.retain(roots, span);
        for &r in roots {
            if let Origin::Input(local) = r {
                if let Some(effect) = self.effect(local) {
                    effect.retained = true;
                } else if self.local(local).is_some_and(|l| l.is_self) {
                    self.effects.retains_receiver = true;
                }
            }
        }
    }

    fn publish(&mut self, roots: &Roots, span: Span, state: &mut State) {
        // A helper that returns its callback may also install it in a
        // different owner. Only the returned alias stays visible here.
        self.check_callback_escape(roots, span);
        self.retain(roots, span, state);
        for &root in roots {
            state.published.entry(root).or_insert(span);
            if let Origin::Input(id) = root
                && let Some(effect) = self.effect(id)
            {
                effect.published = true;
            }
        }
    }

    fn connect(&mut self, owners: &Roots, stored: &Roots, span: Span, state: &mut State) {
        // A previously escaped container can expose later field writes.
        if owners.iter().any(|r| state.published.contains_key(r)) {
            self.publish(stored, span, state);
        } else if owners.iter().any(|r| state.retained.contains_key(r)) {
            self.retain(stored, span, state);
        }
        state.connect(owners, stored);
    }

    fn assign_cell(&mut self, id: LocalId, value: &Roots, span: Span, state: &mut State) {
        if !value.is_empty() && self.local(id).is_some_and(|l| l.is_var) {
            self.connect(&Roots::from([Origin::MutableCell(id)]), value, span, state);
        }
    }

    /// Record exactly the bindings rejected by the ownership checker. A
    /// loop can reach one transfer with different aliases on successive
    /// iterations. ARC will check which slots are still initialized.
    fn invalidate_aliases(
        &mut self,
        id: LocalId,
        span: Span,
        roots: &Roots,
        capture: Option<ClosureId>,
        state: &mut State,
    ) {
        let mut aliases = match &mut self.pass {
            Pass::Infer { .. } => None,
            Pass::Diagnose(_, sites) => Some(match capture {
                Some(closure) => sites.captures.entry((closure, id)).or_default(),
                None => sites.moves.entry((span, id)).or_default(),
            }),
        };
        for (&alias, other) in &state.values {
            if !roots.is_disjoint(other) {
                state.moved.entry(alias).or_insert(span);
                if alias != id
                    && let Some(locals) = &mut aliases
                {
                    locals.insert(alias);
                }
            }
        }
    }

    fn transfer(&mut self, id: LocalId, span: Span, state: &mut State) -> Roots {
        self.check_read(id, span, state);
        let all = state.roots(id);
        let Some(local) = self.local(id) else {
            return all;
        };
        let roots = self.owner_region(&local.ty, &all);
        let name = local.name.clone();
        let exclusive = self.identity(&local.ty);
        if local.ty.is_scope() {
            self.emit(
                span,
                "E0420",
                Diagnostic::error("a live `Scope` cannot be moved")
                    .with_primary_label(span, "the scope belongs to its supervising task"),
            );
        }
        if state.cleanup.contains(&id)
            || (exclusive
                && state
                    .cleanup
                    .iter()
                    .any(|cap| !state.roots(*cap).is_disjoint(&roots)))
        {
            self.emit(
                span,
                "E0413",
                Diagnostic::error(format!(
                    "cannot move `{name}` while an enclosing `onExit:` action still needs it"
                ))
                .with_primary_label(span, "still required for cleanup"),
            );
        }
        if exclusive {
            if !roots.is_disjoint(&state.arguments) {
                self.overlap(span, false);
            }
            for &root in &roots {
                let attached = match root {
                    Origin::Input(input) => {
                        if let Some(effect) = self.effect(input) {
                            merge_requirement(&mut effect.required, Some(span));
                            false
                        } else {
                            true
                        }
                    }
                    Origin::ActorState
                    | Origin::Global
                    | Origin::Borrow(..)
                    | Origin::MutableCell(_) => true,
                    Origin::Site(..)
                    | Origin::OneShot(_)
                    | Origin::RepeatCalls(..)
                    | Origin::LocalRecipe(..)
                    | Origin::LocalCapture(..) => false,
                };
                if attached {
                    self.emit(span, "E0412", Diagnostic::error(format!(
                        "cannot move `{name}`: its region is attached to a receiver, callback parameter or external owner"
                    )).with_primary_label(span, "exclusive ownership cannot be established"));
                }
                if let Some(&retained_at) = state.retained.get(&root) {
                    self.emit(
                        span,
                        "E0412",
                        Diagnostic::error(format!(
                            "cannot move `{name}` while another owner may retain an alias"
                        ))
                        .with_primary_label(span, "exclusive ownership is required")
                        .with_secondary_label(retained_at, "an alias may have escaped here"),
                    );
                }
            }
            if let Some((_, &at)) = state
                .held_by
                .iter()
                .find(|((child, owner), _)| roots.contains(child) && !roots.contains(owner))
            {
                self.emit(
                    span,
                    "E0412",
                    Diagnostic::error(format!(
                        "cannot move `{name}` while another owner holds an alias"
                    ))
                    .with_primary_label(span, "move the enclosing owner instead")
                    .with_secondary_label(at, "stored in another object here"),
                );
            }
            self.check_loans(id, span, state);
            self.invalidate_aliases(id, span, &roots, None, state);
        }
        state.moved.insert(id, span);
        if let Some(child) = self.child
            && all.len() != roots.len()
        {
            let shared = all.difference(&roots).copied().collect();
            self.check_task_boundary(&shared, span);
            state.borrowed.entry(child).or_default().extend(&shared);
        }
        all
    }

    fn overlap(&mut self, span: Span, both: bool) {
        let msg = if both {
            "overlapping arguments cannot transfer the same region twice in one call"
        } else {
            "overlapping arguments cannot access an alias of a region being transferred in the same call"
        };
        self.emit(
            span,
            "E0411",
            Diagnostic::error(msg).with_primary_label(span, "aliases a moved argument or receiver"),
        );
    }

    fn bind_pattern(&self, pattern: &HirPattern, roots: &Roots, state: &mut State) {
        let mut bound = Vec::new();
        pattern.for_each_binding(&mut |id| bound.push(id));
        for id in bound {
            let value = if self
                .local(id)
                .is_some_and(|l| self.references.carries(&l.ty))
            {
                roots.clone()
            } else {
                Roots::new()
            };
            state.bind(id, value);
        }
    }

    fn block(&mut self, block: &HirBlock, state: &mut State) -> Roots {
        for stmt in &block.stmts {
            if state.ended {
                break;
            }
            self.stmt(stmt, state);
        }
        let result = if !state.ended
            && let Some(expr) = &block.tail_expr
        {
            self.expr(expr, state)
        } else {
            Roots::new()
        };
        // Implicit drain at the end of this lexical block releases outstanding loans.
        for stmt in &block.stmts {
            if let HirStmtKind::ParLet { local, .. } = stmt.kind {
                state.borrowed.remove(&local);
            }
        }
        result
    }

    fn stmt(&mut self, stmt: &HirStmt, state: &mut State) {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                let roots = init
                    .as_ref()
                    .map(|e| self.expr(e, state))
                    .unwrap_or_default();
                if let Some(e) = init {
                    self.owned_storage(e, &roots, state, false);
                }
                self.bind_pattern(pattern, &roots, state);
                if let HirPatternKind::Binding(id) = pattern.kind
                    && let Some(value) = init
                    && single_use::contains_callback(&roots)
                {
                    self.note_callback_slots(id, value);
                }
                if let HirPatternKind::Binding(id) = pattern.kind
                    && let Some(HirExpr {
                        kind: HirExprKind::Local(from),
                        ..
                    }) = init
                    && state.turn_names.contains(from)
                {
                    state.turn_names.insert(id);
                }
            }
            HirStmtKind::ParLet { local, init, .. } => {
                let old = self.child.replace(*local);
                let turn = std::mem::replace(&mut self.turn, false);
                let roots = self.expr(init, state);
                self.turn = turn;
                self.child = old;
                self.owned_storage(init, &roots, state, false);
                self.check_destination(&init.ty, init.span, "child result");
                self.check_task_boundary(&roots, init.span);
                state.bind(*local, roots);
            }
            HirStmtKind::Assign { target, op, value } => {
                let owning_field = self.func.kind == FuncKind::Init
                    && matches!(target,
                    HirAssignTarget::Field { receiver, is_class_field: true, .. }
                    if matches!(receiver.kind, HirExprKind::Local(id) if self.local(id).is_some_and(|l| l.is_self)));
                let roots = if value.ty.is_noncopyable()
                    && owning_field
                    && let HirExprKind::Local(id) = value.kind
                    && self.local(id).is_some_and(|l| l.is_param)
                {
                    // The initializer takes ownership of the argument at its
                    // call site. First storage in its fixed field consumes it.
                    self.transfer(id, value.span, state)
                } else {
                    let roots = self.expr(value, state);
                    if !matches!(target, HirAssignTarget::Wildcard) {
                        self.owned_storage(value, &roots, state, false);
                    }
                    roots
                };
                let same_actor = matches!(value.kind, HirExprKind::Local(id)
                    if state.turn_names.contains(&id));
                self.assign(target, *op, &roots, stmt.span, state);
                if same_actor && let HirAssignTarget::Local(id) = target {
                    state.turn_names.insert(*id);
                }
            }
            HirStmtKind::Return(value) => {
                if let Some(e) = value {
                    let roots = self.expr(e, state);
                    self.owned_storage(e, &roots, state, true);
                    self.returned(&roots, state, e.span);
                }
                self.record_closure_exit(state);
                state.ended = true;
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let mut failure = self.conditions(conditions, state);
                self.block(else_body, &mut failure);
                *state = std::mem::take(state).join(failure);
            }
            HirStmtKind::While { conditions, body } => {
                // The conditions run again on each turn too.
                self.loop_body(body, conditions, None, stmt.span, state);
            }
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                let source = self.expr(iterable, state);
                self.loop_body(body, &[], Some((pattern, source)), body.span, state);
            }
            HirStmtKind::Break | HirStmtKind::Continue => {
                if let Some(active) = self.loops.last_mut() {
                    let exits = if matches!(stmt.kind, HirStmtKind::Break) {
                        &mut active.breaks
                    } else {
                        &mut active.continues
                    };
                    *exits = Some(match exits.take() {
                        Some(prev) => prev.join(state.clone()),
                        None => state.clone(),
                    });
                }
                state.ended = true;
            }
            HirStmtKind::Expr(e) => {
                self.expr(e, state);
            }
        }
    }

    fn loop_body(
        &mut self,
        body: &HirBlock,
        conditions: &[HirCondition],
        element: Option<(&HirPattern, Roots)>,
        turn: Span,
        state: &mut State,
    ) {
        let mut entry = state.clone();
        loop {
            let mut iteration = entry.clone();
            let mut exit = self.conditions(conditions, &mut iteration);
            if let Some((pattern, source)) = &element {
                self.bind_pattern(pattern, source, &mut iteration);
                // The iterator still owns its elements on the next iteration.
                iteration.retain(source, pattern.span);
            }
            self.loops.push(LoopFlow {
                body: Some(body.span),
                ..LoopFlow::default()
            });
            self.block(body, &mut iteration);
            let flow = self.loops.pop().unwrap_or_default();
            if let Some(continues) = flow.continues {
                iteration = iteration.join(continues);
            }
            if let Some(breaks) = flow.breaks {
                exit = exit.join(breaks);
            }
            self.end_turn(turn, &mut iteration);
            let next = entry.clone().join(iteration);
            if next == entry {
                *state = exit;
                break;
            }
            entry = next;
        }
    }

    fn assign(
        &mut self,
        target: &HirAssignTarget,
        op: AssignOp,
        roots: &Roots,
        span: Span,
        state: &mut State,
    ) {
        match target {
            HirAssignTarget::Local(id) => {
                if self.outer_captures.contains(id) {
                    self.check_borrow_escape(roots, span);
                }
                if self.local(*id).is_some_and(|l| l.ty.is_noncopyable()) {
                    self.check_loans(*id, span, state);
                    if state.cleanup.contains(id) || !state.roots(*id).is_disjoint(&state.arguments)
                    {
                        self.emit(
                            span,
                            "E0413",
                            Diagnostic::error("cannot replace borrowed storage")
                                .with_primary_label(
                                    span,
                                    "the previous value is still in use by this call or cleanup",
                                ),
                        );
                    }
                }
                let mut value = roots.clone();
                if op != AssignOp::Assign {
                    self.check_read(*id, span, state);
                    value.extend(state.roots(*id));
                }
                if state.moved.contains_key(id)
                    && let Pass::Diagnose(_, sites) = &mut self.pass
                {
                    let spans = sites.rebindings.entry(*id).or_default();
                    if !spans.contains(&span) {
                        spans.push(span);
                    }
                }
                self.assign_cell(*id, &value, span, state);
                state.bind(*id, value);
            }
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                let owners = self.expr(receiver, state);
                if self
                    .outer_captures
                    .iter()
                    .any(|id| !owners.is_disjoint(&state.roots(*id)))
                {
                    self.check_borrow_escape(roots, span);
                }
                if let HirAssignTarget::Index { index, .. } = target {
                    self.expr(index, state);
                } else {
                    self.check_scope_escape(roots, span);
                }
                self.check_actor_field(receiver, span);
                if let HirAssignTarget::Field { field_index, .. } = target
                    && single_use::contains_callback(&owners)
                {
                    self.replace_callback_field(receiver, *field_index, roots, state);
                }
                if self.func.kind == FuncKind::Init
                    && matches!(receiver.kind, HirExprKind::Local(id)
                    if self.local(id).is_some_and(|l| l.is_self))
                {
                    self.connect(&owners, roots, span, state);
                } else if self.ctx.is_actor(&receiver.ty) || owners.contains(&Origin::ActorState) {
                    self.publish(roots, span, state);
                } else {
                    let owners = self.owner_region(&receiver.ty, &owners);
                    self.store_field(&owners, roots, span, state);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.assign(part, op, roots, span, state);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }

    /// Evaluate each condition once. Failure can branch at any comma.
    fn conditions(&mut self, conditions: &[HirCondition], state: &mut State) -> State {
        let mut failure: Option<State> = None;
        for cond in conditions {
            let expr = match cond {
                HirCondition::Expr(e)
                | HirCondition::Let { value: e, .. }
                | HirCondition::Case { value: e, .. } => e,
            };
            let roots = self.expr(expr, state);
            failure = Some(match failure {
                Some(previous) => previous.join(state.clone()),
                None => state.clone(),
            });
            match cond {
                HirCondition::Let { local, .. } => state.bind(*local, roots),
                HirCondition::Case { pattern, .. } => self.bind_pattern(pattern, &roots, state),
                HirCondition::Expr(_) => {}
            }
        }
        failure.unwrap_or_else(|| state.clone())
    }

    fn expr(&mut self, expr: &HirExpr, state: &mut State) -> Roots {
        let callback = std::mem::take(&mut self.callback);
        let element_inputs = std::mem::take(&mut self.element_inputs);
        if let Some(payload) = crate::noncopyable::noncopyable_payload(&expr.ty)
            && !matches!(expr.kind, HirExprKind::Local(_) | HirExprKind::ModuleLet(_))
        {
            self.emit(
                expr.span,
                "E0440",
                crate::noncopyable::storage_error(
                    self.ctx,
                    payload,
                    expr.span,
                    "an aggregate value",
                ),
            );
        }
        let mut roots = match &expr.kind {
            HirExprKind::Move { local, marker, .. } => {
                if self.child.is_some() {
                    self.check_destination(&expr.ty, expr.span, "child argument");
                }
                self.transfer(*local, *marker, state)
            }
            HirExprKind::Local(local) => {
                self.check_read(*local, expr.span, state);
                let mut roots = state.roots(*local);
                let cell = Origin::MutableCell(*local);
                // An empty callback can have no allocation identity. Count
                // reads through its variable only when a wrapper captures it.
                if roots.is_empty()
                    && state.input_calls.contains_key(&cell)
                    && single_use::holds_callback(self.ctx, &expr.ty, &mut StoredFields::default())
                {
                    roots.insert(cell);
                }
                if let Some(child) = self.child {
                    self.check_task_boundary(&roots, expr.span);
                    state.borrowed.entry(child).or_default().extend(&roots);
                }
                roots
            }
            HirExprKind::ModuleLet(_) => self.references.roots(&expr.ty, Origin::Global),
            HirExprKind::FuncRef {
                def_id, receiver, ..
            } => {
                if receiver
                    .as_ref()
                    .is_some_and(|receiver| receiver.ty.is_noncopyable())
                    && callback != CallbackUse::Immediate
                {
                    self.emit(
                        expr.span,
                        "E0443",
                        Diagnostic::error("a stored method cannot retain a noncopyable receiver")
                            .with_primary_label(
                                expr.span,
                                "borrow the storage inside the call instead",
                            ),
                    );
                }
                if response_body_callback(self.ctx, *def_id).is_some() {
                    self.emit(
                        expr.span,
                        "E0444",
                        Diagnostic::error("a method value cannot hide a borrowed HTTP body")
                            .with_primary_label(
                                expr.span,
                                "call the response method directly so the callback can be checked",
                            ),
                    );
                }
                let summary = self.summary(*def_id);
                if self.requires_ownership(*def_id, summary) {
                    self.emit(
                        expr.span,
                        "E0417",
                        Diagnostic::error(format!(
                            "function value `{}` would hide a required `move`",
                            self.ctx.def_name(*def_id)
                        ))
                        .with_primary_label(
                            expr.span,
                            "ordinary callback types accept borrowed arguments",
                        ),
                    );
                }
                let mut rec = receiver
                    .as_ref()
                    .map(|r| self.expr(r, state))
                    .unwrap_or_default();
                if summary.is_some_and(|s| s.retains_receiver || !s.receiver_stored_in.is_empty()) {
                    self.retain(&rec, expr.span, state);
                }
                // A bound method can run its receiver's callback more than
                // once in a single invocation. Ordinary calls through the
                // resulting function value still count individually.
                if receiver.is_some()
                    && single_use::receiver_limit(summary, Some(*def_id)) == MaxInvocations::Many
                {
                    self.pass_callback(&rec, expr.span, MaxInvocations::Many, state);
                    single_use::mark_repeated(&mut rec, expr.span);
                }
                rec
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => self.call(
                expr,
                callee.as_deref(),
                receiver.as_deref(),
                target,
                args,
                state,
            ),
            HirExprKind::Closure {
                id: closure_id,
                params,
                captures,
                body,
                escapes,
                crosses_task,
                ..
            } => {
                let mut roots = Roots::new();
                let saved_captures = self.borrowed_captures.clone();
                let saved_outer = self.outer_captures.clone();
                let lends = matches!(
                    callback,
                    CallbackUse::WithCursor | CallbackUse::WithResponseBody
                ) || params.iter().any(|p| p.ty.is_scope());
                if lends {
                    self.outer_captures.extend(captures.iter().map(|c| c.local));
                }
                for cap in captures {
                    self.check_read(cap.local, cap.span, state);
                    let captured = state.roots(cap.local);
                    if *crosses_task {
                        self.check_task_boundary(&captured, cap.span);
                    }
                    if cap.is_mutated
                        || self.local(cap.local).is_some_and(|l| l.is_var)
                        || self.concrete_private(&cap.ty)
                    {
                        roots.insert(Origin::LocalCapture(
                            cap.span.start.raw(),
                            cap.span.end.raw(),
                        ));
                    }
                    if cap.mode == CaptureMode::SharedMutableBox && self.references.carries(&cap.ty)
                    {
                        roots.insert(Origin::MutableCell(cap.local));
                    }
                    roots.extend(captured);
                    if cap.ty.is_noncopyable() {
                        if !cap.is_consumed {
                            self.borrowed_captures.insert(cap.local);
                        }
                        if callback == CallbackUse::Stored
                            || (callback != CallbackUse::Spawn && *escapes)
                        {
                            self.emit(
                                cap.span,
                                "E0443",
                                Diagnostic::error(format!(
                                    "a stored or escaping closure cannot capture noncopyable `{}`",
                                    cap.name
                                ))
                                .with_primary_label(cap.span, "this borrow could outlive its owner")
                                .with_help("capture a shareable owner reference or a snapshot"),
                            );
                        }
                    }
                    if *crosses_task && cap.is_consumed {
                        self.check_destination(&cap.ty, cap.span, "child capture");
                    }
                }
                let immediate = matches!(
                    callback,
                    CallbackUse::Immediate
                        | CallbackUse::WithCursor
                        | CallbackUse::WithResponseBody
                ) && !*escapes
                    && !*crosses_task;
                let outer_turn = self.turn;
                self.turn &= immediate;
                let outer_closure = std::mem::replace(&mut self.in_closure, true);
                let outer_returns = self.closure_returns.take();
                let child = self.child.take();
                let mut inner = state.clone();
                if !immediate {
                    single_use::track_captured_calls(&roots, &mut inner);
                }
                // A later invocation can observe a different value in a
                // captured var, even in a nonescaping synchronous callback.
                for cap in captures {
                    if cap.is_mutated {
                        inner.turn_names.remove(&cap.local);
                        state.turn_names.remove(&cap.local);
                    }
                }
                for param in params {
                    let root = if callback == CallbackUse::WithCursor
                        || (callback == CallbackUse::WithResponseBody
                            && is_response_body(self.ctx, &param.ty))
                    {
                        Origin::Borrow(BorrowKind::Traversal, param.local_id)
                    } else {
                        Origin::parameter(param.local_id, &param.ty)
                    };
                    let mut supplied = self.references.roots(&param.ty, root);
                    if !supplied.is_empty() {
                        supplied.extend(&element_inputs);
                    }
                    inner.bind(param.local_id, supplied);
                }
                let saved_factory = self.factory_scope.take();
                if callback == CallbackUse::CursorFactory {
                    self.factory_scope = params
                        .first()
                        .filter(|p| p.ty.is_scope())
                        .map(|p| p.local_id);
                }
                let output = self.block(body, &mut inner);
                self.factory_scope = saved_factory;
                if let Some(tail) = &body.tail_expr
                    && !inner.ended
                {
                    self.owned_storage(tail, &output, &inner, true);
                    self.check_callback_escape(&output, tail.span);
                    if lends || *escapes {
                        self.check_borrow_escape(&output, tail.span);
                    }
                }
                self.borrowed_captures = saved_captures;
                self.outer_captures = saved_outer;
                self.child = child;
                self.in_closure = outer_closure;
                if let Some(early_exit) = self.closure_returns.take() {
                    inner = inner.join(early_exit);
                }
                self.closure_returns = outer_returns;
                self.turn = outer_turn;
                if !immediate && single_use::repeats_captured_call(&roots, &inner) {
                    single_use::mark_repeated(&mut roots, expr.span);
                }
                // A closure can mutate a field or collection through a
                // captured let. Its aliases need the new edges as well.
                for (id, value) in &mut state.values {
                    if let Some(after) = inner.values.get(id) {
                        value.extend(after);
                    }
                }
                // A move in a one-shot closure consumes its outer environment
                // when the closure is formed, even if no invocation occurs.
                for cap in captures {
                    if let Some(span) = inner
                        .moved
                        .get(&cap.local)
                        .copied()
                        .or_else(|| cap.is_consumed.then_some(cap.span))
                    {
                        if matches!(self.pass, Pass::Diagnose(..))
                            && roots.insert(Origin::OneShot(*closure_id))
                        {
                            self.begin_callback(*closure_id, state);
                        }
                        if self.identity(&cap.ty) {
                            let region = self.owner_region(&cap.ty, &state.roots(cap.local));
                            self.invalidate_aliases(
                                cap.local,
                                span,
                                &region,
                                Some(*closure_id),
                                state,
                            );
                        } else if !cap.is_consumed
                            && let Pass::Diagnose(_, sites) = &mut self.pass
                        {
                            // A shareable aggregate may itself hold a moved
                            // class. Evacuate just this invalidated capture.
                            sites.captures.entry((*closure_id, cap.local)).or_default();
                        }
                        state.moved.insert(cap.local, span);
                    }
                    if cap.is_mutated {
                        let written = inner.roots(cap.local);
                        self.assign_cell(cap.local, &written, cap.span, state);
                        state.values.entry(cap.local).or_default().extend(written);
                    }
                }
                state.retained.extend(inner.retained);
                state.published.extend(inner.published);
                state.held_by.extend(inner.held_by);
                merge_origins(&mut state.spawned, inner.spawned);
                if callback != CallbackUse::Spawn && *escapes {
                    self.retain(&roots, expr.span, state);
                }
                if let Some(child) = child {
                    state.borrowed.entry(child).or_default().extend(&roots);
                }
                roots
            }
            HirExprKind::FieldAccess { receiver, .. } => {
                let mut roots = self.expr(receiver, state);
                self.check_actor_field(receiver, expr.span);
                if self.ctx.is_actor(&receiver.ty) {
                    roots = self.references.roots(&expr.ty, Origin::ActorState);
                }
                roots
            }
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                let rec = self.expr(receiver, state);
                let mut result = self.references.roots(&expr.ty, fresh(expr.span));
                let summary = self.summary(*prop_def);
                self.pass_callback(
                    &rec,
                    expr.span,
                    single_use::receiver_limit(summary, Some(*prop_def)),
                    state,
                );
                if summary.is_some_and(|s| s.retains_receiver) {
                    self.retain(&rec, expr.span, state);
                }
                if summary.is_none_or(|e| e.returns_receiver) {
                    result.extend(rec);
                }
                if self.ctx.is_actor(&receiver.ty) || summary.is_some_and(|s| s.shared_result) {
                    state.retain(&result, expr.span);
                }
                result
            }
            HirExprKind::Propagate(inner) => {
                let roots = self.expr(inner, state);
                self.record_closure_exit(state);
                if let Ty::Result { err, .. } = &inner.ty
                    && self.references.carries(err)
                {
                    self.returned(&roots, state, expr.span);
                }
                roots
            }
            HirExprKind::TupleIndex { receiver, index } => {
                let mut roots = self.expr(receiver, state);
                self.project_callback(receiver, *index as usize, &mut roots, state);
                roots
            }
            HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::ConvertFunction(receiver)
            | HirExprKind::Expect { expr: receiver, .. } => self.expr(receiver, state),
            HirExprKind::BoxExistential { inner, .. } => {
                if inner.ty.is_noncopyable() {
                    self.emit(
                        inner.span,
                        "E0440",
                        crate::noncopyable::storage_error(
                            self.ctx,
                            &inner.ty,
                            inner.span,
                            "a trait value",
                        ),
                    );
                }
                self.expr(inner, state)
            }
            HirExprKind::Binary { lhs, rhs, op } => {
                let mut roots = self.expr(lhs, state);
                if matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce) {
                    let mut taken = state.clone();
                    roots.extend(self.expr(rhs, &mut taken));
                    *state = std::mem::take(state).join(taken);
                } else {
                    roots.extend(self.expr(rhs, state));
                }
                roots
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let mut roots = self.expr(receiver, state);
                self.expr(index, state);
                if let HirExprKind::IntLit { value, .. } = index.kind
                    && let Ok(slot) = usize::try_from(value)
                {
                    self.project_callback(receiver, slot, &mut roots, state);
                }
                roots
            }
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                self.aggregate(elems.iter(), state)
            }
            HirExprKind::DictLit(pairs) => {
                self.aggregate(pairs.iter().flat_map(|(k, v)| [k, v]), state)
            }
            HirExprKind::InterpolatedString(parts) => {
                for p in parts {
                    for e in p.expressions() {
                        self.expr(e, state);
                    }
                }
                Roots::new()
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let mut failure = self.conditions(conditions, state);
                let mut roots = self.block(then_branch, state);
                if let Some(eb) = else_branch {
                    roots.extend(self.expr(eb, &mut failure));
                }
                *state = std::mem::take(state).join(failure);
                roots
            }
            HirExprKind::Match { subject, arms } => {
                let subject = self.expr(subject, state);
                let mut roots = Roots::new();
                let mut joined: Option<State> = None;
                for arm in arms {
                    let mut arm_state = state.clone();
                    self.bind_pattern(&arm.pattern, &subject, &mut arm_state);
                    if let Some(guard) = &arm.guard {
                        self.expr(guard, &mut arm_state);
                        *state = std::mem::take(state).join(arm_state.clone());
                    }
                    roots.extend(self.expr(&arm.body, &mut arm_state));
                    joined = Some(match joined {
                        None => arm_state,
                        Some(prev) => prev.join(arm_state),
                    });
                }
                if let Some(joined) = joined {
                    *state = joined;
                }
                roots
            }
            HirExprKind::Block(block) => self.block(block, state),
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => Roots::new(),
        };
        if expr.ty.is_never() {
            state.ended = true;
        }
        // A projection or generic helper can return unrelated data from an
        // aggregate carrying a loan. Keep only loans its result can still hold.
        if !self.references.carries(&expr.ty) {
            return Roots::new();
        }
        if single_use::contains_callback(&roots)
            && !single_use::holds_callback(self.ctx, &expr.ty, &mut StoredFields::default())
        {
            roots.retain(|r| !matches!(r, Origin::OneShot(_)));
        }
        if roots.iter().any(|r| matches!(r, Origin::Borrow(..))) {
            roots.retain(|r| match r {
                Origin::Borrow(kind, _) => may_hold_borrow(
                    self.ctx,
                    self.references,
                    self.env,
                    *kind,
                    &expr.ty,
                    &mut StoredFields::default(),
                ),
                _ => true,
            });
        }
        if matches!(
            expr.kind,
            HirExprKind::Tuple(_) | HirExprKind::ArrayLit(_) | HirExprKind::DictLit(_)
        ) {
            roots.insert(fresh(expr.span));
        }
        roots
    }

    fn check_actor_field(&mut self, receiver: &HirExpr, span: Span) {
        if !self.turn
            && self.ctx.is_actor(&receiver.ty)
            && matches!(receiver.kind, HirExprKind::Local(id) if self.local(id).is_some_and(|l| l.is_self))
        {
            self.emit(
                span,
                "E0415",
                Diagnostic::error("a child or callback cannot inherit an actor's current turn")
                    .with_primary_label(span, "stored field is isolated to the actor")
                    .with_help(
                        "read a snapshot in the method or call an actor method through its handle",
                    ),
            );
        }
    }

    fn aggregate<'b>(
        &mut self,
        elems: impl Iterator<Item = &'b HirExpr>,
        state: &mut State,
    ) -> Roots {
        let mut roots = Roots::new();
        let saved = state.arguments.clone();
        for e in elems {
            let value = self.expr(e, state);
            state.arguments.extend(&value);
            roots.extend(value);
        }
        state.arguments = saved;
        roots
    }

    fn requires_ownership(&self, def: DefId, summary: Option<&OwnershipSummary>) -> bool {
        summary.is_some_and(|s| OwnershipSummary::requires_move(&s.params))
            || self.ctx.funcs.get(&def).is_some_and(|sig| {
                sig.params.iter().any(|p| p.is_sending)
                    || (sig
                        .owner_ty
                        .as_ref()
                        .is_some_and(|ty| self.ctx.is_actor(ty))
                        && !sig.is_static
                        && sig
                            .params
                            .iter()
                            .any(|p| !self.send(&p.ty) || p.ty.is_noncopyable()))
            })
    }

    fn call(
        &mut self,
        expr: &HirExpr,
        callee: Option<&HirExpr>,
        receiver: Option<&HirExpr>,
        target: &CallTarget,
        args: &[HirExpr],
        state: &mut State,
    ) -> Roots {
        // An immutable alias of a free function keeps its ownership
        // summary. A bound method also has a hidden receiver, and an
        // unknown callback may retain any argument.
        let def = target_def(target).or_else(|| {
            if !matches!(target, CallTarget::Indirect) {
                return None;
            }
            let body = self.func.body.as_ref()?;
            let targets = self.callback_targets.get_or_insert_with(|| {
                crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
            });
            let def = targets.resolve(self.ctx, target, callee, args).def?;
            let sig = self.ctx.funcs.get(&def)?;
            (sig.kind == FuncKind::Free
                && WellKnown::from_def_id(def).is_none()
                && sig.params.len() == args.len()
                && self.summaries.contains_key(&def))
            .then_some(def)
        });
        let sig = def.and_then(|d| self.ctx.funcs.get(&d));
        let summary = def.and_then(|d| self.summary(d));
        let imported = def.and_then(|d| self.ctx.callback_summaries.get(&d));
        let with_cursor = def == Some(WellKnown::IterableWithCursorMethod.def_id());
        let body_callback = def.and_then(|d| response_body_callback(self.ctx, d));
        let opens_cursor = matches!(target, CallTarget::GenericTrait { trait_def, .. }
                | CallTarget::TraitConformance { trait_def, .. } if *trait_def == WellKnown::Iterable.def_id())
            && !with_cursor;
        let cursor_next = def == Some(WellKnown::CursorNextMethod.def_id());
        let spawn = def == Some(WellKnown::ScopeSpawnMethod.def_id());
        let draining = match (def, args.first().map(|a| &a.kind)) {
            (Some(id), Some(HirExprKind::Closure { params, .. }))
                if id == WellKnown::WithScope.def_id() =>
            {
                params.first().map(|p| p.local_id)
            }
            _ => None,
        };
        if let Some(scope) = draining {
            state.spawned.entry(scope).or_default();
        }
        let saved_cleanup = state.cleanup.clone();
        let saved_arguments = state.arguments.clone();
        let scoped = def.is_some_and(|id| {
            id == WellKnown::Scoped.def_id() || id == WellKnown::ScopedAcquire.def_id()
        });
        if scoped && let Some(last) = args.last() {
            match &last.kind {
                HirExprKind::Closure { captures, .. } => {
                    state.cleanup.extend(captures.iter().map(|c| c.local))
                }
                HirExprKind::Local(id) => {
                    state.cleanup.insert(*id);
                }
                _ => {}
            }
        }
        self.note_shared_class(&expr.ty, fresh(expr.span));
        let mut result = self.references.roots(&expr.ty, fresh(expr.span));
        let captures = if let Some(c) = callee {
            self.callback = CallbackUse::Immediate;
            let captures = self.expr(c, state);
            let limit = self.bound_method_limit(&captures, c, target, args);
            self.pass_callback(&captures, expr.span, limit, state);
            state.arguments.extend(&captures);
            result.extend(&captures);
            captures
        } else {
            Roots::new()
        };
        let mut rust = rust_calls::RustCall::new(self.ctx, target);
        let rec = match (receiver, &mut rust) {
            (Some(r), Some(binding)) => binding.receiver(self, r, state),
            (Some(r), None) => self.expr(r, state),
            (None, _) => Roots::new(),
        };
        state.arguments.extend(&rec);
        let wk = def.and_then(WellKnown::from_def_id);
        let concurrent = wk.is_some_and(WellKnown::can_spawn);
        if concurrent || summary.is_some_and(|s| s.receiver_crosses_task) {
            self.check_task_boundary(&rec, expr.span);
        }
        if let Some(receiver) = receiver
            && summary.is_some_and(|s| s.receiver_crosses_task)
        {
            let owner = sig.and_then(|s| s.owner_ty.as_ref());
            self.check_generic_source(owner, &receiver.ty, receiver.span);
        }
        let missing_witness = summary.is_none()
            && wk.is_none()
            && matches!(
                target,
                CallTarget::GenericTrait { .. } | CallTarget::ExistentialWitness { .. }
            );
        if summary.is_some_and(|s| s.retains_receiver)
            || (missing_witness && args.iter().any(|arg| self.references.carries(&arg.ty)))
        {
            self.retain(&rec, expr.span, state);
        }
        let stream_result = expr.ty.nominal_def() == Some(WellKnown::Stream.def_id());
        let mut private_source = summary.is_some_and(|s| s.local_recipe);
        if summary.is_some_and(|s| s.private_capture) {
            result.insert(Origin::LocalCapture(
                expr.span.start.raw(),
                expr.span.end.raw(),
            ));
        }
        let aggregate = matches!(
            target,
            CallTarget::ClassInit { .. }
                | CallTarget::StructInit { .. }
                | CallTarget::StructCopy { .. }
                | CallTarget::EnumVariant { .. }
        ) || sig.is_some_and(|s| s.kind == FuncKind::Init);
        if receiver.is_some() && !aggregate {
            self.pass_callback(
                &rec,
                expr.span,
                single_use::receiver_limit(summary, def),
                state,
            );
        }
        let actor_init = aggregate && self.ctx.is_actor(&expr.ty);
        let actor_method = receiver.is_some_and(|r| match &r.ty {
            Ty::Optional(ty) => self.ctx.is_actor(ty),
            ty => self.ctx.is_actor(ty),
        });
        let same_turn = self.turn
            && actor_method
            && receiver.is_some_and(
                |r| matches!(r.kind, HirExprKind::Local(id) if state.turn_names.contains(&id)),
            );
        let actor = actor_init || (actor_method && !same_turn);
        if cursor_next || with_cursor {
            // An item may reach the source's elements, even when the cursor
            // itself is borrowed. Its traversal loan does not belong to the
            // item. The closure is checked separately for returning a loan.
            result.extend(
                rec.iter()
                    .filter(|r| !matches!(r, Origin::Borrow(BorrowKind::Traversal, _))),
            );
        } else if !actor
            && rust.is_none()
            && wk != Some(WellKnown::ScopeServeMethod)
            && summary.is_none_or(|s| s.returns_receiver)
        {
            result.extend(&rec);
        }
        let channel = def == Some(WellKnown::ChannelSendMethod.def_id());
        // A replacement returned by a lock body can keep a captured
        // reference in the protected state after this call returns.
        let protected_reference = |e: &HirExpr| {
            matches!(&e.ty, Ty::Opaque { def, args }
            if *def == WellKnown::Mutex.def_id() && args.first().is_some_and(|ty| self.references.carries(ty)))
        };
        let lock_write = match wk {
            Some(WellKnown::MutexUpdateMethod | WellKnown::MutexWithLockMethod) => {
                receiver.is_some_and(protected_reference)
            }
            Some(
                WellKnown::SyncWithLocks2
                | WellKnown::SyncWithLocks3
                | WellKnown::SyncWithLocks4
                | WellKnown::SyncWithLocks5
                | WellKnown::SyncWithLocks6
                | WellKnown::SyncWithLocks7
                | WellKnown::SyncWithLocks8
                | WellKnown::SyncWithLocks9
                | WellKnown::SyncWithLocks10,
            ) => args.iter().any(protected_reference),
            _ => false,
        };
        let mapping = sig.and_then(|s| {
            crate::closures::align_arg_param_indices(self.ctx, def, args, s.params.len())
        });
        // Intrinsic collection operations do not have a Finch body to
        // summarize. A callback can save an element (or the seed of a
        // reduction), even if the operation itself returns Void or Int.
        let elements = with_cursor
            || (wk.is_some()
                && receiver.is_some_and(|r| {
                    matches!(
                        &r.ty,
                        Ty::Array(_)
                            | Ty::Dict(..)
                            | Ty::Set(_)
                            | Ty::Result { .. }
                            | Ty::Optional(_)
                    ) || r.ty.nominal_def() == Some(WellKnown::Stream.def_id())
                }));
        let reduction = matches!(
            wk,
            Some(
                WellKnown::ArrayReduceMethod
                    | WellKnown::ArrayParReduceMethod
                    | WellKnown::StreamParReduceMethod
            )
        );
        let mut supplied = if elements { rec.clone() } else { Roots::new() };
        let mut consumed = Roots::new();
        let loans = summary
            .map(|s| &s.scope_loans)
            .filter(|loans| !loans.is_empty());
        let stores = summary.filter(|s| {
            !s.receiver_stored_in.is_empty()
                || !s.result_stored_in.is_empty()
                || s.params.iter().any(|p| !p.stored_in.is_empty())
        });
        let mut actuals = BTreeMap::new();
        for (index, arg) in args.iter().enumerate() {
            let i = mapping
                .as_ref()
                .and_then(|m| m.get(index))
                .copied()
                .unwrap_or(index);
            let effect = summary.and_then(|s| s.params.get(i));
            let param = sig.and_then(|s| s.params.get(i));
            let cb = imported.and_then(|s| s.get(i));
            let moved = matches!(arg.kind, HirExprKind::Move { .. });
            let with_body = body_callback == Some(i);
            if with_cursor || with_body {
                let loan = usize::from(with_body);
                self.callback = if with_cursor {
                    CallbackUse::WithCursor
                } else {
                    CallbackUse::WithResponseBody
                };
                let safe = match arg.kind {
                    HirExprKind::Closure { .. } => true,
                    HirExprKind::FuncRef { def_id, .. } => self
                        .summary(def_id)
                        .and_then(|s| s.params.get(loan))
                        .is_some_and(|p| !p.returned && !p.may_retain() && p.required.is_none()),
                    _ => false,
                };
                if !safe && with_body {
                    self.emit(arg.span, "E0444", Diagnostic::error("cannot prove this callback keeps the borrowed HTTP body inside the block")
                        .with_primary_label(arg.span, "the callback may return or retain its reader")
                        .with_help("use an inline callback that reads without saving the body"));
                } else if !safe {
                    self.emit(arg.span, "E0444", Diagnostic::error("cannot prove this callback keeps the borrowed cursor inside its traversal")
                        .with_primary_label(arg.span, "the callback may return or retain its argument")
                        .with_help("use an inline callback that reads an item without saving the cursor"));
                }
            } else if def == Some(WellKnown::StreamFromPull.def_id()) && i == 0 {
                self.callback = CallbackUse::CursorFactory;
            } else if spawn
                || (!aggregate
                    && matches!(arg.ty, Ty::Fn { .. })
                    && cb.is_some_and(|p| p.crosses_task)
                    && effect.is_some_and(|p| !p.may_retain() && !p.returned))
            {
                // A child callback can outlive the helper call without
                // escaping the scope. Infer retention separately from the
                // loan. A later pass can discover either relationship.
                self.callback = CallbackUse::Spawn;
            } else if cb.is_some_and(|p| !p.escapes) && !aggregate {
                self.callback = CallbackUse::Immediate;
            }
            if !supplied.is_empty()
                && let Ty::Fn { params, .. } = &arg.ty
                && params.iter().any(|ty| self.references.carries(ty))
            {
                match arg.kind {
                    HirExprKind::Closure { .. } => self.element_inputs.clone_from(&supplied),
                    HirExprKind::FuncRef { def_id, .. }
                        if self
                            .summary(def_id)
                            .is_some_and(|s| s.params.iter().all(|p| !p.may_retain())) => {}
                    // A stored callback or an opaque forwarding parameter
                    // may keep an element. Export that fact to its callers.
                    _ => self.retain(&supplied, arg.span, state),
                }
            }
            let roots = self.expr(arg, state);
            if !aggregate && single_use::tracks_callback(&roots, state) {
                let contract = if cb.is_none()
                    && matches!(target, CallTarget::Indirect)
                    && let Some(body) = &self.func.body
                {
                    let targets = self.callback_targets.get_or_insert_with(|| {
                        crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
                    });
                    Some(targets.resolve(self.ctx, target, callee, args))
                } else {
                    None
                };
                let usage = cb.or_else(|| contract.as_ref()?.argument(index, &arg.ty));
                let direct = single_use::limit(usage);
                // A bound method value can also invoke a callback through
                // a field of an explicit argument. Its receiver stays hidden
                // but its parameter use at this call remains known.
                let declaration = contract.and_then(|c| c.def);
                let through_fields = effect
                    .or_else(|| self.summary(declaration?)?.params.get(i))
                    .map(|p| p.invocations);
                let limit = single_use::argument_limit(direct, through_fields);
                self.pass_callback(&roots, arg.span, limit, state);
            } else if aggregate && let Some(effect) = effect {
                // Explicit initializers may use the input before storing it.
                self.pass_callback(&roots, arg.span, effect.invocations, state);
            }
            let position = index + usize::from(receiver.is_some());
            if let Some(binding) = &mut rust {
                binding.check_borrow(self, position, arg, &roots);
            }
            if reduction && !matches!(arg.ty, Ty::Fn { .. }) {
                supplied.extend(&roots);
            }
            if actor
                || channel
                || concurrent
                || effect.is_some_and(|e| e.crosses_task)
                || cb.is_some_and(|s| s.requires_shared_value())
            {
                self.check_task_boundary(&roots, arg.span);
            }
            if effect.is_some_and(|e| e.crosses_task && e.required.is_none()) {
                self.check_generic_source(param.map(|p| &p.ty), &arg.ty, arg.span);
            }
            if stream_result {
                private_source |= self.concrete_private(&arg.ty)
                    || roots
                        .iter()
                        .any(|r| matches!(r, Origin::LocalRecipe(..) | Origin::LocalCapture(..)));
            }
            let exclusive = moved && self.identity(&arg.ty);
            if !roots.is_disjoint(&consumed) {
                self.overlap(arg.span, exclusive);
            }
            if exclusive {
                consumed.extend(&roots);
            }
            // Calls evaluate arguments left-to-right.
            // Keep earlier argument identities live until the call is committed.
            if !moved {
                state.arguments.extend(&roots);
            }

            let noncopyable = arg.ty.is_noncopyable();
            let private = !self.send(&arg.ty) || noncopyable;
            let required = effect.and_then(|p| p.required);
            let needs_move = required.is_some()
                || rust
                    .as_ref()
                    .is_some_and(|binding| binding.consumes(position))
                || ((actor || channel) && private)
                || (noncopyable && matches!(target, CallTarget::ClassInit { .. }))
                || (!channel && !same_turn && param.is_some_and(|p| p.is_sending));
            if noncopyable && matches!(target, CallTarget::ExternalFfi { .. }) {
                self.emit(
                    arg.span,
                    "E0443",
                    Diagnostic::error("cannot send borrowed storage to a foreign function")
                        .with_primary_label(arg.span, "its lifetime cannot be verified"),
                );
            }
            if actor || channel {
                self.check_destination(&arg.ty, arg.span, "request argument");
            }
            if !moved && needs_move && !self.fresh_argument(arg, &roots, state) {
                let mut diag = Diagnostic::error(format!(
                    "passing `{}` here requires `move`",
                    self.ctx.display_ty(&arg.ty)
                ))
                .with_primary_label(arg.span, "pass ownership with `move` before the local name");
                if let Some(span) = required {
                    diag = diag.with_secondary_label(span, "the callee gives this input away here");
                } else if actor {
                    diag = diag
                        .with_note("private actor inputs must arrive under exclusive ownership");
                }
                self.emit(arg.span, "E0421", diag);
            }
            let unknown = summary.is_none()
                && rust.is_none()
                && !aggregate
                && def.is_none_or(|id| WellKnown::from_def_id(id).is_none());
            let returned = effect.map(|e| e.returned).unwrap_or_else(|| {
                cb.is_some_and(|c| c.returns_reference)
                    || unknown
                    || aggregate
                    || def.is_some_and(|id| WellKnown::from_def_id(id).is_some())
            });
            if opens_cursor
                && arg.ty.is_scope()
                && let HirExprKind::Local(id) = arg.kind
            {
                if self.factory_scope != Some(id) {
                    result.insert(Origin::Borrow(BorrowKind::Traversal, id));
                }
            } else if with_cursor || (!actor && (aggregate || returned)) {
                // withCursor can return a captured object independently of
                // the source. Only its cursor parameter is a fresh loan.
                result.extend(&roots);
            }
            let retained = wk == Some(WellKnown::Mutex)
                || (lock_write && matches!(arg.ty, Ty::Fn { .. }))
                || effect.is_some_and(|e| e.retained)
                || (cb.is_some_and(|c| c.retains_reference)
                    && effect.is_none_or(|e| e.stored_in.is_empty()))
                || missing_witness
                || (unknown && cb.is_none());
            // Every Scope parameter is borrowed. Its implementation cannot
            // retain the supervisor, even when invoked through a function
            // value. An opened cursor has a separate traversal loan.
            let borrows_scope =
                arg.ty.is_scope() && (opens_cursor || matches!(target, CallTarget::Indirect));
            if arg.ty.is_scope() && matches!(target, CallTarget::Indirect) {
                // A bound method can start work on this scope even though
                // its receiver is hidden in the function value.
                self.borrow_for_scope(&roots, &captures, arg.span, state);
            }
            if spawn {
                self.borrow_for_scope(&rec, &roots, arg.span, state);
            } else if actor || channel || effect.is_some_and(|e| e.published) {
                self.publish(&roots, arg.span, state);
            } else if !borrows_scope
                && (retained
                    || (effect.is_none() && cb.is_some_and(|c| c.escapes && c.crosses_task)))
            {
                // With an ownership summary, a task crossing alone says
                // nothing about retention after the last join.
                self.retain(&roots, arg.span, state);
            }
            // A field can outlive a traversal or response callback even
            // when its owner is a local in the surrounding function.
            if effect.is_some_and(|e| !e.stored_in.is_empty()) {
                self.check_borrow_escape(&roots, arg.span);
            }
            if loans.is_some() || stores.is_some() {
                actuals.entry(i).or_insert_with(Roots::new).extend(roots);
            }
        }
        if let Some(stores) = stores {
            self.forward_stores(stores, &rec, &mut actuals, &mut result, expr.span, state);
        }
        if let Some(loans) = loans {
            self.forward_scope_loans(loans, &actuals, &rec, expr.span, state);
        }
        if private_source {
            result.insert(Origin::LocalRecipe(
                expr.span.start.raw(),
                expr.span.end.raw(),
            ));
        }
        if summary.is_some_and(|s| s.shared_result || (aggregate && s.retains_receiver))
            || (actor_method && summary.is_none_or(|s| !s.returns_receiver))
        {
            state.retain(&result, expr.span);
        }
        if summary.is_some_and(|s| s.published_result) {
            // The individual input effects above describe exactly which
            // arguments were stored. Do not publish unrelated aliases in
            // the receiver or in another possible return path.
            state.published.insert(fresh(expr.span), expr.span);
        }
        if actor_method && summary.is_some_and(|s| s.returns_receiver) {
            result.extend(rec);
        }
        state.arguments = saved_arguments;
        state.cleanup = saved_cleanup;
        if let Some(scope) = draining {
            state.spawned.remove(&scope);
        }
        // A mutex owns its storage. The protected snapshot was passed by
        // value, so a borrow of the mutex cannot borrow that source binding.
        if expr.ty.is_noncopyable() {
            return Roots::from([fresh(expr.span)]);
        }
        result
    }

    fn fresh_argument(&self, arg: &HirExpr, roots: &Roots, state: &State) -> bool {
        // Returning raw storage is only legal for a proven new owner. Each
        // invocation produces a distinct object, even at one site in a loop.
        if arg.ty.is_noncopyable() {
            return crate::noncopyable::fresh_storage(arg);
        }
        !matches!(arg.kind, HirExprKind::Local(_) | HirExprKind::ModuleLet(_))
            && roots
                .iter()
                .all(|r| matches!(r, Origin::Site(..)) && !state.retained.contains_key(r))
            && state.values.values().all(|other| roots.is_disjoint(other))
    }

    fn check_destination(&mut self, ty: &Ty, span: Span, context: &str) {
        if !can_transfer(self.ctx, self.env, ty) {
            self.emit(
                span,
                "E0418",
                Diagnostic::error(format!(
                    "{context} `{}` cannot change tasks",
                    self.ctx.display_ty(ty)
                ))
                .with_primary_label(
                    span,
                    "cannot prove this value is safe to use and release on another task",
                )
                .with_help("send a snapshot or pass a shareable owner reference"),
            );
        }
    }
}

// Only the checked standard module can create the loan. A local method
// with the same spelling and a user-defined BodyReader has ordinary rules.
fn is_response_body(ctx: &SemaContext, ty: &Ty) -> bool {
    let Ty::Class { def, .. } = ty else {
        return false;
    };
    ctx.classes.get(def).is_some_and(|class| {
        class.name == "BodyReader"
            && ctx
                .modules
                .get(&class.module_id)
                .is_some_and(|m| m.trusted_toolchain.as_slice() == [ModuleId::STD_HTTP])
    })
}

// Every public entry point lends the reader as the callback's second
// argument. Client.withResponseBody takes a request before the callback,
// while ResponseStream.use already has the response. RouterBuilder.receive
// takes the route and its limits first.
fn response_body_callback(ctx: &SemaContext, def: DefId) -> Option<usize> {
    let sig = ctx.funcs.get(&def)?;
    let index = match sig.name.as_str() {
        "withResponseBody" => 1,
        "use" => 0,
        "receive" => 4,
        _ => return None,
    };
    let module = ctx.modules.get(&sig.module_id)?;
    if module.trusted_toolchain.as_slice() != [ModuleId::STD_HTTP] {
        return None;
    }
    let Ty::Fn { params, .. } = &sig.params.get(index)?.ty else {
        return None;
    };
    is_response_body(ctx, params.get(1)?).then_some(index)
}

fn may_hold_borrow(
    ctx: &SemaContext,
    references: &References,
    env: &WhereEnv,
    kind: BorrowKind,
    ty: &Ty,
    visiting: &mut StoredFields,
) -> bool {
    if !references.carries(ty) {
        return false;
    }
    if kind == BorrowKind::Supervisor && ty.is_scope() {
        return true;
    }
    if kind == BorrowKind::Traversal
        && (is_response_body(ctx, ty)
            || crate::traits::satisfies_trait(ctx, ty, WellKnown::Cursor.def_id(), env))
    {
        return true;
    }
    let holds =
        |ty: &Ty, path: &mut StoredFields| may_hold_borrow(ctx, references, env, kind, ty, path);
    match ty {
        Ty::Fn { .. } | Ty::Param { .. } | Ty::SelfTy | Ty::Existential { .. } => true,
        Ty::AssocProj {
            trait_def,
            assoc_name,
            ..
        } => *trait_def != WellKnown::Cursor.def_id() || assoc_name != "Item",
        Ty::Optional(t) | Ty::Set(t) | Ty::Array(t) => holds(t, visiting),
        Ty::Result { ok: k, err: v } | Ty::Dict(k, v) => holds(k, visiting) || holds(v, visiting),
        Ty::Tuple(fields) => fields.iter().any(|f| holds(&f.ty, visiting)),
        Ty::Class { .. } | Ty::Struct { .. } | Ty::Enum { .. } => visiting.any(ctx, ty, holds),
        // A lazy stream retains its source, even after mapping to a
        // different item type. Other opaque handles such as Service<State>
        // have no stored supervisor merely because State mentions Scope.
        Ty::Opaque { def, args } => match kind {
            BorrowKind::Supervisor => *def == WellKnown::Stream.def_id(),
            BorrowKind::Traversal => args.iter().any(|t| holds(t, visiting)),
        },
        _ => false,
    }
}

/// Moving permits an ordinary private object graph to change owners. The object
/// can still embed a task-affine resource, cursor, scope or unknown callback.
pub(crate) fn can_transfer(ctx: &SemaContext, env: &WhereEnv, ty: &Ty) -> bool {
    can_transfer_in(ctx, env, ty, &mut StoredFields::default())
}

fn can_transfer_in(
    ctx: &SemaContext,
    env: &WhereEnv,
    ty: &Ty,
    visiting: &mut StoredFields,
) -> bool {
    if is_ty_send(ctx, ty, env) {
        return true;
    }
    match ty {
        Ty::Class { def, args }
        | Ty::Struct { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            // Imported Rust types can allow an exclusive move even when a
            // mutable method prevents sharing aliases between tasks.
            if let Some(o) = ctx.opaques.get(def) {
                return o.facts.can_transfer
                    && args
                        .iter()
                        .all(|arg| can_transfer_in(ctx, env, arg, visiting));
            }
            if ctx.impls.values().any(|imp| {
                imp.trait_def == Some(WellKnown::Cursor.def_id())
                    && imp.target_nominal == Some(*def)
            }) {
                return false;
            }
            visiting.all(ctx, ty, |field, path| {
                can_transfer_in(ctx, env, field, path)
            })
        }
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => {
            can_transfer_in(ctx, env, inner, visiting)
        }
        Ty::Dict(k, v) | Ty::Result { ok: k, err: v } => {
            can_transfer_in(ctx, env, k, visiting) && can_transfer_in(ctx, env, v, visiting)
        }
        Ty::Tuple(fields) => fields
            .iter()
            .all(|f| can_transfer_in(ctx, env, &f.ty, visiting)),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
