//! Timers for Rust callers outside a running Finch scheduler.
//! The normal green-thread path uses the reactor on its own worker set.

use super::{TimerHandle, run_timer_callback};
use crate::sched::timers::Deadlines;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type Callback = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct State {
    deadlines: Deadlines<Callback>,
    running: bool,
}

pub(super) struct HostTimers {
    epoch: Instant,
    state: Mutex<State>,
    changed: Condvar,
}

impl HostTimers {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    pub(super) fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    pub(super) fn schedule(self: &Arc<Self>, deadline_ns: u64, callback: Callback) -> TimerHandle {
        let at = Duration::from_nanos(deadline_ns);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.deadlines.earliest();
        // The bridge reserves bit 63 for timers owned by the native reactor.
        let Ok(id @ 1..=0x7fff_ffff_ffff_ffff) = state.deadlines.insert(at, callback) else {
            eprintln!("finch runtime fatal: exhausted host timer handles");
            std::process::abort();
        };
        if !state.running {
            state.running = true;
            drop(state);
            let timers = Arc::clone(self);
            if let Err(err) = thread::Builder::new()
                .name("finch-rt-timer".to_string())
                .spawn(move || timers.run())
            {
                eprintln!("finch runtime fatal: cannot start host timer thread: {err}");
                std::process::abort();
            }
        } else if previous.is_none_or(|first| at < first) {
            self.changed.notify_one();
        }
        TimerHandle(id)
    }

    pub(super) fn cancel(&self, handle: TimerHandle) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let removed = state.deadlines.take(handle.0);
        if removed.is_some() && state.deadlines.earliest().is_none() {
            // A worker waiting on a distant deadline can retire now.
            self.changed.notify_one();
        }
        drop(state);
        // A captured value can cancel another timer in its destructor.
        drop(removed);
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(first) = state.deadlines.earliest() {
            let now = self.epoch.elapsed();
            if let Some(callback) = state.deadlines.take_due(now) {
                drop(state);
                run_timer_callback(callback);
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            } else {
                (state, _) = self
                    .changed
                    .wait_timeout(state, first.saturating_sub(now))
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        // Publish retirement while still holding the insertion lock. An
        // arriving timer either keeps this worker alive or starts a new one.
        state.running = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::bridge::{
        CURRENT_TASK_ID, Interruption, SchedulerHooks, default_scheduler_hooks, run_in_fresh_task,
    };
    use std::sync::mpsc;

    fn receive<T>(rx: &mpsc::Receiver<T>) -> T {
        if cfg!(miri) {
            // Miri detects deadlock itself. A Darwin timed receive reads
            // CLOCK_REALTIME, which is unavailable under isolation.
            rx.recv().unwrap()
        } else {
            rx.recv_timeout(Duration::from_secs(5)).unwrap()
        }
    }

    // Keep a due callback active until every future timer is cancelled.
    // This fixes the interleaving and allows isolated Miri to exercise
    // cancellation without Darwin's wall-clock pthread_cond_timedwait.
    fn hold_worker(timers: &Arc<HostTimers>) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        timers.schedule(
            0,
            Box::new(move || {
                let _ = rx.recv();
            }),
        );
        tx
    }

    // A panic in a timer is isolated. Check cancellation on the test thread.
    fn late_timer(timers: &Arc<HostTimers>) -> (TimerHandle, mpsc::Receiver<()>) {
        let (send, recv) = mpsc::channel();
        let handle = timers.schedule(60_000_000_000, Box::new(move || send.send(()).unwrap()));
        (handle, recv)
    }

    fn wait_for_exit(timers: &Arc<HostTimers>) {
        let start = Instant::now();
        while Arc::strong_count(timers) > 1 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "idle timer thread retained the queue"
            );
            thread::yield_now();
        }
        let state = timers.state.lock().unwrap();
        assert!(!state.running);
        assert_eq!(state.deadlines.earliest(), None);
    }

    #[test]
    fn last_cancellation_retires_the_worker_and_a_new_deadline_restarts_it() {
        let timers = HostTimers::new();
        let running = hold_worker(&timers);
        let (late, fired) = late_timer(&timers);
        timers.cancel(late);
        drop(running);
        wait_for_exit(&timers);
        assert_eq!(fired.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        let (send, recv) = mpsc::channel();
        let current = timers.schedule(0, Box::new(move || send.send(42).unwrap()));
        assert_ne!(current, late);
        timers.cancel(late);
        assert_eq!(receive(&recv), 42);
        wait_for_exit(&timers);
    }

    #[cfg(not(miri))]
    #[test]
    fn earlier_deadline_interrupts_an_os_wait() {
        let timers = HostTimers::new();
        let (late, fired) = late_timer(&timers);
        let (tx, rx) = mpsc::channel();
        let early = timers.now_ns() + 5_000_000;
        timers.schedule(early, Box::new(move || tx.send(()).unwrap()));
        receive(&rx);
        assert!(timers.now_ns() >= early);
        timers.cancel(late);
        wait_for_exit(&timers);
        assert_eq!(fired.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn deadlines_added_as_the_last_callback_returns_are_not_stranded() {
        let timers = HostTimers::new();
        let (send, recv) = mpsc::channel();
        for i in 0..if cfg!(miri) { 4 } else { 128 } {
            let notify = send.clone();
            let host = Arc::clone(&timers);
            timers.schedule(
                0,
                Box::new(move || {
                    // Reenter the same queue without blocking its consumer.
                    host.schedule(0, Box::new(move || notify.send(i).unwrap()));
                }),
            );
            // Submit the next timer as soon as the callback runs. A new
            // worker may be needed if this one has already retired.
            assert_eq!(receive(&recv), i);
        }
        wait_for_exit(&timers);
        assert!(recv.try_recv().is_err());
    }

    #[test]
    fn a_panicking_timer_cannot_strand_queued_or_future_callbacks() {
        struct Reenter(Arc<HostTimers>, mpsc::Sender<&'static str>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                let send = self.1.clone();
                self.0
                    .schedule(0, Box::new(move || send.send("reentered").unwrap()));
                panic!("panic while dropping the original payload");
            }
        }

        let timers = HostTimers::new();
        let running = hold_worker(&timers);
        let (send, recv) = mpsc::channel();
        let payload = Reenter(Arc::clone(&timers), send.clone());
        timers.schedule(0, Box::new(move || std::panic::panic_any(payload)));
        let queued = send.clone();
        timers.schedule(0, Box::new(move || queued.send("queued").unwrap()));
        drop(running);
        assert_eq!(receive(&recv), "queued");
        assert_eq!(receive(&recv), "reentered");
        wait_for_exit(&timers);

        timers.schedule(0, Box::new(move || send.send("restarted").unwrap()));
        assert_eq!(receive(&recv), "restarted");
        wait_for_exit(&timers);
    }

    #[test]
    fn callbacks_retire_their_waiters_and_cannot_cancel_the_next_callback() {
        let timers = HostTimers::new();
        let running = hold_worker(&timers);
        let hooks = default_scheduler_hooks();
        let (send, recv) = mpsc::channel();
        for panic_after in [true, false] {
            let send = send.clone();
            timers.schedule(
                0,
                Box::new(move || {
                    let waiter = hooks.create_waiter();
                    send.send((waiter, hooks.check_interruption(), hooks.is_cancel_masked()))
                        .unwrap();
                    hooks.notify_task_interrupted(waiter.task_id, Interruption::Cancelled);
                    hooks.set_cancel_masked(true);
                    if panic_after {
                        panic!("interrupted timer");
                    }
                }),
            );
        }
        drop(running);
        let first = receive(&recv);
        let second = receive(&recv);
        wait_for_exit(&timers);

        assert_ne!(first.0.task_id, second.0.task_id);
        for (waiter, signal, masked) in [first, second] {
            assert_eq!(signal, None);
            assert!(!masked);
            assert!(!hooks.wake_waiter(&waiter));
            assert!(hooks.lookup_tcb(waiter.task_id).is_none());
            hooks.notify_task_interrupted(waiter.task_id, Interruption::Cancelled);
            assert!(hooks.lookup_tcb(waiter.task_id).is_none());
        }
    }

    #[test]
    fn a_plain_callback_needs_no_registration_and_preserves_the_callers_task() {
        run_in_fresh_task(|parent| {
            let hooks = default_scheduler_hooks();
            hooks.notify_task_interrupted(parent, Interruption::Cancelled);
            let (send, recv) = mpsc::channel();
            run_timer_callback(Box::new(move || send.send(CURRENT_TASK_ID.get()).unwrap()));
            assert_eq!(receive(&recv), None);
            assert_eq!(hooks.current_task_id(), parent);
            assert_eq!(hooks.check_interruption(), Some(Interruption::Cancelled));
        });
    }

    #[test]
    fn a_cancelled_capture_can_cancel_the_last_timer() {
        struct Cancel(Arc<HostTimers>, TimerHandle);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.cancel(self.1);
            }
        }
        let timers = HostTimers::new();
        let running = hold_worker(&timers);
        let (first, fired) = late_timer(&timers);
        let guard = Cancel(Arc::clone(&timers), first);
        let second = timers.schedule(90_000_000_000, Box::new(move || drop(guard)));
        timers.cancel(second);
        drop(running);
        wait_for_exit(&timers);
        assert_eq!(fired.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
