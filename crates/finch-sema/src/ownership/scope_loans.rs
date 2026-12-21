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
