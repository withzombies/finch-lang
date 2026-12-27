//! Monotonic request budgets follow the green task, including while it parks.
//! Children inherit a snapshot at launch. A nested budget can shorten the
//! remaining time but can never grant more time than the parent has left.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::sched::worker::read_current_task;
use crate::sched::{Task, current_task};
use crate::sync::bridge::ScopeId;

/// A child inheriting the earlier deadline also inherits its owner. The
/// owner alone may translate that expiry into a local `.expired` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Deadline {
    limit: Instant,
    owner: ScopeId,
}

pub(crate) fn snapshot() -> Option<Deadline> {
    let copy = |task: &Task| *task.deadline.lock().unwrap_or_else(|e| e.into_inner());
    read_current_task(copy).flatten()
}

/// Replace the deadline around a task for the length of a key callback.
pub(crate) fn exchange(task: &Task, deadline: Option<Deadline>) -> Option<Deadline> {
    let mut current = task.deadline.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::replace(&mut *current, deadline)
}

/// The clock may expire before the scheduler delivers the timer callback.
pub(super) fn expired_owner() -> Option<ScopeId> {
    let deadline = snapshot()?;
    (deadline.limit <= Instant::now()).then_some(deadline.owner)
}

/// Snapshot the absolute deadline before handing work to another thread.
pub fn current() -> Option<Instant> {
    snapshot().map(|deadline| deadline.limit)
}

/// `Some(Duration::ZERO)` means expired. Only `None` means unbounded.
pub fn remaining() -> Option<Duration> {
    current().map(|limit| limit.saturating_duration_since(Instant::now()))
}

/// An absent deadline leaves a local timeout unchanged. A nonpositive
/// local timeout represents an unbounded wait at this interface. Expiry
/// must abort the operation, never turn its timeout off.
pub(crate) fn limit_millis(local: i64, budget: Option<i64>) -> Option<i64> {
    match budget {
        None => Some(local),
        Some(cap) if cap <= 0 => None,
        Some(cap) if local > 0 => Some(local.min(cap)),
        Some(cap) => Some(cap),
    }
}

pub(crate) fn remaining_millis() -> Option<i64> {
    remaining().map(millis_ceil)
}

pub(crate) fn millis_until(limit: Instant) -> i64 {
    millis_ceil(limit.saturating_duration_since(Instant::now()))
}

fn millis_ceil(duration: Duration) -> i64 {
    duration
        .as_nanos()
        .div_ceil(1_000_000)
        .min(i64::MAX as u128) as i64
}

pub(crate) fn expired() -> bool {
    remaining().is_some_and(|left| left.is_zero())
}

pub(crate) fn expired_at(limit: Option<Instant>) -> bool {
    limit.is_some_and(|end| end <= Instant::now())
}

/// A positive budget always rounds up to at least one millisecond.
/// The private sentinel distinguishes no deadline from expiry.
#[builtin("tasks", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_task_remaining_ms() -> i64 {
    remaining_millis().unwrap_or(-1)
}

/// A guard owned by the calling task. Restores even on early return or panic.
pub(crate) struct Binding {
    task: Arc<Task>,
    previous: Option<Deadline>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        *self.task.deadline.lock().unwrap_or_else(|e| e.into_inner()) = self.previous;
    }
}

pub(crate) fn enter(start: Instant, milliseconds: u64, owner: ScopeId) -> Option<Binding> {
    let task = current_task()?;
    // Use the same saturated nanosecond horizon as the scheduler timer queue.
    let budget = Duration::from_nanos(milliseconds.saturating_mul(1_000_000));
    let limit = start.checked_add(budget)?;
    let previous = {
        let mut deadline = task.deadline.lock().unwrap_or_else(|e| e.into_inner());
        let previous = *deadline;
        if previous.is_none_or(|outer| limit < outer.limit) {
            *deadline = Some(Deadline { limit, owner });
        }
        previous
    };
    Some(Binding { task, previous })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(miri))]
    #[test]
    fn deadline_inherits_owner_on_ties_and_restores_after_earlier_timeout() {
        use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, spawn_current};
        use std::sync::mpsc;

        // No timer callbacks. Only the monotonic budget can signal expiry.
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, receive) = mpsc::channel();
        let parent = runtime
            .spawn(move || {
                let start = Instant::now();
                let outer = enter(start, 60_000, ScopeId(1)).unwrap();
                let earlier = enter(start, 0, ScopeId(2)).unwrap();
                let tied = enter(start, 0, ScopeId(3)).unwrap();
                assert_eq!(expired_owner(), Some(ScopeId(2)));
                spawn_current(move || send.send(expired_owner()).unwrap()).unwrap();
                drop(tied);
                drop(earlier);
                assert_eq!(snapshot().unwrap().owner, ScopeId(1));
                drop(outer);
                assert!(snapshot().is_none());
            })
            .unwrap();
        assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(ScopeId(2))
        );
        runtime.wait_idle();
    }

    #[cfg(not(miri))]
    #[test]
    fn a_key_callback_sees_only_deadlines_that_begin_inside_of_it() {
        use crate::sched::worker::{cancellation_pending, rt_key_callback_set};
        use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, spawn_current};
        use std::sync::mpsc;

        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (send, receive) = mpsc::channel();
        let parent = runtime
            .spawn(move || {
                let now = Instant::now();
                let outer = enter(now, 0, ScopeId(1)).unwrap();
                assert!(cancellation_pending());
                rt_key_callback_set(1);
                assert!(!cancellation_pending() && snapshot().is_none());
                // The outer limit is earlier, but it does not hide this one.
                let inner = enter(now, 60_000, ScopeId(2)).unwrap();
                rt_key_callback_set(1);
                assert!(snapshot().is_none());
                rt_key_callback_set(0);
                assert_eq!(snapshot().unwrap().owner, ScopeId(2));
                spawn_current(move || send.send(snapshot().map(|d| d.owner)).unwrap()).unwrap();
                drop(inner);
                assert!(snapshot().is_none());
                rt_key_callback_set(0);
                assert!(cancellation_pending());
                assert_eq!(expired_owner(), Some(ScopeId(1)));
                drop(outer);
            })
            .unwrap();
        assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(ScopeId(2))
        );
        runtime.wait_idle();
    }

    #[test]
    fn never_turn_an_expired_budget_into_an_unbounded_wait() {
        for (nanos, want) in [
            (0, 0),
            (1, 1),
            (999_999, 1),
            (1_000_000, 1),
            (1_000_001, 2),
            (u64::MAX, 18_446_744_073_710),
        ] {
            let millis = millis_ceil(Duration::from_nanos(nanos));
            assert_eq!(millis, want);
            assert_eq!(limit_millis(0, Some(millis)), (nanos > 0).then_some(want));
        }
        assert_eq!(millis_ceil(Duration::MAX), i64::MAX);
        assert_eq!(limit_millis(70, Some(150)), Some(70));
        assert_eq!(limit_millis(2000, Some(150)), Some(150));
        assert_eq!(limit_millis(2000, Some(0)), None);
        assert_eq!(limit_millis(0, None), Some(0));
    }
}
