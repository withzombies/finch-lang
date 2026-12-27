//! Flow-sensitive ownership and call-site transfer checks.
//!
//! A binding owns a set of possible identities, including those reached via
//! aggregates, weak references, mutable fields and captured environments.
//! Availability belongs to a *binding*, not an allocation. Reading a child
//! result can establish a new owner of the same object without ever making
//! an old name usable again. Sites and parameter indices form a finite domain
//! for loops, recursion and conditional aliases.

mod calls;
mod flow;
#[cfg(any(kani, test))]
mod forwarding;
mod references;
mod retire;
mod rust_calls;
mod scope_loans;
mod single_use;
mod stores;
mod summary;
mod transfer;

pub(crate) use single_use::holds_callback;
pub(crate) use summary::can_transfer;
pub use summary::check_region_isolation;
use summary::{
    carries_response_body, may_hold_borrow, response_body_loan_params, takes_response_body_callback,
};
#[cfg(test)]
use summary::{infer_summaries, trait_witnesses};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::AssignOp;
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
use crate::isolation::{StoredFields, deciding_args};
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

/// An input of a call. A method has a distinct receiver beside its
/// parameters. The slots survive serialization, and their order is the order
/// in which a call applies the stores of a summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Slot {
    Argument(usize),
    Receiver,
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
    stored_in: BTreeSet<Slot>,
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

    /// A callback with this effect on a lent argument keeps the loan inside
    /// its own call.
    fn stays_in_call(&self) -> bool {
        !self.returned && !self.may_retain() && self.required.is_none()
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
    /// The receiver is an input like any parameter, but a body never demands
    /// or publishes it: `required` and `published` stay unset. Its
    /// `invocations` count the calls of a callback in a stored field, which
    /// the caller must account for even when no callback argument is visible.
    #[serde(default)]
    receiver: InputEffect,
    #[serde(default)]
    result_stored_in: BTreeSet<Slot>,
    /// A result can have owners unrelated to the arguments, e.g. a global
    /// handle or a reference copied out of an actor's private storage.
    shared_result: bool,
    published_result: bool,
    local_recipe: bool,
    private_capture: bool,
}

impl OwnershipSummary {
    fn empty(params: usize) -> Self {
        let unused = InputEffect {
            invocations: MaxInvocations::Zero,
            ..InputEffect::default()
        };
        Self {
            params: vec![unused.clone(); params],
            receiver: unused,
            ..Self::default()
        }
    }

    /// An externally supplied signature can omit the body and its effects.
    /// The receiver, arguments and result could then share retained storage.
    /// Calls may still borrow them, but no later exclusive handoff may rely
    /// on a missing proof that the call left no other references.
    pub(crate) fn unknown_external(params: usize) -> Self {
        let kept = InputEffect {
            returned: true,
            retained: true,
            ..InputEffect::default()
        };
        Self {
            params: vec![kept.clone(); params],
            receiver: kept,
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
        changed |= merge_set(&mut self.result_stored_in, &more.result_stored_in);
        changed |= Self::merge_params(&mut self.params, &more.params);
        changed |= self.receiver.merge(&more.receiver);
        changed |= merge_flag(&mut self.shared_result, more.shared_result);
        changed |= merge_flag(&mut self.published_result, more.published_result);
        changed |= merge_flag(&mut self.local_recipe, more.local_recipe);
        changed |= merge_flag(&mut self.private_capture, more.private_capture);
        changed
    }
}

type Summaries = HashMap<DefId, OwnershipSummary>;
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
    /// Kept in an enum case, such as `http.Intake.receive`. A server runs such a
    /// block and closes its reader at the end, so the reader may go to handlers
    /// that are only known at run time. Code that unpacks the case must not rely
    /// on this block: see `Checker::is_checked_callback`.
    EnumCase,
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
    /// This code is there a second time, which gets the reports.
    is_silent: bool,
    child: Option<LocalId>,
    shared_classes: Roots,
    in_closure: bool,
    /// An early return ends the closure, while execution in its caller
    /// continues. Preserve writes and moves from every such exit.
    closure_returns: Option<State>,
    closure_returned_roots: Roots,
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
        is_silent: false,
        child: None,
        shared_classes: Roots::new(),
        in_closure: false,
        closure_returns: None,
        closure_returned_roots: Roots::new(),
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

#[cfg(test)]
mod tests;
