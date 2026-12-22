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

#[test]
fn a_free_mutex_with_a_woken_waiter_gets_no_note() {
    let lock = Bench::new().mutex();
    let (thread, _, release) = holder(&lock, "first.finch:1");
    let (other, (woken, wake), (go, wait)) = (lock.clone(), channel(), channel::<()>());
    let waiter = task(move |_| {
        let stop = move || {
            woken.send(()).unwrap();
            wait.recv().unwrap();
        };
        let core = other.core();
        core.lock_at_with_hooks("next.finch:1", || {}, stop)
            .unwrap();
        core.unlock();
    });
    until(|| lock.core().waiter_count() == 1);
    release.send(()).unwrap();
    wake.recv().unwrap();
    assert_eq!(lock.core().owner(), None);
    assert!(
        !lock.core().note_if_free(8),
        "the waiter does not look for a note"
    );
    go.send(()).unwrap();
    waiter.join().unwrap();
    thread.join().unwrap();
    assert!(lock.core().note_if_free(8));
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

/// Waits for the mutex and stops after the first wake, before it looks.
struct Late {
    thread: JoinHandle<()>,
    task: TaskId,
    woken: Receiver<()>,
    go: Sender<()>,
}

fn late(lock: &Mutex<Vec<u64>>, site: &'static str, then: impl FnOnce() + Send + 'static) -> Late {
    let lock = lock.clone();
    let (ids, id) = channel();
    let (tell, woken) = channel();
    let (go, wait) = channel::<()>();
    let before = lock.waiter_count();
    let queue = lock.clone();
    let thread = task(move |me| {
        ids.send(me).unwrap();
        let pause = move || {
            tell.send(()).unwrap();
            wait.recv().unwrap();
        };
        queue.core().lock_at_with_hooks(site, || {}, pause).unwrap();
        then();
        queue.core().unlock();
    });
    let task = id.recv().unwrap();
    until(|| lock.waiter_count() == before + 1);
    Late {
        thread,
        task,
        woken,
        go,
    }
}

#[test]
fn a_running_task_goes_first_only_until_the_oldest_wait_is_long() {
    let bench = Bench::new();
    let lock = bench.mutex();
    run_in_fresh_task(|me| {
        let core = lock.core();
        core.lock_at("first").unwrap();
        let waiter = late(&lock, "queue.finch:4", || {});
        core.unlock();
        waiter.woken.recv().unwrap();
        // The waiter is awake and has not looked yet. The mutex is free.
        assert_eq!((lock.owner(), lock.waiter_count()), (None, 1));
        core.lock_at("again").unwrap();
        assert_eq!(lock.owner(), Some(me));
        bench.clock.advance_ns(PATIENCE_NS - 1);
        core.unlock();
        assert_eq!((lock.owner(), lock.waiter_count()), (None, 1));

        core.lock_at("too often").unwrap();
        bench.clock.advance_ns(1);
        core.unlock();
        assert_eq!((lock.owner(), lock.waiter_count()), (Some(waiter.task), 0));
        waiter.go.send(()).unwrap();
        waiter.thread.join().unwrap();
    });
    assert_eq!(lock.owner(), None);
    assert_eq!(bench.dump(), "");
}

#[test]
fn a_waiter_that_finds_the_mutex_taken_keeps_its_place_and_its_start() {
    let bench = Bench::new();
    let lock = bench.mutex();
    run_in_fresh_task(|_| {
        let core = lock.core();
        core.lock_at("first").unwrap();
        let waiter = late(&lock, "queue.finch:4", || {});
        let other = lock.clone();
        let behind = task(move |_| drop(other.lock_at("behind.finch:5").unwrap()));
        until(|| lock.waiter_count() == 2);
        core.unlock();
        waiter.woken.recv().unwrap();
        core.lock_at("again.finch:6").unwrap();
        waiter.go.send(()).unwrap();
        until(|| !core.lock_queue().called);
        bench.clock.advance_ms(7);
        assert!(bench.dump().contains("waiting 7 ms"));
        assert!(bench.dump().contains("2 waiters, oldest wait 7 ms"));
        assert!(bench.dump().contains("at again.finch:6"));
        core.unlock();
        waiter.thread.join().unwrap();
        behind.join().unwrap();
    });
    assert_eq!(bench.dump(), "");
}

#[test]
fn a_cancelled_waiter_passes_a_free_mutex_on() {
    let bench = Bench::new();
    let lock = bench.mutex();
    run_in_fresh_task(|_| {
        let core = lock.core();
        core.lock_at("first").unwrap();
        let first = late(&lock, "cancelled", || {});
        let second = late(&lock, "behind", || {});
        core.unlock();
        first.woken.recv().unwrap();
        scheduler_hooks().notify_task_interrupted(first.task, Interruption::Cancelled);
        assert!(second.woken.try_recv().is_err());
        first.go.send(()).unwrap();
        first.thread.join().unwrap();
        second.woken.recv().unwrap();
        second.go.send(()).unwrap();
        second.thread.join().unwrap();
    });
    assert_eq!(lock.owner(), None);
}

#[test]
fn a_cycle_through_a_woken_task_is_reported_only_once_the_mutex_is_taken() {
    // `slow` holds `low` and is awake to take `high`, which is free. The
    // current task waits for `low`. This is no cycle until it takes `high`.
    let bench = Bench::new();
    let (low, high) = (bench.mutex(), bench.mutex());
    let (holder, _, release) = holder(&high, "before");
    let (a, b) = (low.clone(), high.clone());
    let (tell, woken) = channel();
    let (go, wait) = channel::<()>();
    let slow = task(move |_| {
        let _low = a.lock_at("slow.finch:1").unwrap();
        let pause = move || {
            tell.send(()).unwrap();
            wait.recv().unwrap();
        };
        b.core()
            .lock_at_with_hooks("slow.finch:2", || {}, pause)
            .unwrap();
        b.core().unlock();
    });
    until(|| high.waiter_count() == 1);
    release.send(()).unwrap();
    holder.join().unwrap();
    woken.recv().unwrap();

    let (a, b) = (low.clone(), high.clone());
    let early = task(move |_| drop(a.lock_at("harmless.finch:3").unwrap()));
    until(|| low.waiter_count() == 1);
    assert!(bench.diagnostics.detect_cycles().is_empty());

    let a = low.clone();
    let fast = task(move |_| {
        let _high = b.lock_at("fast.finch:1").unwrap();
        assert!(a.lock_at("fast.finch:2").is_err());
    });
    until(|| low.waiter_count() == 2);
    // The woken task has not run, but it can only find `high` taken.
    let cycles = bench.diagnostics.detect_cycles();
    assert_eq!(cycles.len(), 1);
    let sites = |edge: &crate::sync::diagnostics::CycleEdge| (edge.wait_site, edge.hold_site);
    let mut edges: Vec<_> = cycles[0].edges.iter().map(sites).collect();
    edges.sort_unstable();
    let closing = ("fast.finch:2", "slow.finch:1");
    assert_eq!(edges, [closing, ("slow.finch:2", "fast.finch:1")]);
    let owner = high.owner().unwrap();
    scheduler_hooks().notify_task_interrupted(owner, Interruption::Cancelled);
    go.send(()).unwrap();
    for thread in [fast, slow, early] {
        thread.join().unwrap();
    }
    assert_eq!(bench.dump(), "");
}

#[test]
fn with_locks_gets_every_mutex_while_running_tasks_retake_them() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let locks = [Mutex::new(0), Mutex::new(0), Mutex::new(0)];
    let stop = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = locks
        .iter()
        .map(|lock| {
            let (lock, stop) = (lock.clone(), Arc::clone(&stop));
            task(move |_| {
                while !stop.load(Ordering::Relaxed) {
                    drop(lock.lock_at("busy").unwrap());
                }
            })
        })
        .collect();
    run_in_fresh_task(|_| {
        for _ in 0..if cfg!(miri) { 2 } else { 50 } {
            let cores = [locks[2].core(), locks[0].core(), locks[1].core()];
            drop(acquire_multi_cores(&cores, "all").unwrap());
        }
    });
    stop.store(true, Ordering::Relaxed);
    busy.into_iter().for_each(|thread| thread.join().unwrap());
}

/// Every order in which three tasks ask, wake, look and leave. The steps are
/// whole turns of the queue lock, with the decision that `unlock` makes.
mod orders {
    use super::super::{Handoff, PATIENCE_NS};
    use std::collections::{HashSet, VecDeque};

    const TASKS: usize = 3;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum At {
        Ask,
        Parked,
        Owner,
        Done,
    }

    #[derive(Clone, PartialEq, Eq, Hash)]
    struct State {
        owner: Option<usize>,
        queue: VecDeque<usize>,
        called: bool,
        awake: [bool; TASKS],
        at: [At; TASKS],
        turns: [u8; TASKS],
    }

    fn next(s: &State, me: usize, old: bool, forget: bool) -> Option<State> {
        let mut n = s.clone();
        match s.at[me] {
            At::Ask if s.owner.is_none() => (n.owner, n.at[me]) = (Some(me), At::Owner),
            At::Ask => {
                n.queue.push_back(me);
                n.at[me] = At::Parked;
            }
            At::Parked if !s.awake[me] => return None,
            At::Parked => {
                n.awake[me] = false;
                let first = s.queue.front() == Some(&me);
                n.called &= !first || forget;
                if !s.queue.contains(&me) {
                    n.at[me] = At::Owner;
                } else if first && s.owner.is_none() {
                    n.queue.pop_front();
                    (n.owner, n.at[me]) = (Some(me), At::Owner);
                }
            }
            At::Owner => {
                n.owner = None;
                n.turns[me] -= 1;
                n.at[me] = if n.turns[me] == 0 { At::Done } else { At::Ask };
                if let Some(&first) = s.queue.front() {
                    let choice = Handoff::choose(if old { PATIENCE_NS } else { 0 }, s.called);
                    n.called = choice != Handoff::Assign;
                    if choice == Handoff::Assign {
                        n.queue.pop_front();
                        n.owner = Some(first);
                    }
                    n.awake[first] |= choice != Handoff::Coming;
                }
            }
            At::Done => return None,
        }
        Some(n)
    }

    /// Whether some order leaves a task waiting for ever.
    fn strands(forget: bool) -> bool {
        let mut stack = vec![State {
            owner: None,
            queue: VecDeque::new(),
            called: false,
            awake: [false; TASKS],
            at: [At::Ask; TASKS],
            turns: [2; TASKS],
        }];
        let mut seen = HashSet::new();
        while let Some(state) = stack.pop() {
            let owners = state.at.iter().filter(|at| **at == At::Owner).count();
            assert!(owners <= 1, "two tasks own the mutex");
            if !forget && state.owner.is_none() && !state.queue.is_empty() {
                assert!(state.called, "a free mutex and nobody is coming");
            }
            let mut stuck = true;
            for me in 0..TASKS {
                for old in [false, true] {
                    if let Some(next) = next(&state, me, old, forget) {
                        stuck = false;
                        if seen.insert(next.clone()) {
                            stack.push(next);
                        }
                    }
                }
            }
            if stuck && state.at != [At::Done; TASKS] {
                return true;
            }
        }
        false
    }

    // Miri would take hours and there is no unsafe code to check here.
    #[cfg_attr(miri, ignore)]
    #[test]
    fn no_order_leaves_a_task_waiting_for_a_free_mutex() {
        assert!(!strands(false));
        assert!(strands(true), "a waiter that forgets to clear its call");
    }
}
