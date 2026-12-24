//! A helper can return before children it started on a caller's scope.
//! Export the pair of inputs, never a local identifier from another body.

use super::{BorrowKind, Checker, Origin, Roots, State};
use finch_diagnostics::Span;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Source {
    Receiver,
    Argument(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct ScopeLoan {
    supervisor: usize,
    source: Source,
}

impl Checker<'_> {
    pub(super) fn borrow_for_scope(
        &mut self,
        owners: &Roots,
        values: &Roots,
        span: Span,
        state: &mut State,
    ) {
        if values.is_empty() {
            return;
        }
        let mut known = false;
        for &owner in owners {
            let Origin::Borrow(BorrowKind::Supervisor, id) = owner else {
                continue;
            };
            if let Some(supervisor) = self.func.params.iter().position(|p| p.local_id == id) {
                for &value in values {
                    let Origin::Input(input) = value else {
                        continue;
                    };
                    let source = if let Some(i) =
                        self.func.params.iter().position(|p| p.local_id == input)
                    {
                        Source::Argument(i)
                    } else if self.local(input).is_some_and(|l| l.is_self) {
                        Source::Receiver
                    } else {
                        continue;
                    };
                    self.effects
                        .scope_loans
                        .insert(ScopeLoan { supervisor, source });
                }
            } else if !state.spawned.contains_key(&id) {
                // An arbitrary callback may receive a supervisor owned by
                // its caller. Only withScope proves a local drain.
                self.retain(values, span, state);
                return;
            }
            state.spawned.entry(id).or_default().extend(values);
            known = true;
        }
        if !known {
            self.retain(values, span, state);
        }
    }

    /// Every turn of a loop makes its own objects, but one origin stands for
    /// all that an expression in `turn` ever makes. A child of an earlier turn
    /// can only hold an object of the current turn if something outside the
    /// loop body passed it on. Drop the loans of all other objects.
    pub(super) fn end_turn(&self, turn: Span, state: &mut State) {
        if state.spawned.values().all(BTreeSet::is_empty) {
            return;
        }
        let mut kept = state.arguments.clone();
        kept.extend(state.retained.keys());
        kept.extend(state.published.keys());
        for (&id, roots) in &state.values {
            if !(self.local(id)).is_some_and(|local| turn.contains_span(local.span)) {
                kept.extend(roots);
            }
        }
        let made_here = |origin: &Origin| {
            matches!(origin, Origin::Site(start, end)
                if turn.start.raw() <= *start && *end <= turn.end.raw())
        };
        // An object stays lent if its owner does.
        loop {
            let before = kept.len();
            for (value, owner) in state.held_by.keys() {
                if kept.contains(owner) || !made_here(owner) {
                    kept.insert(*value);
                }
            }
            if kept.len() == before {
                break;
            }
        }
        for loans in state.spawned.values_mut() {
            loans.retain(|origin| kept.contains(origin) || !made_here(origin));
        }
    }

    /// Evaluate all arguments before attaching a loan. The scope argument
    /// may follow the value it protects, or have a different position in
    /// the forwarding helper.
    pub(super) fn forward_scope_loans(
        &mut self,
        loans: &BTreeSet<ScopeLoan>,
        actuals: &BTreeMap<usize, Roots>,
        receiver: &Roots,
        span: Span,
        state: &mut State,
    ) {
        for loan in loans {
            let values = match loan.source {
                Source::Receiver => receiver,
                Source::Argument(i) => {
                    let Some(roots) = actuals.get(&i) else {
                        continue;
                    };
                    roots
                }
            };
            if let Some(owners) = actuals.get(&loan.supervisor) {
                self.borrow_for_scope(owners, values, span, state);
            } else {
                self.retain(values, span, state);
            }
        }
    }
}
