//! Green-thread-aware monitor: a `Mutex`-protected state plus a list of parked
//! waiters, with cancellable and deadline-bounded waits.
//!
//! This is the single blocking primitive behind the TBB-inspired engine
//! (`Pool` quotas, stream pipes, latest/merge slots, worklists, in-flight
//! permits). Waiters register under the state lock **before** releasing it,
//! and notifiers mutate state under the same lock before waking, so wakes are
//! never lost: a wake that lands between registration and parking makes
//! `park_waiter` return immediately (`SchedulerHooks::park_waiter` contract).

use std::sync::{Mutex, MutexGuard};

use crate::sync::bridge::{Interruption, WaitResult, WaiterHandle, scheduler_hooks};

/// Why a [`Monitor::wait_until`] call returned without a ready value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitError {
    /// The waiting task was interrupted (cancellation or targeted signal).
    Interrupted(Interruption),
    /// The deadline passed before the predicate became ready.
    TimedOut,
}

struct MonitorInner<S> {
    state: S,
    waiters: Vec<WaiterHandle>,
}

/// Monitor guarding `S` with green-thread-aware condition waits.
pub(crate) struct Monitor<S> {
    inner: Mutex<MonitorInner<S>>,
}

impl<S> Monitor<S> {
    /// Creates a monitor around `state`.
    pub(crate) const fn new(state: S) -> Self {
        Self {
            inner: Mutex::new(MonitorInner {
                state,
                waiters: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, MonitorInner<S>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the state without waking anyone (pure reads / no-op edits).
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        let mut g = self.lock();
        f(&mut g.state)
    }

    /// Runs `f` on the state, then wakes every parked waiter (outside the lock).
    pub(crate) fn update<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        let (r, waiters) = {
            let mut g = self.lock();
            let r = f(&mut g.state);
            (r, core::mem::take(&mut g.waiters))
        };
        wake_all(waiters);
        r
    }

    /// Parks until `ready(&mut state)` yields `Some`, the deadline (monotonic
    /// nanoseconds) passes, or — when `respect_cancel` — the task is interrupted.
    ///
    /// After `ready` succeeds every other waiter is woken, because `ready` may
    /// have consumed state other waiters depend on (e.g. freeing queue room).
    pub(crate) fn wait_until<R>(
        &self,
        deadline_ns: Option<u64>,
        respect_cancel: bool,
        mut ready: impl FnMut(&mut S) -> Option<R>,
    ) -> Result<R, WaitError> {
        let hooks = scheduler_hooks();
        loop {
            if respect_cancel && let Some(intr) = hooks.check_interruption() {
                return Err(WaitError::Interrupted(intr));
            }
            let waiter = {
                let mut g = self.lock();
                if let Some(r) = ready(&mut g.state) {
                    let waiters = core::mem::take(&mut g.waiters);
                    drop(g);
                    wake_all(waiters);
                    return Ok(r);
                }
                if let Some(deadline) = deadline_ns
                    && hooks.now_ns() >= deadline
                {
                    return Err(WaitError::TimedOut);
                }
                let w = hooks.create_waiter();
                g.waiters.push(w);
                w
            };
            let timer = deadline_ns.map(|deadline| {
                hooks.schedule_timer(
                    deadline,
                    Box::new(move || {
                        let _ = scheduler_hooks().wake_waiter(&waiter);
                    }),
                )
            });
            let res = hooks.park_waiter(&waiter, respect_cancel);
            hooks.retire_waiter(&waiter);
            if let Some(t) = timer {
                hooks.cancel_timer(t);
            }
            self.lock().waiters.retain(|w| w != &waiter);
            if respect_cancel && let WaitResult::Interrupted(intr) = res {
                // Prefer a ready value that raced with the interruption only
                // when it can be taken without parking again.
                let mut g = self.lock();
                if let Some(r) = ready(&mut g.state) {
                    let waiters = core::mem::take(&mut g.waiters);
                    drop(g);
                    wake_all(waiters);
                    return Ok(r);
                }
                return Err(WaitError::Interrupted(intr));
            }
        }
    }
}

fn wake_all(waiters: Vec<WaiterHandle>) {
    if waiters.is_empty() {
        return;
    }
    let hooks = scheduler_hooks();
    for w in waiters {
        let _ = hooks.wake_waiter(&w);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn wait_until_sees_update_from_other_thread() {
        let m = Arc::new(Monitor::new(0u32));
        let m2 = Arc::clone(&m);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            m2.update(|s| *s = 7);
        });
        let v = m
            .wait_until(None, true, |s| (*s == 7).then_some(*s))
            .unwrap();
        assert_eq!(v, 7);
        t.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // The timer thread outlives the test under Miri.
    fn wait_until_times_out() {
        let m = Monitor::new(false);
        let hooks = scheduler_hooks();
        let deadline = hooks.now_ns() + 20_000_000;
        let r = m.wait_until(Some(deadline), true, |s| s.then_some(()));
        assert_eq!(r, Err(WaitError::TimedOut));
        assert!(hooks.now_ns() >= deadline);
    }
}
