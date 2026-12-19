#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Wake, Waker},
    thread,
};

// Deterministic host for Miri. The real callback, registration, ownership
// and cancellation paths are shared with the native Finch program.
pub(crate) mod host {
    use crate::host::Callback;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static QUEUE: RefCell<Vec<(u64, Callback)>> = const { RefCell::new(Vec::new()) };
        pub(super) static STOPPED: Cell<u64> = const { Cell::new(0) };
        pub(super) static FULL: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn timer(nanos: u64, key: u64, fire: Callback) -> u64 {
        if nanos == 1 {
            fire(key);
        } else if FULL.get() {
            return 0;
        } else {
            QUEUE.with_borrow_mut(|q| q.push((key, fire)));
        }
        key
    }

    pub(crate) fn cancel_timer(id: u64) {
        STOPPED.set(id);
    }

    pub(crate) fn submit(key: u64, run: Callback) -> i32 {
        if FULL.get() {
            return 1;
        }
        QUEUE.with_borrow_mut(|q| q.push((key, run)));
        0
    }

    pub(crate) fn cancelled() -> bool {
        false
    }

    pub(super) fn next() -> (u64, Callback) {
        QUEUE.with_borrow_mut(|q| q.remove(0))
    }
}

#[derive(Default)]
struct Counter(AtomicUsize);
impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn poll<F: Future>(future: Pin<&mut F>, counter: &Arc<Counter>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(&Waker::from(counter.clone())))
}

struct Watched(Arc<Counter>);
impl Drop for Watched {
    fn drop(&mut self) {
        self.0.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn timer_handles_early_replaced_duplicate_and_late_wakes() {
    let first = Arc::<Counter>::default();
    let second = Arc::<Counter>::default();
    let mut early = Box::pin(sleep(Duration::from_nanos(1)));
    assert!(matches!(poll(early.as_mut(), &first), Poll::Ready(Ok(()))));
    let mut normal = Box::pin(sleep(Duration::from_millis(1)));
    assert!(poll(normal.as_mut(), &first).is_pending());
    assert!(poll(normal.as_mut(), &second).is_pending());
    let (key, fire) = host::next();
    thread::spawn(move || {
        fire(key);
        fire(key);
    })
    .join()
    .unwrap();
    assert_eq!(first.0.load(Ordering::SeqCst), 0);
    assert_eq!(second.0.load(Ordering::SeqCst), 1);
    assert!(matches!(
        poll(normal.as_mut(), &second),
        Poll::Ready(Ok(()))
    ));
    let mut cancelled = Box::pin(sleep(Duration::from_secs(60)));
    assert!(poll(cancelled.as_mut(), &first).is_pending());
    let (next, fire) = host::next();
    drop(cancelled);
    assert_eq!(host::STOPPED.get(), next);
    fire(next);
    assert_eq!(first.0.load(Ordering::SeqCst), 0);
    assert_eq!(Arc::strong_count(&first), 1);
}

#[test]
fn refusal_and_queued_cancellation_drop_the_closure_without_running_it() {
    let wakes = Arc::<Counter>::default();
    let drops = Arc::<Counter>::default();
    for full in [false, true] {
        host::FULL.set(full);
        let captured = Watched(drops.clone());
        let mut job = Box::pin(blocking(move || -> io::Result<()> {
            drop(captured);
            panic!("revoked job ran")
        }));
        let first = poll(job.as_mut(), &wakes);
        if full {
            assert!(matches!(first, Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WouldBlock));
            let mut timer = Box::pin(sleep(Duration::from_secs(1)));
            assert!(matches!(poll(timer.as_mut(), &wakes), Poll::Ready(Err(_))));
        } else {
            assert!(first.is_pending());
            drop(job);
            let (key, run) = host::next();
            run(key);
        }
    }
    host::FULL.set(false);
    assert_eq!(drops.0.load(Ordering::SeqCst), 2);
    assert_eq!(Arc::strong_count(&wakes), 1);
}

#[test]
fn cancellation_of_running_work_discards_the_owned_result_once() {
    let wakes = Arc::<Counter>::default();
    let drops = Arc::<Counter>::default();
    let output = Watched(drops.clone());
    let (start, started) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let mut job = Box::pin(blocking(move || {
        start.send(()).unwrap();
        stopped.recv().unwrap();
        Ok(output)
    }));
    assert!(poll(job.as_mut(), &wakes).is_pending());
    let (key, run) = host::next();
    let worker = thread::spawn(move || run(key));
    started.recv().unwrap();
    drop(job);
    assert_eq!(Arc::strong_count(&wakes), 1);
    assert_eq!(drops.0.load(Ordering::SeqCst), 0);
    stop.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    assert_eq!(drops.0.load(Ordering::SeqCst), 1);
}

#[test]
fn local_children_can_borrow_and_drain_in_spawn_order() {
    let owner = std::rc::Rc::new(42);
    let wakes = Arc::<Counter>::default();
    let mut group = TaskGroup::new();
    group.spawn(async {
        yield_now().await;
        *owner
    });
    group.spawn(async { *owner + 1 });
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &wakes).is_pending());
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert_eq!(poll(join.as_mut(), &wakes), Poll::Ready(vec![42, 43]));
}
