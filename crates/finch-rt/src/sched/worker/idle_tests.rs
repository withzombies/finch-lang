//! Every order of the steps that put a worker to sleep and wake it again.
//!
//! The model follows [`super::RuntimeInner::wake_idle_worker`], `end_search`,
//! `may_start_on` and `WorkerSlot::wait_if_idle`, one shared access at a time.
//! All of them are sequentially consistent, so interleaving the steps covers
//! every run. A task either keeps its worker for ever or waits at once and
//! leaves it free. A lost wake leaves a task in the queue while a worker sleeps.
//!
//! The workers own different numbers of live and busy tasks, so some of them
//! leave a new task to another one. Every worker has a permit. A busy task stays
//! busy here, because the newest window stands still when nobody runs.

use std::collections::HashSet;

use super::spread::{Owned, is_near, leaves_to};

const WORKERS: usize = 3;
const PRODUCERS: usize = 2;

/// What follows `may_start_on(worker)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Ask {
    Take,
    LastLook,
    Wake,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Step {
    /// Publish a task. Only producers do this.
    Publish,
    /// Make the waiting task of worker `n` runnable, then wake that worker.
    Resume(usize),
    WakeOwner(usize),
    /// Look for the sleeping worker with the fewest tasks.
    Sleeper,
    /// Ask whether `worker` may start a task: read the phase of each worker, then
    /// its tasks. The first round finds the fewest live ones, and the second
    /// compares the workers near to that.
    Phase(Ask, usize, usize, usize),
    Tasks(Ask, usize, usize, usize),
    TakePlace(usize),
    Wake(usize),
    GiveBack,
    LookAgain,
    EndSearch,
    Announce,
    LastLook,
    Asleep,
    Look,
    Take,
    Run,
    PassOn,
    Startable,
    /// The task that runs waits, or never leaves.
    Choose,
    Done,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct State {
    unstarted: usize,
    searching: usize,
    live: [usize; WORKERS],
    busy: [usize; WORKERS],
    running: [bool; WORKERS],
    pinned: [bool; WORKERS],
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
    /// Leave a task to an emptier worker without waking it.
    SilentRefusal,
}

impl State {
    /// Where an actor goes on after it has tried to wake somebody.
    fn after_wake(&self, who: usize) -> Step {
        if who >= WORKERS {
            Step::Done
        } else if self.running[who] {
            Step::Choose
        } else {
            Step::Asleep
        }
    }

    fn owned(&self, worker: usize) -> Owned {
        Owned {
            live: self.live[worker],
            busy: self.busy[worker],
        }
    }

    fn end_search(&mut self, who: usize) {
        if self.searches[who] {
            self.searches[who] = false;
            self.searching -= 1;
        }
    }

    fn answer(&mut self, who: usize, ask: Ask, worker: usize, may: bool, fault: Fault) -> Step {
        match (ask, may) {
            (Ask::Take, true) => Step::Take,
            (Ask::Take, false) => Step::EndSearch,
            (Ask::Wake, true) => Step::TakePlace(worker),
            (Ask::Wake, false) => self.after_wake(who),
            (Ask::LastLook, true) => {
                (self.asleep[who], self.locked[who]) = (false, false);
                Step::Look
            }
            (Ask::LastLook, false) => {
                (self.sleeping[who], self.locked[who]) = (true, false);
                if fault == Fault::SilentRefusal {
                    Step::Asleep
                } else {
                    Step::Sleeper
                }
            }
        }
    }
}

impl Step {
    fn ask(ask: Ask, worker: usize) -> Self {
        Self::Phase(ask, worker, 0, usize::MAX)
    }
}

/// The search for a sleeper only suggests a worker, so it counts as one step.
/// With `whole` the question whether that worker may start a task does too.
/// This keeps the number of orders small enough for three workers.
fn next(s: &State, who: usize, fault: Fault, whole: bool) -> Vec<State> {
    let mut states = step(s, who, fault);
    while let [only] = states.as_slice()
        && match only.at[who] {
            Step::Sleeper => true,
            // The busy tasks change only together with the live ones, and the
            // first round has read those one access at a time.
            Step::Tasks(_, _, other, _) if other >= WORKERS => true,
            Step::Phase(_, _, other, _) | Step::Tasks(_, _, other, _) => {
                // Nobody else changes its own tasks, or those of a worker that
                // calculates for ever. The end of the question reads nothing.
                let other = (other < 2 * WORKERS).then_some(other % WORKERS);
                whole || other.is_none_or(|w| w == who || only.at[w] == Step::Done)
            }
            _ => false,
        }
    {
        states = step(only, who, fault);
    }
    states
}

fn step(s: &State, who: usize, fault: Fault) -> Vec<State> {
    let mut n = s.clone();
    let late = fault == Fault::LateAnnouncement;
    n.at[who] = match s.at[who] {
        Step::Publish => {
            n.unstarted += 1;
            Step::Sleeper
        }
        Step::Resume(w) => {
            n.pinned[w] = true;
            Step::WakeOwner(w)
        }
        Step::WakeOwner(w) if s.asleep[w] && s.locked[w] => return vec![],
        Step::WakeOwner(w) => {
            if s.asleep[w] && s.sleeping[w] {
                (n.sleeping[w], n.asleep[w]) = (false, false);
            }
            Step::Done
        }
        Step::Sleeper if s.searching > 0 && s.asleep.contains(&true) => s.after_wake(who),
        Step::Sleeper => {
            let asleep = || (0..WORKERS).filter(|w| s.asleep[*w]);
            let fewest = asleep().map(|w| s.live[w]).min().unwrap_or_default();
            let near = asleep().filter(|w| is_near(s.live[*w], fewest));
            match near.min_by_key(|w| (s.busy[*w], s.live[*w])) {
                Some(best) => Step::ask(Ask::Wake, best),
                None => s.after_wake(who),
            }
        }
        Step::Phase(ask, worker, other, _) if other == 2 * WORKERS => {
            n.answer(who, ask, worker, true, fault)
        }
        Step::Phase(ask, worker, WORKERS, fewest) if !is_near(s.live[worker], fewest) => {
            n.answer(who, ask, worker, false, fault)
        }
        Step::Phase(ask, worker, other, fewest)
            if other % WORKERS != worker && s.running[other % WORKERS] =>
        {
            Step::Phase(ask, worker, other + 1, fewest)
        }
        Step::Phase(ask, worker, other, fewest) => Step::Tasks(ask, worker, other, fewest),
        Step::Tasks(ask, worker, other, fewest) if other < WORKERS => {
            Step::Phase(ask, worker, other + 1, fewest.min(s.live[other]))
        }
        Step::Tasks(ask, worker, other, fewest) => {
            let other_tasks = s.owned(other % WORKERS);
            if is_near(other_tasks.live, fewest) && leaves_to(s.owned(worker), other_tasks) {
                n.answer(who, ask, worker, false, fault)
            } else {
                Step::Phase(ask, worker, other + 1, fewest)
            }
        }
        Step::TakePlace(target) if s.searching == 0 => {
            n.searching = 1;
            Step::Wake(target)
        }
        Step::TakePlace(_) => s.after_wake(who),
        Step::Wake(w) if s.asleep[w] && s.locked[w] => return vec![],
        Step::Wake(w) if s.asleep[w] && s.sleeping[w] => {
            (n.sleeping[w], n.asleep[w], n.searches[w]) = (false, false, true);
            s.after_wake(who)
        }
        Step::Wake(_) => Step::GiveBack,
        Step::GiveBack => {
            n.searching -= 1;
            if fault == Fault::NoSecondLook {
                s.after_wake(who)
            } else {
                Step::LookAgain
            }
        }
        Step::LookAgain if s.unstarted > 0 => Step::Sleeper,
        Step::LookAgain => s.after_wake(who),
        Step::EndSearch => {
            n.end_search(who);
            n.locked[who] = true;
            if late { Step::LastLook } else { Step::Announce }
        }
        Step::Announce => {
            n.asleep[who] = true;
            if late {
                (n.sleeping[who], n.locked[who]) = (true, false);
                Step::Asleep
            } else {
                Step::LastLook
            }
        }
        Step::LastLook if s.pinned[who] => {
            (n.asleep[who], n.locked[who]) = (false, false);
            Step::Look
        }
        Step::LastLook if s.unstarted > 0 => Step::ask(Ask::LastLook, who),
        Step::LastLook if late => Step::Announce,
        Step::LastLook => {
            (n.sleeping[who], n.locked[who]) = (true, false);
            Step::Asleep
        }
        Step::Asleep if s.sleeping[who] => return vec![],
        Step::Asleep => Step::Look,
        Step::Look if s.pinned[who] => {
            n.pinned[who] = false;
            Step::Run
        }
        Step::Look if s.unstarted > 0 => Step::ask(Ask::Take, who),
        Step::Look => Step::EndSearch,
        Step::Take if s.unstarted > 0 => {
            n.unstarted -= 1;
            n.live[who] += 1;
            n.busy[who] += 1;
            Step::Run
        }
        Step::Take => Step::EndSearch,
        Step::Run => {
            n.running[who] = true;
            Step::PassOn
        }
        Step::PassOn => {
            n.end_search(who);
            if fault == Fault::NoPassOn {
                Step::Choose
            } else {
                Step::Startable
            }
        }
        Step::Startable if s.unstarted > 0 => Step::Sleeper,
        Step::Startable => Step::Choose,
        Step::Choose => {
            let mut waits = s.clone();
            waits.running[who] = false;
            waits.at[who] = Step::Look;
            n.at[who] = Step::Done;
            return vec![waits, n];
        }
        Step::Done => return vec![],
    };
    vec![n]
}

/// Whether some order ends with work that no worker will ever take.
/// Two producers start a task each, or the second wakes a waiting task of the
/// worker `resumed`. A worker owns so many live and busy tasks, and one without
/// numbers calculates for ever.
fn loses_a_wake(
    owned: [Option<(usize, usize)>; WORKERS],
    resumed: Option<usize>,
    fault: Fault,
) -> bool {
    let mut at = [Step::Publish; WORKERS + PRODUCERS];
    for (at, owned) in at.iter_mut().zip(owned) {
        *at = if owned.is_some() {
            Step::Look
        } else {
            Step::Done
        };
    }
    let whole = owned.iter().all(Option::is_some);
    if let Some(worker) = resumed {
        at[WORKERS + 1] = Step::Resume(worker);
    }
    let mut stack = vec![State {
        unstarted: 0,
        searching: 0,
        live: owned.map(|n| n.unwrap_or_default().0),
        busy: owned.map(|n| n.unwrap_or_default().1),
        running: owned.map(|n| n.is_none()),
        pinned: [false; WORKERS],
        asleep: [false; WORKERS],
        sleeping: [false; WORKERS],
        locked: [false; WORKERS],
        searches: [false; WORKERS],
        at,
    }];
    let mut seen = HashSet::new();
    while let Some(state) = stack.pop() {
        assert!(state.searching <= 1);
        let mut ended = true;
        for who in 0..WORKERS + PRODUCERS {
            for next in next(&state, who, fault, whole) {
                ended = false;
                if seen.insert(next.clone()) {
                    stack.push(next);
                }
            }
        }
        let idle = |w: usize| state.at[w] == Step::Asleep;
        let forgotten = (0..WORKERS).any(|w| idle(w) && (state.unstarted > 0 || state.pinned[w]));
        if ended && (forgotten || state.searching > 0) {
            return true;
        }
    }
    println!("{owned:?}, {resumed:?} resumes: {} states", seen.len());
    false
}

// Miri would take hours and there is no unsafe code to check here.
#[cfg_attr(miri, ignore)]
#[test]
fn no_order_of_steps_strands_a_task_while_a_worker_sleeps() {
    // With 4, 2 and 0 the first leaves a task to the second, and the second
    // leaves it to the third. The last two rows do so by the busy tasks, once
    // against the live ones.
    for owned in [
        [Some((0, 0)), Some((0, 0)), None],
        [Some((3, 0)), Some((0, 0)), None],
        [Some((4, 0)), Some((2, 0)), Some((0, 0))],
        [Some((9, 3)), Some((9, 0)), None],
        [Some((9, 4)), Some((9, 2)), Some((10, 0))],
    ] {
        for resumed in [None, Some(0), Some(1)] {
            assert!(!loses_a_wake(owned, resumed, Fault::None), "{owned:?}");
        }
    }
    let lost = |fault| loses_a_wake([Some((3, 0)), Some((0, 0)), None], None, fault);
    assert!(lost(Fault::NoSecondLook));
    assert!(lost(Fault::LateAnnouncement));
    assert!(lost(Fault::NoPassOn));
    assert!(lost(Fault::SilentRefusal));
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
