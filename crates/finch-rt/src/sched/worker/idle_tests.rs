//! Every order of the steps that put a worker to sleep and wake it again.
//!
//! The model follows [`super::RuntimeInner::wake_idle_worker`], `end_search`
//! and `WorkerSlot::wait_if_idle`, one shared access at a time. All of them
//! are sequentially consistent, so interleaving the steps covers every run.
//! A worker never returns from the task it starts. Each task then needs a
//! worker of its own, and a lost wake leaves one in the queue.

use std::collections::HashSet;

const WORKERS: usize = 2;
const PRODUCERS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Step {
    /// Publish a task. Only producers do this.
    Publish,
    AnyAsleep,
    TakePlace,
    Wake(usize),
    GiveBack,
    LookAgain,
    EndSearch,
    Announce,
    LastLook,
    Asleep,
    Take,
    PassOn,
    Startable,
    Done,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct State {
    unstarted: usize,
    searching: usize,
    asleep: [bool; WORKERS],
    sleeping: [bool; WORKERS],
    /// From the announcement to the wait the worker holds its sleep lock.
    locked: [bool; WORKERS],
    searches: [bool; WORKERS],
    /// Workers first, then producers.
    at: [Step; WORKERS + PRODUCERS],
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Give back the place as searcher without another look.
    NoSecondLook,
    /// Look for work before announcing the sleep.
    LateAnnouncement,
    /// Start a task without waking the next worker.
    NoPassOn,
}

fn step(s: &State, who: usize, fault: Fault) -> Option<State> {
    let mut n = s.clone();
    let end_search = |n: &mut State| {
        if n.searches[who] {
            n.searches[who] = false;
            n.searching -= 1;
        }
    };
    n.at[who] = match s.at[who] {
        Step::Publish => {
            n.unstarted += 1;
            Step::AnyAsleep
        }
        Step::AnyAsleep if s.asleep.contains(&true) => Step::TakePlace,
        Step::AnyAsleep => Step::Done,
        Step::TakePlace if s.searching == 0 => {
            n.searching = 1;
            Step::Wake(0)
        }
        Step::TakePlace => Step::Done,
        Step::Wake(w) if w == WORKERS => Step::GiveBack,
        Step::Wake(w) if !s.asleep[w] => Step::Wake(w + 1),
        Step::Wake(w) if s.locked[w] => return None,
        Step::Wake(w) if s.sleeping[w] => {
            (n.sleeping[w], n.asleep[w], n.searches[w]) = (false, false, true);
            Step::Done
        }
        Step::Wake(w) => Step::Wake(w + 1),
        Step::GiveBack => {
            n.searching -= 1;
            if fault == Fault::NoSecondLook {
                Step::Done
            } else {
                Step::LookAgain
            }
        }
        Step::LookAgain if s.unstarted > 0 => Step::AnyAsleep,
        Step::LookAgain => Step::Done,
        Step::EndSearch => {
            end_search(&mut n);
            n.locked[who] = true;
            if fault == Fault::LateAnnouncement {
                Step::LastLook
            } else {
                Step::Announce
            }
        }
        Step::Announce => {
            n.asleep[who] = true;
            if fault == Fault::LateAnnouncement {
                (n.sleeping[who], n.locked[who]) = (true, false);
                Step::Asleep
            } else {
                Step::LastLook
            }
        }
        Step::LastLook if s.unstarted > 0 => {
            (n.asleep[who], n.locked[who]) = (false, false);
            Step::Take
        }
        Step::LastLook if fault == Fault::LateAnnouncement => Step::Announce,
        Step::LastLook => {
            (n.sleeping[who], n.locked[who]) = (true, false);
            Step::Asleep
        }
        Step::Asleep if s.sleeping[who] => return None,
        Step::Asleep => Step::Take,
        Step::Take if s.unstarted > 0 => {
            n.unstarted -= 1;
            Step::PassOn
        }
        Step::Take => Step::EndSearch,
        Step::PassOn => {
            end_search(&mut n);
            if fault == Fault::NoPassOn {
                Step::Done
            } else {
                Step::Startable
            }
        }
        Step::Startable if s.unstarted > 0 => Step::AnyAsleep,
        Step::Startable => Step::Done,
        Step::Done => return None,
    };
    Some(n)
}

/// Whether some order ends with a task that no worker will ever take.
fn loses_a_wake(fault: Fault) -> bool {
    let mut at = [Step::Publish; WORKERS + PRODUCERS];
    at[..WORKERS].fill(Step::Take);
    let mut stack = vec![State {
        unstarted: 0,
        searching: 0,
        asleep: [false; WORKERS],
        sleeping: [false; WORKERS],
        locked: [false; WORKERS],
        searches: [false; WORKERS],
        at,
    }];
    let mut seen = HashSet::new();
    let mut lost = false;
    while let Some(state) = stack.pop() {
        assert!(state.searching <= 1);
        let before = stack.len();
        for who in 0..WORKERS + PRODUCERS {
            if let Some(next) = step(&state, who, fault)
                && seen.insert(next.clone())
            {
                stack.push(next);
            }
        }
        let ended = (0..WORKERS + PRODUCERS).all(|who| step(&state, who, fault).is_none());
        debug_assert!(!ended || stack.len() == before);
        lost |= ended && (state.unstarted > 0 || state.searching > 0);
    }
    lost
}

// Miri would take hours and there is no unsafe code to check here.
#[cfg_attr(miri, ignore)]
#[test]
fn no_order_of_steps_strands_a_task_while_a_worker_sleeps() {
    assert!(!loses_a_wake(Fault::None));
    assert!(loses_a_wake(Fault::NoSecondLook));
    assert!(loses_a_wake(Fault::LateAnnouncement));
    assert!(loses_a_wake(Fault::NoPassOn));
}

/// A parent that never yields needs another worker for each child.
#[cfg(not(any(miri, kani)))]
#[test]
fn a_blocked_parent_always_gets_another_worker_for_its_child() {
    use super::*;

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 4,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let parents: Vec<_> = (0..2)
        .map(|_| {
            rt.spawn(|| {
                for round in 0..5_000 {
                    let ran = Arc::new(AtomicBool::new(false));
                    let child = Arc::clone(&ran);
                    spawn_current(move || child.store(true, Ordering::Release)).unwrap();
                    let start = Instant::now();
                    while !ran.load(Ordering::Acquire) {
                        assert!(
                            start.elapsed() < Duration::from_secs(10),
                            "no worker came in round {round}"
                        );
                        std::hint::spin_loop();
                    }
                }
            })
            .unwrap()
        })
        .collect();
    for parent in parents {
        assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
    }
    rt.wait_idle();
    // The last wake may have come for a task that another worker took. The
    // woken worker then still looks around, but it has to stop.
    let start = Instant::now();
    while rt.inner.searching.load(Ordering::SeqCst) > 0 {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "a search never ends"
        );
        thread::yield_now();
    }
    rt.shutdown();
}

/// Whoever publishes work looks for sleepers in the list of workers. A new
/// thread that sleeps before it is in the list would never be woken.
#[cfg(not(any(miri, kani)))]
#[test]
fn a_new_worker_cannot_sleep_before_it_is_registered() -> std::io::Result<()> {
    use super::*;

    let runtime = RuntimeInner::new(RuntimeConfig::default())?;
    let slot = Arc::new(WorkerSlot::new(0, Arc::downgrade(&runtime)));
    let stack = GuardedStack::allocate_native_call_stack()?;
    // Stop where `spawn_worker_thread` has started the thread and has not
    // filled its place yet.
    let adding = runtime.adding_worker.lock().unwrap();
    let (rt, worker) = (Arc::clone(&runtime), Arc::clone(&slot));
    let thread = thread::spawn(move || worker_thread_main(rt, worker, stack));
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(100) {
        assert!(!slot.is_asleep(), "no spawn or shutdown could wake it");
        thread::yield_now();
    }
    assert!(runtime.workers[0].set(Arc::clone(&slot)).is_ok());
    runtime.started.store(1, Ordering::SeqCst);
    drop(adding);

    let start = Instant::now();
    while !slot.is_asleep() {
        assert!(start.elapsed() < Duration::from_secs(10), "never idle");
        thread::yield_now();
    }
    runtime.shutdown();
    thread.join().unwrap();
    Ok(())
}
