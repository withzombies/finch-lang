//! What a task holds back while code runs that cannot be left early.
//!
//! There are two reasons. A cleanup that is ending holds back every signal. A
//! key callback, which is the `==` or `hash` of a key, holds back only what
//! comes from outside of it: the operation that called it cannot stop in the
//! middle. An update of a `tasks.Combinable` counts as one too. Scopes and time limits that begin inside the callback work as usual.
//!
//! Both live here, so that every wait asks one question. Green tasks keep this
//! under the park lock. Host threads keep it under the waiter lock.

use super::bridge::{Interruption, PendingWait, ScopeId};
use super::interruptions::PendingInterruptions;
use crate::sched::park::WaitPolicy;
use crate::scope::deadline::Deadline;

/// The state that decides about one signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) cleanup: bool,
    /// The mark of the innermost key callback.
    pub(crate) callback: Option<ScopeId>,
}

/// Whether something that belongs to `scope` can reach a task with this hold.
/// The mark is the one of its innermost key callback. A task that has started
/// stays on its OS thread, and one thread hands out increasing IDs. So a scope
/// of this task with an ID above the mark began inside the callback.
#[cfg_attr(kani, kani::ensures(|found: &bool| match hold {
    None => *found,
    Some(mark) => *found == (scope.0 > mark.0),
}))]
pub(crate) fn reaches(scope: ScopeId, hold: Option<ScopeId>) -> bool {
    hold.is_none_or(|mark| scope.0 > mark.0)
}

/// Whether a pending signal may act now. A signal to the whole task always
/// comes from the scope that started it, which is outside of a callback.
#[cfg_attr(kani, kani::ensures(|acts: &bool| {
    let outside = held.callback.is_some_and(|mark| match cause {
        Interruption::Cancelled => true,
        Interruption::Targeted(scope) => scope.0 <= mark.0,
    });
    *acts == match policy {
        WaitPolicy::IgnoreCancellation => false,
        WaitPolicy::ForwardToChildren => !outside,
        WaitPolicy::FollowMask => !outside && !held.cleanup,
    }
}))]
pub(crate) fn acts(cause: Interruption, held: Held, policy: WaitPolicy) -> bool {
    policy.wakes_on_cancel(held.cleanup)
        && match (held.callback, cause) {
            (None, Interruption::Cancelled) => true,
            (Some(_), Interruption::Cancelled) => false,
            (mark, Interruption::Targeted(scope)) => reaches(scope, mark),
        }
}

#[derive(Debug)]
struct Callback {
    mark: ScopeId,
    limit: Option<Deadline>,
}

#[derive(Debug, Default)]
pub(crate) struct Hold {
    cleanups: u32,
    /// A callback can use a collection whose keys have callbacks of their own.
    callbacks: Vec<Callback>,
}

impl Hold {
    pub(crate) fn state(&self) -> Held {
        Held {
            cleanup: self.in_cleanup(),
            callback: self.mark(),
        }
    }

    pub(crate) fn in_cleanup(&self) -> bool {
        self.cleanups > 0
    }

    /// Return whether a cleanup held signals back before.
    pub(crate) fn set_cleanup(&mut self, begins: bool) -> bool {
        let before = self.in_cleanup();
        self.cleanups = if begins {
            self.cleanups.saturating_add(1)
        } else {
            self.cleanups.saturating_sub(1)
        };
        before
    }

    /// Take the deadline around the task along. The callback and the children
    /// that it starts then see only limits that begin inside of it.
    pub(crate) fn begin_callback(&mut self, mark: ScopeId, limit: Option<Deadline>) {
        self.callbacks.push(Callback { mark, limit });
    }

    /// Give the deadline back. The mark of an outer callback applies again.
    pub(crate) fn end_callback(&mut self) -> Option<Deadline> {
        self.callbacks.pop().and_then(|callback| callback.limit)
    }

    /// The first signal that may act now, apart from the one of `local`.
    pub(crate) fn pending(
        &self,
        signals: &PendingInterruptions,
        policy: WaitPolicy,
        local: Option<ScopeId>,
    ) -> Option<Interruption> {
        let held = self.state();
        signals.pending(local, |cause| acts(cause, held, policy))
    }

    pub(crate) fn mark(&self) -> Option<ScopeId> {
        self.callbacks.last().map(|callback| callback.mark)
    }

    /// The wait of this task, unless a signal ends it. One that a callback
    /// holds back does not. One that a cleanup holds back counts as an end,
    /// because the cleanup finishes by itself.
    pub(crate) fn pending_wait(&self, signals: &PendingInterruptions) -> Option<PendingWait> {
        let ends = self.pending(signals, WaitPolicy::ForwardToChildren, None);
        ends.is_none().then(|| PendingWait { hold: self.mark() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_callbacks_and_cleanups_end_in_order() {
        let mut signals = PendingInterruptions::default();
        for id in [3, 13, 23] {
            signals.record(Interruption::Targeted(ScopeId(id)));
        }
        let mut hold = Hold::default();
        let first = |hold: &Hold, policy| match hold.pending(&signals, policy, None) {
            Some(Interruption::Targeted(id)) => id.0,
            _ => 0,
        };
        let now = |hold: &Hold| first(hold, WaitPolicy::FollowMask);
        hold.begin_callback(ScopeId(10), None);
        assert_eq!(now(&hold), 13);
        hold.begin_callback(ScopeId(20), None);
        assert_eq!(now(&hold), 23);
        // A scope that ends in here still passes on what began in here.
        assert!(!hold.set_cleanup(true));
        assert_eq!(now(&hold), 0);
        assert_eq!(first(&hold, WaitPolicy::ForwardToChildren), 23);
        assert!(hold.set_cleanup(false));
        assert_eq!(now(&hold), 23);
        assert!(hold.end_callback().is_none());
        assert_eq!(now(&hold), 13);
        assert!(hold.end_callback().is_none());
        assert_eq!(now(&hold), 3);
        // An end without a beginning changes nothing.
        assert!(hold.end_callback().is_none());
        assert_eq!(now(&hold), 3);
    }
}
