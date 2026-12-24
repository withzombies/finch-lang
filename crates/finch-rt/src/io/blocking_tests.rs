//! Tasks that find the pool full wait for a place. Each test holds the only
//! pool thread, so the order of events does not depend on timing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{File, IoError};
use crate::ffi::bridge::{call_blocking_owned, call_blocking_with};
use crate::sched::blocking_pool::{BlockingError, BlockingPool};
use crate::sched::{Runtime, RuntimeConfig, TaskHandle, TaskTerminal};
use crate::scope::cancellation::BodyOutcome;
use crate::scope::timeout::{WithTimeoutOutcome, with_timeout};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(20);

/// One worker, one pool thread and one place in the queue.
struct Narrow {
    runtime: Runtime,
    pool: Arc<BlockingPool>,
}

fn wait(condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < LIMIT, "the expected state never came");
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Narrow {
    fn new() -> Self {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            blocking_pool_threads: 1,
            blocking_pool_queue: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let pool = runtime.blocking_pool();
        Self { runtime, pool }
    }

    /// Occupy the pool thread until the sender is used or dropped.
    fn hold(&self) -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        self.pool
            .submit(move || held.recv_timeout(LIMIT).is_ok())
            .unwrap();
        wait(|| self.pool.active_jobs() == 1);
        release
    }

    fn task(&self, body: impl FnOnce() + Send + 'static) -> TaskHandle {
        self.runtime.spawn(body).unwrap()
    }

    fn in_line(&self, tasks: usize) {
        wait(|| self.pool.queued_jobs() == 1 && self.pool.waiting_submitters() == tasks);
    }

    fn finish(self) {
        assert_eq!(self.pool.waiting_submitters(), 0);
        assert_eq!(self.pool.queued_jobs(), 0);
        self.runtime.shutdown();
    }
}

#[test]
fn a_full_queue_serves_the_waiting_tasks_in_order() {
    let narrow = Narrow::new();
    let release = narrow.hold();
    let order = Arc::new(Mutex::new(Vec::new()));
    let copies = Arc::new(AtomicUsize::new(0));
    let tasks: Vec<_> = (0..40)
        .map(|n| {
            let (order, copies) = (order.clone(), copies.clone());
            let task = narrow.task(move || {
                let result = call_blocking_with(|| {
                    copies.fetch_add(1, Ordering::SeqCst);
                    move || {
                        order.lock().unwrap().push(n);
                        n
                    }
                });
                assert_eq!(result, Ok(n));
            });
            narrow.in_line(n);
            task
        })
        .collect();
    // Only the task with a place has copied its input. The only worker is
    // free, although 39 tasks wait.
    assert_eq!(copies.load(Ordering::SeqCst), 1);
    let (tell, told) = mpsc::channel();
    let other = narrow.task(move || tell.send(()).unwrap());
    told.recv_timeout(LIMIT).unwrap();
    assert_eq!(other.join_blocking(), TaskTerminal::Completed);

    drop(release);
    for task in tasks {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    assert_eq!(*order.lock().unwrap(), (0..40).collect::<Vec<_>>());
    narrow.finish();
}

#[test]
fn every_file_call_waits_for_a_place() {
    let narrow = Narrow::new();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lines");
    std::fs::write(&path, b"first\nsecond\n").unwrap();
    let open = |path: &std::path::Path| File::open(path, libc::O_RDWR, 0).unwrap();
    let release = narrow.hold();
    let mut tasks = Vec::new();
    let mut call = |body: fn(&File) -> Result<(), IoError>| {
        let file = open(&path);
        tasks.push(narrow.task(move || assert_eq!(body(&file), Ok(()))));
    };
    for _ in 0..10 {
        call(|file| file.read(&mut [0; 5]).map(|n| assert_eq!(n, 5)));
        call(|file| file.pread(6, &mut [0; 6]).map(|n| assert_eq!(n, 6)));
        call(|file| file.write(b"first").map(|n| assert_eq!(n, 5)));
        call(|file| file.size().map(|n| assert_eq!(n, 13)));
        call(File::sync);
        call(|file| {
            file.read_line()
                .map(|line| assert_eq!(line.as_deref(), Some("first")))
        });
    }
    for _ in 0..10 {
        let path = path.clone();
        tasks.push(narrow.task(move || {
            let file = File::open(&path, libc::O_RDONLY, 0).unwrap();
            // Closing needs no place, so it also works with a full queue.
            file.close();
            assert_eq!(file.native_close_count(), 1);
        }));
    }
    // With io_uring only some of these calls use the pool.
    if cfg!(target_os = "macos") {
        narrow.in_line(69);
    }
    drop(release);
    for task in tasks {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    narrow.finish();
}

struct Owned(Arc<AtomicUsize>);
impl Drop for Owned {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_cancelled_task_leaves_the_line_and_gives_its_place_back() {
    let narrow = Narrow::new();
    let release = narrow.hold();
    let drops = Arc::new(AtomicUsize::new(0));
    let launch = |expected| {
        let owned = Owned(drops.clone());
        narrow.task(move || {
            let result = call_blocking_owned(move || drop(owned));
            assert_eq!(result, expected);
        })
    };
    let cancelled = Err(BlockingError::Cancelled);
    let queued = launch(cancelled);
    narrow.in_line(0);
    let head = launch(cancelled);
    narrow.in_line(1);
    let middle = launch(cancelled);
    narrow.in_line(2);
    let last = launch(Ok(()));
    narrow.in_line(3);

    // The pool thread stays busy, so only the leaving tasks can free a place.
    for (task, waiting) in [(middle, 2), (head, 1), (queued, 0)] {
        narrow.runtime.cancel(&task, 0);
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        narrow.in_line(waiting);
    }
    assert_eq!(drops.load(Ordering::SeqCst), 3);
    assert_eq!(narrow.pool.active_jobs(), 1);
    drop(release);
    assert_eq!(last.join_blocking(), TaskTerminal::Completed);
    assert_eq!(drops.load(Ordering::SeqCst), 4);
    narrow.finish();
}

#[test]
fn a_deadline_ends_the_wait_for_a_place() {
    let narrow = Narrow::new();
    let release = narrow.hold();
    let queued = narrow.task(|| assert_eq!(call_blocking_owned(|| 1), Ok(1)));
    narrow.in_line(0);
    let runs = Arc::new(AtomicUsize::new(0));
    let ran = runs.clone();
    let late = narrow.task(move || {
        let outcome = with_timeout(30, None, |_| {
            let result = call_blocking_owned(move || ran.fetch_add(1, Ordering::SeqCst));
            assert_eq!(result, Err(BlockingError::Cancelled));
            BodyOutcome::Result(Ok::<(), ()>(()))
        });
        assert!(matches!(outcome, WithTimeoutOutcome::Result(Err(_))));
    });
    assert_eq!(late.join_blocking(), TaskTerminal::Completed);
    narrow.in_line(0);
    drop(release);
    assert_eq!(queued.join_blocking(), TaskTerminal::Completed);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    narrow.finish();
}

#[test]
fn a_job_that_makes_a_blocking_call_needs_no_second_place() {
    let narrow = Narrow::new();
    let (enter, entered) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let outer = narrow.task(move || {
        let result = call_blocking_owned(move || {
            enter.send(()).unwrap();
            let _ = held.recv_timeout(LIMIT);
            // The queue is full and this thread is the only one that empties it.
            call_blocking_owned(|| 7)
        });
        assert_eq!(result, Ok(Ok(7)));
    });
    entered.recv_timeout(LIMIT).unwrap();
    let others: Vec<_> = (0..3)
        .map(|_| narrow.task(|| assert_eq!(call_blocking_owned(|| 1), Ok(1))))
        .collect();
    narrow.in_line(2);
    drop(release);
    assert_eq!(outer.join_blocking(), TaskTerminal::Completed);
    for task in others {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    narrow.finish();
}

#[test]
fn a_panic_in_a_job_is_a_failure_and_frees_the_thread() {
    let narrow = Narrow::new();
    let task = narrow.task(|| {
        let result = call_blocking_owned(|| std::panic::panic_any("a planted panic"));
        assert_eq!(result, Err::<(), _>(BlockingError::Failed));
        assert_eq!(call_blocking_owned(|| 3), Ok(3));
    });
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    narrow.finish();
}

/// The queue keeps its limit, so memory does not grow with the tasks.
#[test]
fn two_thousand_tasks_read_and_write_with_a_bounded_queue() {
    let runtime = Runtime::with_config(RuntimeConfig {
        blocking_pool_threads: 4,
        blocking_pool_queue: 16,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let pool = runtime.blocking_pool();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lines");
    std::fs::write(&path, b"first\nsecond\n").unwrap();
    let left = Arc::new(AtomicUsize::new(2000));
    let tasks: Vec<_> = (0..2000)
        .map(|_| {
            let (path, left) = (path.clone(), left.clone());
            let body = move || {
                let file = File::open(&path, libc::O_RDWR, 0).unwrap();
                file.write_all(b"first\n").unwrap();
                assert_eq!(file.read_line().unwrap().as_deref(), Some("second"));
                assert_eq!(call_blocking_owned(|| 5), Ok(5));
                left.fetch_sub(1, Ordering::SeqCst);
            };
            runtime.spawn(body).unwrap()
        })
        .collect();
    while left.load(Ordering::SeqCst) > 0 && tasks.iter().any(|t| t.terminal_count() == 0) {
        assert!(pool.queued_jobs() <= 16);
        assert!(pool.active_jobs() <= 4);
        std::thread::sleep(Duration::from_millis(1));
    }
    for task in tasks {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    assert_eq!(left.load(Ordering::SeqCst), 0);
    runtime.shutdown();
}
