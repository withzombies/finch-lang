//! How the tasks that have started are spread over the workers. These tests
//! count tasks and wakes. None of them compares times.
#![cfg(test)]
#![allow(clippy::unwrap_used)]

use super::*;
use crate::io::socket::UdpSocket;
use crate::scope::cancellation::BodyOutcome;
use crate::scope::timeout::with_timeout;
use crate::sync::semaphore::{PermitAttempt, Semaphore};

const WORKERS: usize = 8;
const PATIENCE: Duration = Duration::from_secs(20);

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        thread::sleep(Duration::from_micros(200));
    }
}

impl Runtime {
    fn all_asleep(&self) -> bool {
        !self.inner.has_stealable() && self.inner.workers().all(|w| w.is_asleep())
    }

    fn live(&self) -> Vec<usize> {
        self.inner.workers().map(|w| w.load.live()).collect()
    }

    fn wakes(&self) -> usize {
        let count = |w: &Arc<WorkerSlot>| w.wakes.load(Ordering::Relaxed);
        self.inner.workers().map(count).sum()
    }
}

fn runtime(workers: usize) -> Runtime {
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: workers,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    wait_until("never idle", || rt.all_asleep());
    rt
}

/// Tasks that wait until they are told to end.
#[derive(Default)]
struct Waiting(Vec<(TaskHandle, Arc<Gate>)>);

#[derive(Default)]
struct Gate {
    open: AtomicBool,
    parked: Mutex<Option<(Arc<Task>, u64)>>,
}

impl Gate {
    fn wait(&self) {
        let me = current_task().unwrap();
        let turn = me.park.prepare_wait();
        *self.parked.lock().unwrap() = Some((Arc::clone(&me), turn));
        if self.open.load(Ordering::SeqCst) {
            me.park.abort_wait_before_switch(turn);
        } else {
            park_current_task(turn);
        }
    }

    fn open(&self, rt: &Runtime) {
        self.open.store(true, Ordering::SeqCst);
        if let Some((task, turn)) = self.parked.lock().unwrap().take()
            && task.park.wake(turn, crate::sched::park::WakeReason::Ready)
                == WakeDecision::EnqueueOnce
        {
            rt.inner.enqueue_task(task);
        }
    }
}

impl Waiting {
    /// One task starts all others, as the accept loop of a server does.
    /// `pause` runs in it after each start. Return the worker of the starter.
    fn start(&mut self, rt: &Runtime, count: usize, pause: impl Fn() + Send + 'static) -> usize {
        let (send, started) = std::sync::mpsc::channel();
        let starter = rt
            .spawn(move || {
                for _ in 0..count {
                    let gate = Arc::new(Gate::default());
                    let inside = Arc::clone(&gate);
                    let task = spawn_current(move || inside.wait()).unwrap();
                    send.send((task, gate)).unwrap();
                    pause();
                }
            })
            .unwrap();
        assert_eq!(starter.join_blocking(), TaskTerminal::Completed);
        self.0.extend(started);
        wait_until("some task never started", || rt.all_asleep());
        Self::on(&starter)
    }

    /// Sleep until every other worker sleeps too, so that any could take the
    /// next task.
    fn one_by_one(&mut self, rt: &Runtime, count: usize) {
        let inner = Arc::clone(&rt.inner);
        self.start(rt, count, move || {
            loop {
                sleep_current_task(Duration::from_millis(1));
                let me = current_worker_index();
                let mut others = inner.workers().filter(|w| Some(w.index) != me);
                if !inner.has_stealable() && others.all(|w| w.is_asleep()) {
                    break;
                }
            }
        });
    }

    fn on(task: &TaskHandle) -> usize {
        task.task().pinned_worker().unwrap()
    }

    /// End the tasks on the chosen workers.
    fn end(&mut self, rt: &Runtime, chosen: impl Fn(usize) -> bool) {
        let ends = |(task, _): &(TaskHandle, Arc<Gate>)| chosen(Self::on(task));
        let (ending, left) = std::mem::take(&mut self.0).into_iter().partition(ends);
        self.0 = left;
        let ending: Vec<_> = ending;
        for (task, gate) in &ending {
            gate.open(rt);
            assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        }
        wait_until("never idle", || rt.all_asleep());
    }

    /// The tasks on each worker. The runtime has to count the same.
    fn spread(&self, rt: &Runtime) -> Vec<usize> {
        let mut counts = vec![0; rt.worker_count()];
        for (task, _) in &self.0 {
            counts[Self::on(task)] += 1;
        }
        assert_eq!(counts, rt.live());
        counts
    }
}

/// A worker still running the starter can miss a new task each time another
/// worker claims it first. Use the least of the free workers as the lower
/// bound, but check the upper bound on every worker, including the starter.
fn spread_is_even(counts: &[usize], starter: Option<usize>) -> bool {
    let least = counts
        .iter()
        .enumerate()
        .filter_map(|(worker, &count)| (Some(worker) != starter).then_some(count))
        .min()
        .unwrap();
    counts.iter().all(|&count| count <= least + least / 8 + 2)
}

#[test]
fn only_the_starter_may_have_fewer_quiet_tasks() {
    let quiet = [9, 9, 0, 9, 9, 8, 8, 8];
    assert!(spread_is_even(&quiet, Some(2)));
    assert!(!spread_is_even(&quiet, Some(0)));
    assert!(!spread_is_even(&quiet, None));
    assert!(!spread_is_even(&[7, 7, 11, 7, 7, 7, 7, 7], Some(2)));
}

#[test]
fn tasks_that_start_one_by_one_are_spread_evenly() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 50);
    let counts = tasks.spread(&rt);
    println!("{counts:?}");
    assert!(spread_is_even(&counts, None), "{counts:?}");
    tasks.end(&rt, |_| true);
    assert_eq!(rt.live(), [0; WORKERS]);
}

/// Workers that are busy with a start do not count as free, so a burst has no
/// strict bound. Add up several. An even spread gives 70, 100 runs gave 71 to 104, and
/// without the rule they gave 220 to 466.
#[test]
fn a_burst_is_spread_over_all_workers() {
    let mut most = 0;
    for _ in 0..10 {
        let rt = runtime(WORKERS);
        let mut tasks = Waiting::default();
        tasks.start(&rt, 50, || {});
        let counts = tasks.spread(&rt);
        println!("{counts:?}");
        most += counts.iter().max().unwrap();
        tasks.end(&rt, |_| true);
    }
    assert!(most <= 150, "the fullest worker has {most} of 500 tasks");
}

#[test]
fn new_tasks_fill_the_workers_whose_tasks_have_ended() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 80);
    tasks.end(&rt, |worker| worker < 4);
    let left = tasks.spread(&rt);
    assert_eq!(left[..4], [0; 4]);
    // New tasks count as busy for a moment. So let them come slowly.
    tasks.start(&rt, 32, || {
        sleep_current_task(Duration::from_millis(30));
    });
    let counts = tasks.spread(&rt);
    println!("{left:?} then {counts:?}");
    // On a full machine the others can look busy for a moment.
    let more = counts[4..].iter().sum::<usize>() - left[4..].iter().sum::<usize>();
    assert!(
        more <= 3,
        "full workers got {more} more: {left:?} {counts:?}"
    );
    // The task that starts them is busy, so its worker gets less. An even
    // spread gives each of the others at least eight.
    let mut filled = counts[..4].to_vec();
    filled.sort_unstable();
    assert!(filled[0] >= 2 && filled[1] >= 6, "{counts:?}");
    tasks.end(&rt, |_| true);
    assert_eq!(rt.live(), [0; WORKERS]);
}

#[test]
fn a_single_worker_starts_every_task() {
    let rt = runtime(1);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 50);
    assert_eq!(tasks.spread(&rt), [50]);
    tasks.end(&rt, |_| true);
}

/// The other worker has no tasks except one that never gives up its thread.
#[test]
fn a_crowded_worker_starts_tasks_while_the_other_one_calculates() {
    let rt = runtime(2);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 20);
    tasks.end(&rt, |worker| worker == 0);
    let done = Arc::new(AtomicBool::new(false));
    let until = Arc::clone(&done);
    let long = rt
        .spawn(move || {
            while !until.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
        })
        .unwrap();
    wait_until("never started", || long.task().pinned_worker().is_some());
    // Worker 0 is the emptier one and takes it. Everything else has to run on
    // worker 1, which has ten waiting tasks already.
    assert_eq!(Waiting::on(&long), 0);
    for _ in 0..100 {
        let short = rt.spawn(|| {}).unwrap();
        wait_until("nobody started it", || {
            short.task().try_terminal().is_some()
        });
        assert_eq!(Waiting::on(&short), 1);
    }
    done.store(true, Ordering::Release);
    assert_eq!(long.join_blocking(), TaskTerminal::Completed);
    tasks.end(&rt, |_| true);
}

/// The worker of a task that starts many others is occupied, so it gets few of
/// them. It must not get all the busy ones that come later in return.
#[test]
fn busy_tasks_do_not_make_up_for_missing_quiet_ones() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 800);
    tasks.end(&rt, |worker| worker == 0);
    let (before, counts) = (tasks.spread(&rt), start_busy(&rt, 40));
    println!("{before:?} waiting, {counts:?} busy");
    tasks.end(&rt, |_| true);
    assert!(*counts.iter().max().unwrap() <= 8, "{counts:?}");
}

/// The starter is a task on one of the workers, as in an accept loop.
#[test]
fn quiet_tasks_that_come_slowly_do_not_gather_on_one_worker() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    let starter = tasks.start(&rt, 60, || {
        sleep_current_task(Duration::from_millis(30));
    });
    let counts = tasks.spread(&rt);
    tasks.end(&rt, |_| true);
    assert!(
        spread_is_even(&counts, Some(starter)),
        "{counts:?}, starter {starter}"
    );
}

/// When the host starts the same clients, every worker can take a turn.
#[test]
fn quiet_tasks_from_outside_are_spread_evenly() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    for _ in 0..60 {
        let gate = Arc::new(Gate::default());
        let inside = Arc::clone(&gate);
        let task = rt.spawn(move || inside.wait()).unwrap();
        tasks.0.push((task, gate));
        thread::sleep(Duration::from_millis(30));
    }
    wait_until("some task never started", || rt.all_asleep());
    let counts = tasks.spread(&rt);
    tasks.end(&rt, |_| true);
    assert!(spread_is_even(&counts, None), "{counts:?}");
}

/// Wait until all others are forgotten, start tasks that run every 5 ms and
/// count them on each worker. Then end them.
fn start_busy(rt: &Runtime, count: usize) -> Vec<usize> {
    let over = Arc::new(AtomicBool::new(false));
    let end = Arc::clone(&over);
    let (send, busy) = std::sync::mpsc::channel();
    rt.spawn(move || {
        sleep_current_task(Duration::from_millis(300));
        for _ in 0..count {
            let end = Arc::clone(&end);
            let task = spawn_current(move || {
                while !end.load(Ordering::Acquire) {
                    sleep_current_task(Duration::from_millis(5));
                }
            });
            send.send(task.unwrap()).unwrap();
            sleep_current_task(Duration::from_millis(2));
        }
    })
    .unwrap();
    let busy: Vec<_> = busy.iter().collect();
    wait_until("some task never started", || !rt.inner.has_stealable());
    let mut counts = vec![0; WORKERS];
    for task in &busy {
        counts[Waiting::on(task)] += 1;
    }
    over.store(true, Ordering::Release);
    for task in busy {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    counts
}

/// Each worker has about 50 tasks that wait, as the server of 400 idle pages.
/// Then 40 come that run all the time. They would all fit on two workers without
/// making the live tasks uneven.
#[test]
fn tasks_that_run_often_are_spread_among_many_that_wait() {
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 400);
    let (before, counts) = (tasks.spread(&rt), start_busy(&rt, 40));
    println!("{before:?} waiting, {counts:?} busy");
    tasks.end(&rt, |_| true);
    assert!(*counts.iter().max().unwrap() <= 8, "{counts:?}");
}

/// Start a child that ends at once and wait for it, like `scope.spawn` in a
/// scope with more than one child.
fn short_children(count: usize) {
    for _ in 0..count {
        let gate = Arc::new(Gate::default());
        let child = Arc::clone(&gate);
        spawn_current(move || {
            child.open.store(true, Ordering::SeqCst);
            if let Some((task, turn)) = child.parked.lock().unwrap().take()
                && task.park.wake(turn, crate::sched::park::WakeReason::Ready)
                    == WakeDecision::EnqueueOnce
            {
                active_runtime_inner().unwrap().enqueue_task(task);
            }
        })
        .unwrap();
        gate.wait();
    }
}

/// The calls that generated code makes for `withScope` with two children that
/// end at once.
fn compiled_children(count: usize) {
    use crate::scope::claim::{rt_claim_finish, rt_scope_claim_next};
    use crate::scope::scope::{
        rt_scope_begin, rt_scope_drain, rt_scope_end, rt_scope_spawn_closure_void,
    };
    // SAFETY: The body reads neither argument.
    unsafe extern "C" fn work(_: *mut u8, _: *mut u8) -> u8 {
        finch_abi::CallStatus::Ok.as_u8()
    }
    let none = std::ptr::null_mut();
    for _ in 0..count / 2 {
        // SAFETY: The scope lives until its end. Its children capture nothing.
        unsafe {
            let scope = rt_scope_begin(std::ptr::null_mut());
            for _ in 0..2 {
                rt_scope_spawn_closure_void(scope, work, none);
            }
            let masked = rt_scoped_mask_set(none.cast(), 1);
            loop {
                let claim = rt_scope_claim_next(scope);
                if claim.is_null() {
                    break;
                }
                rt_claim_finish(claim, work(none, none));
            }
            rt_scope_drain(scope, std::ptr::null_mut());
            rt_scoped_mask_set(none.cast(), masked);
            rt_scope_end(scope);
        }
    }
}

#[test]
fn short_children_do_not_wake_another_thread_each_time() {
    const CHILDREN: usize = 5_000;
    let check = |name: &str, tasks: &mut Waiting, rt: &Runtime, parent: TaskHandle, before| {
        assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
        wait_until("never idle", || rt.all_asleep());
        let wakes = rt.wakes() - before;
        println!("{CHILDREN} short children, {name}: {wakes} wakes");
        // A start can wake one idle worker that comes too late, more often on a
        // busy machine. A child that runs elsewhere wakes its parent as well.
        assert!(wakes < CHILDREN * 3 / 2, "{name}: {wakes} wakes");
        tasks.end(rt, |_| true);
    };
    for waiting in [0, 50] {
        let rt = runtime(WORKERS);
        let mut tasks = Waiting::default();
        tasks.one_by_one(&rt, waiting);
        let before = rt.wakes();
        let parent = rt.spawn(|| short_children(CHILDREN)).unwrap();
        let name = format!("next to {waiting} tasks");
        check(&name, &mut tasks, &rt, parent, before);
    }

    // New tasks belong elsewhere here. But a parent runs its own children
    // while it waits, and does not send each one away.
    let rt = runtime(WORKERS);
    let mut tasks = Waiting::default();
    tasks.one_by_one(&rt, 80);
    let gate = Arc::new(Gate::default());
    let begin = Arc::clone(&gate);
    let parent = rt
        .spawn(move || {
            begin.wait();
            compiled_children(CHILDREN);
        })
        .unwrap();
    wait_until("never idle", || rt.all_asleep());
    let crowded = Waiting::on(&parent);
    tasks.end(&rt, |worker| worker != crowded);
    let before = rt.wakes();
    gate.open(&rt);
    check("on the only full worker", &mut tasks, &rt, parent, before);
}

/// A call with 50 people. Each has a task that waits for a signal or a time
/// limit, works for a moment and waits again. One more task receives all
/// packets and signals the others. They are nearly always waiting, so neither
/// the queues nor the idle threads show how full a worker is.
#[test]
fn the_tasks_of_a_call_are_spread_evenly() {
    const PEOPLE: usize = 50;
    let rt = runtime(WORKERS);
    // Outside a task it could belong to the runtime of another test.
    let (send, bound) = std::sync::mpsc::channel();
    rt.spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        send.send(Arc::new(socket)).unwrap();
    })
    .unwrap();
    let socket = bound.recv().unwrap();
    let address = socket.local_addr().unwrap();
    // Every signal starts taken.
    let signals: Arc<Vec<Semaphore>> = Arc::new((0..PEOPLE).map(|_| Semaphore::new(1)).collect());
    assert!(
        signals
            .iter()
            .all(|s| s.try_acquire() == PermitAttempt::Granted)
    );
    let boxes = Arc::new(Mutex::new([0usize; PEOPLE]));
    let over = Arc::new(AtomicBool::new(false));

    let (receiving, all, mail) = (
        Arc::clone(&socket),
        Arc::clone(&signals),
        Arc::clone(&boxes),
    );
    let receiver = rt
        .spawn(move || {
            while let Ok((packet, _)) = receiving.receive(100) {
                let person = usize::from(packet[0]);
                let first = {
                    let mut mail = mail.lock().unwrap();
                    mail[person] += 1;
                    mail[person] == 1
                };
                if first {
                    all[person].release();
                }
            }
        })
        .unwrap();

    let (all, mail, end) = (Arc::clone(&signals), Arc::clone(&boxes), Arc::clone(&over));
    let (send, people) = std::sync::mpsc::channel();
    let starter = rt
        .spawn(move || {
            for person in 0..PEOPLE {
                let (all, mail, end) = (Arc::clone(&all), Arc::clone(&mail), Arc::clone(&end));
                let task = spawn_current(move || {
                    while !end.load(Ordering::Acquire) {
                        let _ =
                            with_timeout::<(), (), _>(10, None, |_| match all[person].acquire() {
                                Ok(permit) => {
                                    std::mem::forget(permit);
                                    mail.lock().unwrap()[person] = 0;
                                    BodyOutcome::Result(Ok(()))
                                }
                                Err(why) => BodyOutcome::Interrupted(why),
                            });
                        let work = Instant::now();
                        while work.elapsed() < Duration::from_micros(100) {
                            std::hint::spin_loop();
                        }
                    }
                });
                send.send(task.unwrap()).unwrap();
                sleep_current_task(Duration::from_millis(2));
            }
        })
        .unwrap();
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    while starter.task().try_terminal().is_none() {
        for person in 0..PEOPLE {
            sender.send_to(&[person as u8], address).unwrap();
        }
        thread::sleep(Duration::from_millis(5));
    }
    let people: Vec<_> = people.iter().collect();
    wait_until("some task never started", || !rt.inner.has_stealable());
    let mut counts = vec![0; WORKERS];
    for task in people.iter().chain([&receiver]) {
        counts[Waiting::on(task)] += 1;
    }
    println!("{counts:?}");
    over.store(true, Ordering::Release);
    socket.close();
    let left = &rt.inner.live_tasks;
    wait_until("some task never ended", || {
        left.load(Ordering::Acquire) == 0
    });
    // Workers that calculate at that moment do not count as free.
    assert!(*counts.iter().max().unwrap() <= 10, "{counts:?}");
    assert!(*counts.iter().min().unwrap() >= 3, "{counts:?}");
}
