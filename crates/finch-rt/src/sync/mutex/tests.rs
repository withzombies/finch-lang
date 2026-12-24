//! Reports about waits, the order of waiting tasks and withdrawal.

use super::*;
use crate::sync::bridge::{FakeClock, run_in_fresh_task};
use crate::sync::diagnostics::DumpThresholds;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

struct Bench {
    diagnostics: Arc<LockDiagnostics>,
    clock: Arc<FakeClock>,
}

impl Bench {
    fn new() -> Self {
        Self {
            diagnostics: Arc::new(LockDiagnostics::new()),
            clock: Arc::new(FakeClock::new(1000)),
        }
    }

    fn mutex(&self) -> Mutex<Vec<u64>> {
        Mutex::with_diagnostics_and_clock(
            Vec::new(),
            Arc::clone(&self.diagnostics),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
        )
    }

    fn dump(&self) -> String {
        self.diagnostics
            .format_task_lock_dump(self.clock.now_ns(), DumpThresholds::default())
    }
}

fn until(ready: impl Fn() -> bool) {
    while !ready() {
        thread::yield_now();
    }
}

fn task(work: impl FnOnce(TaskId) + Send + 'static) -> JoinHandle<()> {
    thread::spawn(|| run_in_fresh_task(work))
}

/// The search for unreachable actors reads the value of a free mutex. The next
/// owner has to tell it, and only that one.
#[test]
fn the_next_owner_takes_the_note() {
    let lock = Bench::new().mutex();
    let core = lock.core();
    assert!(core.note_if_free(8));
    run_in_fresh_task(|_| {
        let grant = lock.lock_at("a.finch:1").unwrap();
        assert!(core.lock_queue().note.is_none());
        assert!(!core.note_if_free(8), "the owner may change the value");
        drop(grant);
    });
    let queue = core.lock_queue();
    assert!(!core.note_if_free(8), "never wait for the queue");
    drop(queue);
    assert!(core.note_if_free(8));
}

/// Holds a mutex from the first message until the second.
fn holder(lock: &Mutex<Vec<u64>>, site: &'static str) -> (JoinHandle<()>, TaskId, Sender<()>) {
    let lock = lock.clone();
    let (ready, owner) = channel();
    let (release, wait): (_, Receiver<()>) = channel();
    let thread = task(move |me| {
        let _grant = lock.lock_at(site).unwrap();
        ready.send(me).unwrap();
        let _ = wait.recv();
    });
    let owner = owner.recv().unwrap();
    (thread, owner, release)
}

#[test]
fn a_free_mutex_leaves_no_record_and_costs_no_registration() {
    let bench = Bench::new();
    let lock = bench.mutex();
    run_in_fresh_task(|_| {
        let grant = lock.lock_at("alone").unwrap();
        assert!(lock.core().lock_queue().record.is_none());
        assert_eq!(bench.dump(), "");
        drop(grant);
    });
    assert!(lock.core().lock_queue().record.is_none());
}

#[test]
fn a_report_names_the_owner_from_before_the_first_wait() {
    let bench = Bench::new();
    let lock = bench.mutex();
    let (thread, owner, release) = holder(&lock, "held.finch:3");
    bench.clock.set_ms(1210);
    let other = lock.clone();
    let waiter = task(move |_| drop(other.lock_at("wait.finch:9").unwrap()));
    until(|| lock.waiter_count() == 1);
    bench.clock.set_ms(1630);
    let id = lock.id();
    let dump = bench.dump();
    assert!(dump.contains(&format!("waiting 420 ms for mutex {id} at wait.finch:9")));
    assert!(dump.contains(&format!(
        "mutex {id}  held 630 ms by task {} at held.finch:3, 1 waiter, oldest wait 420 ms",
        owner.0
    )));
    release.send(()).unwrap();
    waiter.join().unwrap();
    thread.join().unwrap();
    assert_eq!(bench.dump(), "", "every wait has left the registry");
}

#[test]
fn a_report_survives_mutexes_that_are_freed_while_others_wait() {
    // Tasks wait for short-lived mutexes and free them right after. Reports
    // run all the time and must neither touch a freed mutex nor see a cycle.
    let bench = Bench::new();
    let slow = bench.mutex();
    let (thread, _, release) = holder(&slow, "slow");
    let other = slow.clone();
    let waiter = task(move |_| drop(other.lock_at("behind slow").unwrap()));
    until(|| slow.waiter_count() == 1);
    let rounds = if cfg!(miri) { 4 } else { 300 };
    let churn: Vec<_> = (0..2)
        .map(|_| {
            let diagnostics = Arc::clone(&bench.diagnostics);
            let clock = Arc::clone(&bench.clock);
            thread::spawn(move || {
                let bench = Bench { diagnostics, clock };
                for _ in 0..rounds {
                    let lock = bench.mutex();
                    let (thread, _, release) = holder(&lock, "short");
                    let waiter = task(move |_| drop(lock.lock_at("behind short").unwrap()));
                    let _ = release.send(());
                    waiter.join().unwrap();
                    thread.join().unwrap();
                }
            })
        })
        .collect();
    while churn.iter().any(|thread| !thread.is_finished()) {
        assert!(bench.diagnostics.detect_cycles().is_empty());
        assert!(bench.dump().contains("behind slow"));
        thread::yield_now();
    }
    churn.into_iter().for_each(|thread| thread.join().unwrap());
    release.send(()).unwrap();
    waiter.join().unwrap();
    thread.join().unwrap();
    assert_eq!(bench.dump(), "");
}

#[test]
fn waiting_tasks_get_the_mutex_in_order_and_a_cancelled_one_leaves() {
    let bench = Bench::new();
    let lock = bench.mutex();
    let (thread, _, release) = holder(&lock, "first");
    let (ids, arrived) = channel();
    let mut waiters = Vec::new();
    let mut tasks = Vec::new();
    for n in 0..5 {
        let queue = lock.clone();
        let ids = ids.clone();
        waiters.push(task(move |me| {
            ids.send(me).unwrap();
            match queue.lock_at("queue") {
                Ok(_grant) => queue.inner.value.lock().unwrap().push(n),
                Err(error) => {
                    assert_eq!(error, MutexError::Interrupted(Interruption::Cancelled));
                    assert_eq!(n, 2);
                }
            }
        }));
        tasks.push(arrived.recv().unwrap());
        until(|| lock.waiter_count() == n as usize + 1);
    }
    scheduler_hooks().notify_task_interrupted(tasks[2], Interruption::Cancelled);
    until(|| lock.waiter_count() == 4);
    assert_eq!(bench.diagnostics.snapshot().1.len(), 4);
    release.send(()).unwrap();
    waiters
        .into_iter()
        .for_each(|thread| thread.join().unwrap());
    thread.join().unwrap();
    assert_eq!(*lock.inner.value.lock().unwrap(), [0, 1, 3, 4]);
    assert_eq!(lock.owner(), None);
    assert_eq!(bench.dump(), "");
}

#[test]
fn with_locks_reports_the_mutex_it_waits_for_and_the_ones_it_holds() {
    // One task holds the lower mutex through withLocks and waits for the
    // upper one, whose owner waits for the lower one out of order.
    let bench = Bench::new();
    let (low, high) = (bench.mutex(), bench.mutex());
    let (a, b) = (low.clone(), high.clone());
    let (ready, held) = channel();
    let (go, wait) = channel::<()>();
    let wrong = task(move |me| {
        let _high = b.lock_at("wrong.finch:1").unwrap();
        ready.send(me).unwrap();
        wait.recv().unwrap();
        assert!(a.lock_at("wrong.finch:2").is_err());
    });
    let wrong_task = held.recv().unwrap();
    let (a, b) = (low.clone(), high.clone());
    let right = task(move |_| {
        drop(acquire_multi_cores(&[b.core(), a.core()], "right.finch:7").unwrap());
    });
    until(|| high.waiter_count() == 1);
    assert!(bench.diagnostics.detect_cycles().is_empty());
    go.send(()).unwrap();
    until(|| low.waiter_count() == 1);
    until(|| bench.diagnostics.detect_cycles().len() == 1);
    let dump = bench.dump();
    for line in [
        "confirmed wait cycle (2 edges):",
        "wrong.finch:2 -> held by task",
        "right.finch:7 -> held by task",
        "at wrong.finch:1",
        "at right.finch:7",
    ] {
        assert!(dump.contains(line), "missing {line}: {dump}");
    }
    scheduler_hooks().notify_task_interrupted(wrong_task, Interruption::Cancelled);
    wrong.join().unwrap();
    right.join().unwrap();
    assert_eq!(bench.dump(), "");
}
