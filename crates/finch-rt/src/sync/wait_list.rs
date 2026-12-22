//! Tasks that wait for a mutex, a permit or the other side of a channel, in
//! order of arrival. Each list is guarded by the lock of its owner. Under
//! that lock an entry is either still in the list or has been answered, so
//! an answer and an interruption cannot both win.

use std::collections::VecDeque;

use super::bridge::{Interruption, WaiterHandle, scheduler_hooks};

pub(crate) struct WaitList<T> {
    arrivals: u64,
    waiting: VecDeque<(Ticket, T)>,
}

/// The place of one task in a [`WaitList`].
#[derive(Clone, Copy)]
pub(crate) struct Ticket {
    arrival: u64,
    pub(crate) waiter: WaiterHandle,
}

/// What a task finds in the list after it was woken.
pub(crate) enum Woken<T> {
    /// The entry was taken by [`WaitList::pop`]. The task owns the outcome,
    /// even if it was interrupted since.
    Answered,
    /// The task gave up its place and gets its value back.
    Interrupted(Interruption, T),
    /// Nothing happened yet. The ticket is ready for another park.
    Waiting,
}

impl Ticket {
    /// Parks until the task is woken or interrupted. The owner's lock must
    /// not be held.
    pub(crate) fn park(&self) {
        let hooks = scheduler_hooks();
        let _ = hooks.park_waiter(&self.waiter, /* respect_cancel = */ true);
        hooks.retire_waiter(&self.waiter);
    }
}

impl<T> WaitList<T> {
    pub(crate) const fn new() -> Self {
        Self {
            arrivals: 0,
            waiting: VecDeque::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.waiting.len()
    }

    /// Adds the current task at the end.
    pub(crate) fn push(&mut self, value: T) -> Ticket {
        self.arrivals += 1;
        let ticket = Ticket {
            arrival: self.arrivals,
            waiter: scheduler_hooks().create_waiter(),
        };
        self.waiting.push_back((ticket, value));
        ticket
    }

    /// Answers the task that has waited longest. The caller wakes it after
    /// releasing the lock.
    pub(crate) fn pop(&mut self) -> Option<(WaiterHandle, T)> {
        let (ticket, value) = self.waiting.pop_front()?;
        Some((ticket.waiter, value))
    }

    /// The task that has waited longest. It stays in the list.
    pub(crate) fn first(&self) -> Option<(WaiterHandle, &T)> {
        let (ticket, value) = self.waiting.front()?;
        Some((ticket.waiter, value))
    }

    pub(crate) fn is_first(&self, ticket: &Ticket) -> bool {
        self.waiting
            .front()
            .is_some_and(|(first, _)| first.arrival == ticket.arrival)
    }

    /// Finds out why a task woke up. Its place stays the same if it has to
    /// wait again.
    pub(crate) fn check(&mut self, ticket: &mut Ticket) -> Woken<T> {
        let Ok(at) = self
            .waiting
            .binary_search_by_key(&ticket.arrival, |(other, _)| other.arrival)
        else {
            return Woken::Answered;
        };
        let hooks = scheduler_hooks();
        if let Some(cause) = hooks.check_interruption()
            && let Some((_, value)) = self.waiting.remove(at)
        {
            return Woken::Interrupted(cause, value);
        }
        ticket.waiter = hooks.create_waiter();
        if let Some(entry) = self.waiting.get_mut(at) {
            entry.0 = *ticket;
        }
        Woken::Waiting
    }

    /// Gives up a place after [`Self::check`] found the task still waiting.
    /// Holding the lock since that check rules out an answer in between.
    pub(crate) fn leave(&mut self, ticket: &Ticket) {
        self.waiting
            .retain(|(other, _)| other.arrival != ticket.arrival);
        scheduler_hooks().retire_waiter(&ticket.waiter);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::bridge::run_in_fresh_task;

    #[test]
    fn a_task_keeps_its_place_until_it_is_answered() {
        run_in_fresh_task(|_| {
            let mut list = WaitList::new();
            let mut tickets = ["first", "second", "third"].map(|name| list.push(name));
            let old = tickets[1].waiter;
            scheduler_hooks().retire_waiter(&old);
            assert!(matches!(list.check(&mut tickets[1]), Woken::Waiting));
            assert_ne!(tickets[1].waiter, old, "a retired waiter cannot be woken");
            assert_eq!(list.pop().map(|entry| entry.1), Some("first"));
            assert!(matches!(list.check(&mut tickets[0]), Woken::Answered));
            assert_eq!(list.pop(), Some((tickets[1].waiter, "second")));
            assert_eq!(list.len(), 1);
        });
    }

    #[test]
    fn an_interrupted_task_leaves_only_if_it_was_not_answered() {
        run_in_fresh_task(|_| {
            let hooks = scheduler_hooks();
            let mut list = WaitList::new();
            let mut tickets = [1, 2, 3].map(|value| list.push(value));
            assert_eq!(list.pop().map(|entry| entry.1), Some(1));
            hooks.notify_task_interrupted(hooks.current_task_id(), Interruption::Cancelled);
            assert!(matches!(list.check(&mut tickets[0]), Woken::Answered));
            assert!(matches!(
                list.check(&mut tickets[1]),
                Woken::Interrupted(Interruption::Cancelled, 2)
            ));
            assert_eq!(list.pop().map(|entry| entry.1), Some(3));
        });
    }

    #[test]
    fn an_interrupted_task_leaves_the_tasks_before_and_after_it() {
        run_in_fresh_task(|_| {
            let hooks = scheduler_hooks();
            let mut list = WaitList::new();
            let mut tickets = [1, 2, 3].map(|value| list.push(value));
            hooks.notify_task_interrupted(hooks.current_task_id(), Interruption::Cancelled);
            assert!(matches!(
                list.check(&mut tickets[1]),
                Woken::Interrupted(Interruption::Cancelled, 2)
            ));
            let left = [list.pop(), list.pop(), list.pop()];
            assert_eq!(
                left.map(|entry| entry.map(|(_, value)| value)),
                [Some(1), Some(3), None],
                "only the interrupted task gives up its place"
            );
        });
    }
}
