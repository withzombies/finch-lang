//! A helper can return before children it started on a caller's scope.
//! Export the pair of inputs, never a local identifier from another body.

use super::{BorrowKind, Checker, Origin, Roots, Slot, State};
use finch_diagnostics::Span;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ScopeLoan {
    supervisor: usize,
    source: Slot,
}

/// A call attaches the receiver's loan to a supervisor before those of the
/// arguments. The first report at a call site is the one the user sees.
impl Ord for ScopeLoan {
    fn cmp(&self, other: &Self) -> Ordering {
        let key = |loan: &Self| (loan.supervisor, loan.source != Slot::Receiver, loan.source);
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for ScopeLoan {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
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
                    let Some(source) = self.slot_of(input) else {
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
                Slot::Receiver => receiver,
                Slot::Argument(i) => {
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

#[cfg(test)]
mod tests {
    use super::{ScopeLoan, Slot};
    use std::collections::BTreeSet;

    #[test]
    fn a_call_forwards_the_loan_of_the_receiver_before_those_of_the_arguments() {
        let loan = |supervisor, source| ScopeLoan { supervisor, source };
        let loans = BTreeSet::from([
            loan(1, Slot::Receiver),
            loan(0, Slot::Argument(2)),
            loan(0, Slot::Argument(1)),
            loan(0, Slot::Receiver),
        ]);
        assert_eq!(
            loans.into_iter().collect::<Vec<_>>(),
            [
                loan(0, Slot::Receiver),
                loan(0, Slot::Argument(1)),
                loan(0, Slot::Argument(2)),
                loan(1, Slot::Receiver),
            ]
        );
    }
}
