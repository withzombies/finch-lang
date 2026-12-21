//! A timed wait must leave no permit or stale timer capable of waking
//! the following untimed park. See stress/stacks/java.md.
#![cfg(not(any(miri, kani)))]
#![allow(clippy::expect_used)]

use finch_rt::sched::{
    ParkState, Runtime, RuntimeConfig, TaskHandle, TaskTerminal, WakeDecision, WakeReason,
    current_task, current_worker_index, sleep_current_task, yield_current_task,
};
use finch_rt::sync::{WaitResult, scheduler_hooks};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);
const SCOPE: u64 = 37;

fn wait_until_parked(handle: &TaskHandle) -> u64 {
    let start = Instant::now();
    loop {
        if let ParkState::Parked { generation } = handle.task().park.state() {
            return generation;
        }
        assert!(start.elapsed() < LIMIT, "task failed to park");
        std::thread::yield_now();
    }
}

fn check_repark(runtime: &Runtime, cancel: bool) -> std::io::Result<()> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let sleeper = runtime.spawn(move || {
        let task = current_task().expect("task during sleep");
        let worker = current_worker_index().expect("worker during sleep");
        let duration = if cancel {
            LIMIT
        } else {
            Duration::from_millis(10)
        };
        let expired = sleep_current_task(duration);
        assert_eq!(expired, !cancel);
        if cancel {
            assert!(task.park.consume_targeted_cancel(SCOPE));
        }
        // Retiring the sleep advanced the generation past its timer token.
        let timer = task.park.generation().wrapping_sub(1);
        let hooks = scheduler_hooks();
        let waiter = hooks.create_waiter();
        ready_tx
            .send((timer, waiter, worker))
            .expect("test thread waiting for registration");
        let result = hooks.park_waiter(&waiter, true);
        hooks.retire_waiter(&waiter);
        done_tx
            .send((result, current_worker_index()))
            .expect("test thread waiting for resume");
    })?;

    let cancelled_timer = cancel.then(|| {
        let generation = wait_until_parked(&sleeper);
        runtime.cancel(&sleeper, SCOPE);
        generation
    });
    let (timer, waiter, worker) = ready_rx
        .recv_timeout(LIMIT)
        .expect("sleeper did not register its second wait");
    if let Some(generation) = cancelled_timer {
        assert_eq!(timer, generation);
    }
    let current = wait_until_parked(&sleeper);
    assert_ne!(timer, current);

    // A different green task must actually execute while the first is
    // suspended. With one worker a pinned OS thread would deadlock here.
    let task = sleeper.task().clone();
    let (peer_tx, peer_rx) = mpsc::channel();
    let peer = runtime.spawn(move || {
        let queued = task.park.total_enqueues();
        assert_eq!(
            task.park.wake(timer, WakeReason::TimedOut),
            WakeDecision::IgnoredStale
        );
        assert_eq!(
            task.park.state(),
            ParkState::Parked {
                generation: current
            }
        );
        assert_eq!(task.park.total_enqueues(), queued);
        assert!(scheduler_hooks().wake_waiter(&waiter));
        peer_tx
            .send(current_worker_index().expect("worker running peer"))
            .expect("test thread waiting for peer");
    })?;
    let peer_worker = peer_rx
        .recv_timeout(LIMIT)
        .expect("peer did not run while parked");
    if runtime.worker_count() == 1 {
        assert_eq!(worker, peer_worker);
    }
    assert_eq!(
        done_rx
            .recv_timeout(LIMIT)
            .expect("sleeper did not resume after valid wake"),
        (WaitResult::Woken, Some(worker))
    );
    assert!(!scheduler_hooks().wake_waiter(&waiter));
    for task in [sleeper, peer] {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        assert_eq!(task.terminal_count(), 1);
    }
    Ok(())
}

fn check_early_wake(runtime: &Runtime) -> std::io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let handle = runtime.spawn(move || {
        let hooks = scheduler_hooks();
        // A bridge waiter can be signalled before the scheduler enters
        // Parking. Yielding here must preserve the recorded reply.
        let early = hooks.create_waiter();
        assert!(hooks.wake_waiter(&early));
        yield_current_task();
        let reply = hooks.park_waiter(&early, true);
        hooks.retire_waiter(&early);
        let next = hooks.create_waiter();
        assert!(!hooks.wake_waiter(&early));
        assert!(hooks.wake_waiter(&next));
        let second = hooks.park_waiter(&next, true);
        hooks.retire_waiter(&next);
        tx.send((reply, second))
            .expect("host waiting for early wakes");
    })?;
    assert_eq!(
        rx.recv_timeout(LIMIT).expect("lost a wake across yield"),
        (WaitResult::Woken, WaitResult::Woken)
    );
    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    Ok(())
}

#[test]
fn park_after_expired_or_cancelled_timer_allows_other_tasks_to_run() -> std::io::Result<()> {
    for workers in [1, 2] {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: workers,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        assert_eq!(runtime.worker_count(), workers);
        check_early_wake(&runtime)?;
        for cancel in [false, true] {
            check_repark(&runtime, cancel)?;
        }
        runtime.shutdown();
    }
    Ok(())
}
