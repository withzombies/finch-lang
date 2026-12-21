//! The kqueue, epoll and io_uring reactors can sleep until the next deadline.
//! Inserting or cancelling a later timer needs no kernel registration.
//! Timer callbacks may themselves add or cancel timers.

use super::park::WakeReason;
use super::poller_kqueue::{PollError, TimerAction, TimerToken};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Darwin rejects `kevent` waits above signed 32-bit seconds even
/// though `time_t` is wider. Bound one sleep, keep the full deadline
/// in the queue and check it again when the kernel returns.
#[cfg(any(target_os = "macos", kani, feature = "kani-check"))]
pub(crate) const fn kqueue_wait_parts(delay: Duration) -> (i64, i64) {
    if delay.as_secs() > i32::MAX as u64 {
        (i32::MAX as i64, 999_999_999)
    } else {
        (delay.as_secs() as i64, delay.subsec_nanos() as i64)
    }
}

/// A reactor publishes its wait under the same lock that inserts timers.
/// One wake is enough until the reactor computes its next wait.
#[derive(Default, Copy, Clone)]
pub(crate) enum Wait {
    #[default]
    Awake,
    Until(Duration),
    Indefinite,
}

impl Wait {
    pub(crate) fn prepare(
        next: Option<Duration>,
        now: Duration,
        timeout: Option<Duration>,
    ) -> Self {
        let limit = timeout.map(|delay| now.saturating_add(delay));
        match (next, limit) {
            (Some(a), Some(b)) => Self::Until(a.min(b)),
            (Some(at), None) | (None, Some(at)) => Self::Until(at),
            (None, None) => Self::Indefinite,
        }
    }

    pub(crate) fn remaining(self, now: Duration) -> Option<Duration> {
        match self {
            Self::Awake => Some(Duration::ZERO),
            Self::Until(at) => Some(at.saturating_sub(now)),
            Self::Indefinite => None,
        }
    }

    pub(crate) fn interrupt_for(&mut self, deadline: Duration) -> bool {
        match *self {
            Self::Awake => return false,
            Self::Until(at) if deadline >= at => return false,
            _ => {}
        }
        *self = Self::Awake;
        true
    }
}

#[derive(Default)]
struct Timers {
    wait: Wait,
    deadlines: Deadlines<TimerAction>,
}

/// Shared ordering for the native reactor and the standalone Rust host.
/// The owner supplies the lock and delivers or drops actions after unlocking.
pub(crate) struct Deadlines<A> {
    next_id: u64,
    // The identifier breaks ties and lets cancellation remove an
    // arbitrary entry immediately, without leaving a dead heap node.
    ordered: BTreeSet<(Duration, u64)>,
    actions: HashMap<u64, (Duration, A)>,
}

impl<A> Default for Deadlines<A> {
    fn default() -> Self {
        Self {
            next_id: 0,
            ordered: BTreeSet::new(),
            actions: HashMap::new(),
        }
    }
}

impl<A> Deadlines<A> {
    pub(crate) fn insert(&mut self, at: Duration, action: A) -> Result<u64, A> {
        let Some(id) = self.next_id.checked_add(1) else {
            return Err(action);
        };
        self.next_id = id;
        self.actions.insert(id, (at, action));
        self.ordered.insert((at, id));
        Ok(id)
    }

    pub(crate) fn earliest(&self) -> Option<Duration> {
        self.ordered.first().map(|&(at, _)| at)
    }

    pub(crate) fn take(&mut self, id: u64) -> Option<A> {
        let (when, action) = self.actions.remove(&id)?;
        self.ordered.remove(&(when, id));
        Some(action)
    }

    pub(crate) fn take_due(&mut self, now: Duration) -> Option<A> {
        let &(at, id) = self.ordered.first()?;
        if at > now {
            return None;
        }
        self.take(id)
    }
}

pub(super) struct TimerQueue {
    // Relative durations remain comparable even when the requested
    // delay is too large to add to a platform Instant.
    start: Instant,
    timers: Mutex<Timers>,
}

impl TimerQueue {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            timers: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Timers> {
        self.timers.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn schedule(
        &self,
        delay: Duration,
        action: TimerAction,
        wake: impl FnOnce(),
    ) -> Result<TimerToken, PollError> {
        let at = self.start.elapsed().saturating_add(delay);
        let mut timers = self.lock();
        let id = match timers.deadlines.insert(at, action) {
            Ok(id) => id,
            Err(action) => {
                drop(timers);
                drop(action);
                return Err(std::io::Error::from_raw_os_error(libc::EOVERFLOW).into());
            }
        };
        let interrupt = timers.wait.interrupt_for(at);
        drop(timers);
        if interrupt {
            wake();
        }
        Ok(TimerToken { id })
    }

    pub(super) fn cancel(&self, token: TimerToken) {
        // Removing a timer can only postpone the next deadline. A poll
        // already in progress may return early once. Drop captures after
        // unlocking, since a destructor can cancel a second timer.
        let removed = self.lock().deadlines.take(token.id);
        drop(removed);
    }

    pub(super) fn prepare_wait(&self, timeout: Option<Duration>) -> Option<Duration> {
        let mut timers = self.lock();
        let now = self.start.elapsed();
        timers.wait = Wait::prepare(timers.deadlines.earliest(), now, timeout);
        timers.wait.remaining(now)
    }

    pub(super) fn fire_due(&self, limit: usize) -> usize {
        let mut fired = 0;
        // Bound each pass just like descriptor delivery. Pop one at a
        // time so a callback can still cancel the next due timer.
        while fired < limit {
            // A callback can take long enough for the next timer to
            // become ready. Avoid a zero-time kernel poll between them.
            let action = self.lock().deadlines.take_due(self.start.elapsed());
            match action {
                Some(TimerAction::Wake(waiter)) => {
                    waiter.deliver(WakeReason::TimedOut);
                }
                Some(TimerAction::Callback(callback)) => callback(),
                None => break,
            }
            fired += 1;
        }
        fired
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn never() -> TimerAction {
        TimerAction::Callback(Box::new(|| panic!("cancelled timer fired")))
    }

    #[test]
    fn only_an_earlier_deadline_breaks_an_armed_wait() {
        let queue = TimerQueue::new();
        let wakes = AtomicUsize::new(0);
        let wake = || {
            wakes.fetch_add(1, Ordering::Relaxed);
        };
        assert_eq!(queue.prepare_wait(None), None);
        let first = queue
            .schedule(Duration::from_secs(60), never(), wake)
            .unwrap();
        let last = queue.schedule(Duration::MAX, never(), wake).unwrap();
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(queue.prepare_wait(None).unwrap() <= Duration::from_secs(60));
        let later = queue
            .schedule(Duration::from_secs(120), never(), wake)
            .unwrap();
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        let early = queue.schedule(Duration::ZERO, never(), wake).unwrap();
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        queue.cancel(early);
        queue.cancel(early);
        assert_eq!(queue.fire_due(64), 0);
        queue.cancel(first);
        queue.cancel(later);
        assert_eq!(
            queue.prepare_wait(Some(Duration::ZERO)),
            Some(Duration::ZERO)
        );
        queue.cancel(last);
        assert_eq!(queue.prepare_wait(None), None);
        assert!(queue.lock().deadlines.actions.is_empty());
    }

    #[test]
    fn a_callback_can_cancel_the_next_due_timer_and_schedule_again() {
        let queue = Arc::new(TimerQueue::new());
        let other = Arc::new(Mutex::new(None));
        let reenter = Arc::clone(&queue);
        let victim = Arc::clone(&other);
        let finished = Arc::new(AtomicUsize::new(0));
        let mark = Arc::clone(&finished);
        let callback = TimerAction::Callback(Box::new(move || {
            reenter.cancel(victim.lock().unwrap().take().unwrap());
            let nested = TimerAction::Callback(Box::new(move || {
                mark.fetch_add(1, Ordering::Relaxed);
            }));
            reenter.schedule(Duration::ZERO, nested, || {}).unwrap();
        }));
        queue.schedule(Duration::ZERO, callback, || {}).unwrap();
        *other.lock().unwrap() = Some(queue.schedule(Duration::ZERO, never(), || {}).unwrap());
        assert_eq!(queue.fire_due(1), 1);
        assert_eq!(finished.load(Ordering::Relaxed), 0);
        assert_eq!(queue.prepare_wait(None), Some(Duration::ZERO));
        assert_eq!(queue.fire_due(64), 1);
        assert_eq!(finished.load(Ordering::Relaxed), 1);
        assert_eq!(queue.prepare_wait(None), None);
    }

    #[test]
    fn dropping_a_cancelled_callback_can_retire_another_timer() {
        struct CancelOnDrop(Arc<TimerQueue>, TimerToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel(self.1);
            }
        }
        let queue = Arc::new(TimerQueue::new());
        let child = queue.schedule(Duration::ZERO, never(), || {}).unwrap();
        let guard = CancelOnDrop(Arc::clone(&queue), child);
        let callback = TimerAction::Callback(Box::new(move || drop(guard)));
        let parent = queue.schedule(Duration::ZERO, callback, || {}).unwrap();
        queue.cancel(parent);
        assert_eq!(queue.prepare_wait(None), None);
    }

    #[test]
    fn timer_deadlines_are_stable_on_ties_and_do_not_wrap() {
        let queue = TimerQueue::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut timers = queue.lock();
        timers.deadlines.next_id = u64::MAX - 3;
        drop(timers);
        for value in 0..3 {
            let result = calls.clone();
            let action =
                TimerAction::Callback(Box::new(move || result.lock().unwrap().push(value)));
            queue.schedule(Duration::MAX, action, || {}).unwrap();
        }
        assert!(queue.schedule(Duration::ZERO, never(), || {}).is_err());
        assert!(
            queue
                .lock()
                .deadlines
                .take_due(Duration::MAX - Duration::from_nanos(1))
                .is_none()
        );
        for _ in 0..3 {
            let action = queue.lock().deadlines.take_due(Duration::MAX);
            let Some(TimerAction::Callback(cb)) = action else {
                panic!("missing tied timer")
            };
            cb();
        }
        assert_eq!(*calls.lock().unwrap(), vec![0, 1, 2]);
        assert_eq!(queue.prepare_wait(None), None);
    }

    // Wait until the reactor has committed to sleep. An earlier deadline
    // must now interrupt either the system call or its preparation.
    #[cfg(not(miri))]
    pub(crate) fn check_timer_handoff(
        poller: &crate::sched::poller_kqueue::KqueuePoller,
        queue: &TimerQueue,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let long = poller
            .schedule_callback_timer(
                Duration::from_secs(60),
                Box::new(|| panic!("cancelled timer fired")),
            )
            .unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let end = Instant::now() + Duration::from_secs(3);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !matches!(queue.lock().wait, Wait::Until(_)) {
                    assert!(Instant::now() < end, "reactor did not publish its wait");
                    std::thread::yield_now();
                }
                let started = Instant::now();
                let delay = Duration::from_millis(5);
                let completed = Arc::clone(&done);
                poller
                    .schedule_callback_timer(
                        delay,
                        Box::new(move || {
                            assert!(started.elapsed() >= delay);
                            assert!(!completed.swap(true, Ordering::AcqRel));
                        }),
                    )
                    .unwrap();
                poller.cancel_timer(long);
            });
            while !done.load(Ordering::Acquire) {
                let remaining = end.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "lost the earlier timer");
                poller.poll_once(Some(remaining)).unwrap();
                assert!(Instant::now() < end, "slept until the original timeout");
            }
        });
        poller.cancel_timer(long);
        assert_eq!(queue.prepare_wait(None), None);
    }
}
