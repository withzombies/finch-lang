//! Pending task and scope signals in delivery order. Green tasks keep
//! this under the park lock. Host threads keep it under the waiter lock.

use super::bridge::{Interruption, ScopeId};

#[derive(Debug, Default)]
pub(crate) struct PendingInterruptions {
    cancelled: bool,
    targets: Vec<ScopeId>,
    upper_bound: u64,
}

impl PendingInterruptions {
    pub(crate) fn record(&mut self, cause: Interruption) {
        match cause {
            Interruption::Cancelled => self.cancelled = true,
            Interruption::Targeted(id) => {
                // A shared token visits nested scopes in increasing ID
                // order. Only an older ID can be a duplicate. Keep the
                // arrival order even when two different sources race.
                if id.0 > self.upper_bound {
                    self.upper_bound = id.0;
                } else if self.targets.contains(&id) {
                    return;
                }
                self.targets.push(id);
            }
        }
    }

    pub(crate) fn consume(&mut self, id: ScopeId) -> bool {
        // Inner scopes usually finish first. Remove just their signal.
        let Some(pos) = self.targets.iter().rposition(|&target| target == id) else {
            return false;
        };
        self.targets.remove(pos);
        if self.targets.is_empty() {
            self.upper_bound = 0;
        }
        true
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled
    }

    pub(crate) fn any(&self) -> bool {
        self.cancelled || !self.targets.is_empty()
    }

    pub(crate) fn first_target(&self) -> u64 {
        self.targets.first().map_or(0, |id| id.0)
    }

    /// Task cancellation always wins. When resolving a boundary, look
    /// past its own signal to find any interruption from its caller. A signal
    /// that may not act yet stays recorded and hides no other one.
    pub(crate) fn pending(
        &self,
        local: Option<ScopeId>,
        acts: impl Fn(Interruption) -> bool,
    ) -> Option<Interruption> {
        if self.cancelled && acts(Interruption::Cancelled) {
            return Some(Interruption::Cancelled);
        }
        self.targets
            .iter()
            .filter(|id| Some(**id) != local)
            .map(|id| Interruption::Targeted(*id))
            .find(|cause| acts(*cause))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_order_survives_duplicates_and_out_of_order_retirement() {
        let mut signals = PendingInterruptions::default();
        for id in [27, 9, 27, 15, 9, 41, 15] {
            signals.record(Interruption::Targeted(ScopeId(id)));
        }
        assert_eq!(signals.first_target(), 27);
        assert!(signals.consume(ScopeId(41)));
        signals.record(Interruption::Targeted(ScopeId(27)));
        assert!(signals.consume(ScopeId(15)));
        assert!(!signals.consume(ScopeId(15)));
        assert_eq!(
            signals.pending(Some(ScopeId(27)), |_| true),
            Some(Interruption::Targeted(ScopeId(9)))
        );
        assert!(signals.consume(ScopeId(27)));
        assert_eq!(signals.first_target(), 9);
        assert!(signals.consume(ScopeId(9)));
        assert!(!signals.any());
    }
}
