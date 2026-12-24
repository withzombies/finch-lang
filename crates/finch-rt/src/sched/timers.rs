//! The kqueue, epoll and io_uring reactors can sleep until the next deadline.
//! Inserting or cancelling a later timer needs no kernel registration.
//! Timer callbacks may themselves add or cancel timers.

use super::park::WakeReason;
use super::poller::{EnqueueCallback, PollError, RegisteredWaiter, TimerAction, TimerToken};
use crate::sched::task::Task;
use crate::sharded::Padded;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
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

/// A reactor publishes its wait before it reads the first deadlines.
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

/// Threads that set timers at the same time use different lanes.
const LANES: usize = 16;
/// The last identifier of one lane. A token also names the lane.
const LAST_ID: u64 = u64::MAX / LANES as u64 - 1;
/// No deadline, or a reactor that has not computed its wait yet.
const NEVER: u64 = u64::MAX;

#[derive(Default)]
struct Lane {
    deadlines: Mutex<Deadlines<TimerAction>>,
    /// The earliest deadline, or [`NEVER`]. Written under the lock.
    next: AtomicU64,
}

/// Later than any real deadline still sorts before [`NEVER`].
fn nanos(at: Duration) -> u64 {
    u64::try_from(at.as_nanos()).map_or(NEVER - 1, |ns| ns.min(NEVER - 1))
}

struct LaneGuard<'a> {
    lane: &'a Lane,
    deadlines: MutexGuard<'a, Deadlines<TimerAction>>,
}

impl Drop for LaneGuard<'_> {
    fn drop(&mut self) {
        let next = self.deadlines.earliest().map_or(NEVER, nanos);
        if self.lane.next.load(Ordering::Relaxed) != next {
            self.lane.next.store(next, Ordering::SeqCst);
        }
    }
}

impl Lane {
    fn lock(&self) -> LaneGuard<'_> {
        LaneGuard {
            lane: self,
            deadlines: self.deadlines.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }
}

/// Tasks add and cancel deadlines in the lane of their thread. The reactor
/// looks at the first deadline of every lane.
///
/// Before the reactor reads the lanes it announces a wait without end. A task
/// first publishes its deadline and then reads the announcement. All of these
/// accesses are sequentially consistent, so either the reactor finds the
/// deadline or the task finds the announcement and settles the rest under the
/// lock of `wait`.
pub(super) struct TimerQueue {
    // Relative durations remain comparable even when the requested
    // delay is too large to add to a platform Instant.
    start: Instant,
    lanes: [Padded<Lane>; LANES],
    wait: Mutex<Wait>,
    /// Only an earlier deadline has to look at `wait`. Zero while awake.
    wait_until: AtomicU64,
}

impl TimerQueue {
    pub(super) fn new() -> Self {
        let lanes: [Padded<Lane>; LANES] = Default::default();
        for lane in &lanes {
            lane.next.store(NEVER, Ordering::Relaxed);
        }
        Self {
            start: Instant::now(),
            lanes,
            wait: Mutex::default(),
            wait_until: AtomicU64::new(0),
        }
    }

    /// The lane of the calling thread.
    fn own_lane() -> usize {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static LANE: usize = NEXT.fetch_add(1, Ordering::Relaxed) % LANES;
        }
        LANE.with(|lane| *lane)
    }

    fn lock_wait(&self) -> MutexGuard<'_, Wait> {
        self.wait.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn schedule(
        &self,
        delay: Duration,
        action: TimerAction,
        wake: impl FnOnce(),
    ) -> Result<TimerToken, PollError> {
        let at = self.start.elapsed().saturating_add(delay);
        let index = Self::own_lane();
        let mut lane = self.lanes[index].lock();
        let inserted = if lane.deadlines.next_id < LAST_ID {
            lane.deadlines.insert(at, action)
        } else {
            Err(action)
        };
        drop(lane);
        let id = match inserted {
            Ok(id) => id * LANES as u64 + index as u64,
            Err(action) => {
                drop(action);
                return Err(std::io::Error::from_raw_os_error(libc::EOVERFLOW).into());
            }
        };
        if nanos(at) <= self.wait_until.load(Ordering::SeqCst) {
            let interrupt = {
                let mut wait = self.lock_wait();
                let interrupt = wait.interrupt_for(at);
                if interrupt {
                    self.wait_until.store(0, Ordering::SeqCst);
                }
                interrupt
            };
            if interrupt {
                wake();
            }
        }
        Ok(TimerToken { id })
    }

    pub(super) fn schedule_callback(
        &self,
        duration: Duration,
        callback: Box<dyn FnOnce() + Send + 'static>,
        wake: impl FnOnce(),
    ) -> Result<TimerToken, PollError> {
        self.schedule(duration, TimerAction::Callback(callback), wake)
    }

    pub(super) fn schedule_waiter(
        &self,
        duration: Duration,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
        wake: impl FnOnce(),
    ) -> Result<TimerToken, PollError> {
        let waiter = RegisteredWaiter {
            task,
            wait_gen,
            on_enqueue,
        };
        self.schedule(duration, TimerAction::Wake(waiter), wake)
    }

    pub(super) fn cancel(&self, token: TimerToken) {
        // Removing a timer can only postpone the next deadline. A poll
        // already in progress may return early once. Drop captures after
        // unlocking, since a destructor can cancel a second timer.
        let lane = &self.lanes[(token.id % LANES as u64) as usize];
        let removed = lane.lock().deadlines.take(token.id / LANES as u64);
        drop(removed);
    }

    /// The lane with the earliest deadline, and that deadline.
    fn first(&self) -> (u64, &Lane) {
        let mut first = (NEVER, &*self.lanes[0]);
        for lane in &self.lanes {
            let next = lane.next.load(Ordering::SeqCst);
            if next < first.0 {
                first = (next, lane);
            }
        }
        first
    }

    pub(super) fn prepare_wait(&self, timeout: Option<Duration>) -> Option<Duration> {
        // A task that sees the announcement waits here for the real plan.
        let mut wait = self.lock_wait();
        self.wait_until.store(NEVER, Ordering::SeqCst);
        let (next, _) = self.first();
        let now = self.start.elapsed();
        let next = (next != NEVER).then(|| Duration::from_nanos(next));
        *wait = Wait::prepare(next, now, timeout);
        let until = match *wait {
            Wait::Awake => 0,
            Wait::Until(at) => nanos(at),
            Wait::Indefinite => NEVER,
        };
        self.wait_until.store(until, Ordering::SeqCst);
        wait.remaining(now)
    }

    /// The earliest action of all lanes that is due at `now`.
    fn take_due(&self, now: Duration) -> Option<TimerAction> {
        loop {
            let (next, lane) = self.first();
            if next > nanos(now) {
                return None;
            }
            // Its task may have cancelled that timer in the meantime.
            let action = lane.lock().deadlines.take_due(now);
            if action.is_some() {
                return action;
            }
        }
    }

    pub(super) fn fire_due(&self, limit: usize) -> usize {
        let mut fired = 0;
        // Bound each pass just like descriptor delivery. Pop one at a
        // time so a callback can still cancel the next due timer.
        while fired < limit {
            // A callback can take long enough for the next timer to
            // become ready. Avoid a zero-time kernel poll between them.
            let Some(action) = self.take_due(self.start.elapsed()) else {
                break;
            };
            match action {
                TimerAction::Wake(waiter) => {
                    waiter.deliver(WakeReason::TimedOut);
                }
                TimerAction::Callback(callback) => callback(),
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

    fn lane(queue: &TimerQueue) -> LaneGuard<'_> {
        queue.lanes[TimerQueue::own_lane()].lock()
    }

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
        assert!(lane(&queue).deadlines.actions.is_empty());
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
        let mut timers = lane(&queue);
        timers.deadlines.next_id = LAST_ID - 3;
        drop(timers);
        for value in 0..3 {
            let result = calls.clone();
            let action =
                TimerAction::Callback(Box::new(move || result.lock().unwrap().push(value)));
            queue.schedule(Duration::MAX, action, || {}).unwrap();
        }
        assert!(queue.schedule(Duration::ZERO, never(), || {}).is_err());
        assert!(
            lane(&queue)
                .deadlines
                .take_due(Duration::MAX - Duration::from_nanos(1))
                .is_none()
        );
        for _ in 0..3 {
            let action = lane(&queue).deadlines.take_due(Duration::MAX);
            let Some(TimerAction::Callback(cb)) = action else {
                panic!("missing tied timer")
            };
            cb();
        }
        assert_eq!(*calls.lock().unwrap(), vec![0, 1, 2]);
        assert_eq!(queue.prepare_wait(None), None);
    }

    #[test]
    fn a_reactor_never_sleeps_past_a_deadline_from_another_thread() {
        // Each round races one insertion against the start of a wait. If the
        // reactor missed the deadline, the insertion must have woken it.
        let queue = TimerQueue::new();
        let rounds = if cfg!(miri) { 100 } else { 20_000 };
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            let (tell, told) = std::sync::mpsc::channel();
            let (queue, start) = (&queue, &start);
            threads.spawn(move || {
                for _ in 0..rounds {
                    start.wait();
                    let mut woken = false;
                    let delay = Duration::from_secs(60);
                    let timer = queue.schedule(delay, never(), || woken = true).unwrap();
                    tell.send((timer, woken)).unwrap();
                }
            });
            for _ in 0..rounds {
                start.wait();
                let sleep = queue.prepare_wait(None);
                let (timer, woken) = told.recv().unwrap();
                assert!(sleep.is_some() || woken, "slept without end");
                queue.cancel(timer);
                assert_eq!(
                    queue.prepare_wait(Some(Duration::ZERO)),
                    Some(Duration::ZERO)
                );
            }
        });
    }

    #[test]
    fn deadlines_from_several_threads_fire_in_order() {
        let queue = TimerQueue::new();
        let fired = Arc::new(Mutex::new(Vec::new()));
        std::thread::scope(|threads| {
            for n in 0..6_u64 {
                let (queue, fired) = (&queue, Arc::clone(&fired));
                threads.spawn(move || {
                    let note = Box::new(move || fired.lock().unwrap().push(n));
                    let delay = Duration::from_secs(60_000 - 10_000 * n);
                    let action = TimerAction::Callback(note);
                    queue.schedule(delay, action, || {}).unwrap();
                });
            }
        });
        let run_until = |seconds| {
            while let Some(action) = queue.take_due(Duration::from_secs(seconds)) {
                let TimerAction::Callback(callback) = action else {
                    panic!("only callbacks were set")
                };
                callback();
            }
        };
        run_until(35_000);
        assert_eq!(*fired.lock().unwrap(), [5, 4, 3]);
        run_until(70_000);
        assert_eq!(*fired.lock().unwrap(), [5, 4, 3, 2, 1, 0]);
    }

    // Wait until the reactor has committed to sleep. An earlier deadline
    // must now interrupt either the system call or its preparation.
    #[cfg(not(miri))]
    pub(crate) fn check_timer_handoff(
        poller: &crate::sched::poller::PlatformPoller,
        queue: &TimerQueue,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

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
                while !matches!(*queue.lock_wait(), Wait::Until(_)) {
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
