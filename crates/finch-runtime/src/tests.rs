#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::test_host as host;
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
fn only_positive_representable_durations_reach_the_host() {
    let wakes = Arc::<Counter>::default();
    let largest = Duration::from_nanos(u64::MAX);
    host::TIMER.set(None);
    let mut zero = std::pin::pin!(sleep(Duration::ZERO));
    assert!(matches!(poll(zero.as_mut(), &wakes), Poll::Ready(Ok(()))));
    for invalid in [largest + Duration::from_nanos(1), Duration::MAX] {
        let mut timer = std::pin::pin!(sleep(invalid));
        assert!(
            matches!(poll(timer.as_mut(), &wakes), Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::InvalidInput)
        );
    }
    assert!(host::TIMER.get().is_none());

    host::TOKEN.set(u64::MAX);
    let mut timer = Box::pin(sleep(largest));
    assert!(poll(timer.as_mut(), &wakes).is_pending());
    let (key, fire) = host::next().expect("maximum duration registered");
    assert_eq!(host::TIMER.get(), Some((u64::MAX, key)));
    drop(timer);
    assert_eq!(host::STOPPED.get(), Some(u64::MAX));
    fire(key);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);

    host::TOKEN.set(0);
    let mut refused = std::pin::pin!(sleep(Duration::from_secs(1)));
    assert!(
        matches!(poll(refused.as_mut(), &wakes), Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::Other)
    );
    assert!(host::next().is_none());
    assert_eq!(host::STOPS.get(), 1);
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
    let (key, fire) = host::next().expect("queued callback");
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
    let token = host::TOKEN.get();
    let mut cancelled = Box::pin(sleep(Duration::from_secs(60)));
    assert!(poll(cancelled.as_mut(), &first).is_pending());
    let (next, fire) = host::next().expect("queued callback");
    drop(cancelled);
    assert_ne!(token, next);
    assert_eq!(host::STOPPED.get(), Some(token));
    fire(next);
    assert_eq!(first.0.load(Ordering::SeqCst), 0);
    assert_eq!(Arc::strong_count(&first), 1);
}

#[test]
fn refusal_and_queued_cancellation_drop_the_closure_without_running_it() {
    let wakes = Arc::<Counter>::default();
    let drops = Arc::<Counter>::default();
    for (status, error) in [
        (0, None),
        (1, Some(io::ErrorKind::WouldBlock)),
        (-1, Some(io::ErrorKind::Other)),
        (2, Some(io::ErrorKind::Other)),
    ] {
        host::STATUS.set(status);
        let captured = Watched(drops.clone());
        let mut job = Box::pin(blocking(move || -> io::Result<()> {
            drop(captured);
            panic!("revoked job ran")
        }));
        let first = poll(job.as_mut(), &wakes);
        if let Some(kind) = error {
            assert!(matches!(first, Poll::Ready(Err(e)) if e.kind() == kind));
            assert!(host::next().is_none());
        } else {
            assert!(first.is_pending());
            drop(job);
            let (key, run) = host::next().expect("queued callback");
            run(key);
        }
    }
    host::STATUS.set(0);
    assert_eq!(drops.0.load(Ordering::SeqCst), 4);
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
    let (key, run) = host::next().expect("queued callback");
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

#[test]
fn staggered_completions_poll_only_the_notified_children() {
    const N: usize = 64;
    let polls = std::cell::Cell::new(0);
    let parent = Arc::<Counter>::default();
    let mut group = TaskGroup::new();
    for index in 0..N {
        let polls = &polls;
        group.spawn(async move {
            let mut timer = std::pin::pin!(sleep(Duration::from_secs(1)));
            poll_fn(|cx| {
                polls.set(polls.get() + 1);
                timer.as_mut().poll(cx)
            })
            .await
            .unwrap();
            index
        });
    }
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &parent).is_pending());
    let mut callbacks: Vec<_> = (0..N)
        .map(|_| host::next().expect("queued callback"))
        .collect();
    while let Some((key, fire)) = callbacks.pop() {
        fire(key);
        if callbacks.is_empty() {
            assert_eq!(poll(join.as_mut(), &parent), Poll::Ready((0..N).collect()));
        } else {
            assert!(poll(join.as_mut(), &parent).is_pending());
        }
    }
    assert_eq!(polls.get(), 2 * N);
}

#[test]
fn self_wakes_wait_for_the_next_pass_and_coalesce() {
    let trace = std::cell::RefCell::new(Vec::new());
    let parent = Arc::<Counter>::default();
    let mut group = TaskGroup::new();
    for index in 0..3 {
        let trace = &trace;
        let mut visits = 0;
        group.spawn(poll_fn(move |cx| {
            trace.borrow_mut().push(index);
            visits += 1;
            if visits == 3 {
                return Poll::Ready(index);
            }
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
            Poll::Pending
        }));
    }
    let mut join = Box::pin(group.join());
    for pass in 1..=2 {
        assert!(poll(join.as_mut(), &parent).is_pending());
        assert_eq!(*trace.borrow(), [0, 1, 2].repeat(pass));
        assert_eq!(parent.0.load(Ordering::SeqCst), pass);
    }
    assert_eq!(poll(join.as_mut(), &parent), Poll::Ready(vec![0, 1, 2]));
    assert_eq!(*trace.borrow(), [0, 1, 2].repeat(3));
}

#[test]
fn foreign_wakes_follow_the_latest_parent_and_expire_on_drop() {
    let original = Arc::<Counter>::default();
    let replacement = Arc::<Counter>::default();
    let drops = Arc::<Counter>::default();
    let (send, recv) = mpsc::channel();
    let mut group = TaskGroup::new();
    for _ in 0..2 {
        let send = send.clone();
        let token = Watched(drops.clone());
        let mut first = true;
        group.spawn(async move {
            poll_fn(move |cx| {
                if first {
                    first = false;
                    send.send(cx.waker().clone()).unwrap();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            token
        });
    }
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &original).is_pending());
    let complete = recv.try_recv().unwrap();
    let cancelled = recv.try_recv().unwrap();
    assert!(poll(join.as_mut(), &replacement).is_pending());
    assert_eq!(Arc::strong_count(&original), 1);
    let late = complete.clone();
    thread::spawn(move || {
        complete.wake_by_ref();
        complete.wake();
    })
    .join()
    .unwrap();
    assert_eq!(replacement.0.load(Ordering::SeqCst), 1);
    assert!(poll(join.as_mut(), &replacement).is_pending());
    late.wake();
    assert_eq!(replacement.0.load(Ordering::SeqCst), 1);
    assert_eq!(drops.0.load(Ordering::SeqCst), 0);
    drop(join);
    cancelled.wake();
    assert_eq!(drops.0.load(Ordering::SeqCst), 2);
    assert_eq!(replacement.0.load(Ordering::SeqCst), 1);
    assert_eq!(Arc::strong_count(&replacement), 1);
}

#[test]
fn a_fired_timer_does_not_need_cancellation() {
    host::STOPPED.set(None);
    let parent = Arc::<Counter>::default();
    let mut early = Box::pin(sleep(Duration::from_nanos(1)));
    assert!(matches!(poll(early.as_mut(), &parent), Poll::Ready(Ok(()))));
    let mut timer = Box::pin(sleep(Duration::from_secs(1)));
    assert!(poll(timer.as_mut(), &parent).is_pending());
    let (key, fire) = host::next().expect("queued callback");
    fire(key);
    drop(timer);
    assert_eq!(host::STOPPED.get(), None);
}

#[test]
fn a_wake_during_completion_does_not_poll_a_finished_child_again() {
    let parent = Arc::<Counter>::default();
    let mut group = TaskGroup::new();
    group.spawn(poll_fn(|cx| {
        cx.waker().wake_by_ref();
        Poll::Ready(1)
    }));
    group.spawn(async {
        yield_now().await;
        yield_now().await;
        2
    });
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &parent).is_pending());
    assert!(poll(join.as_mut(), &parent).is_pending());
    assert_eq!(poll(join.as_mut(), &parent), Poll::Ready(vec![1, 2]));
}

#[test]
fn cancelling_retires_the_parent_before_child_destructors_run() {
    struct NotifyOnDrop(Waker);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.wake_by_ref();
        }
    }
    let parent = Arc::<Counter>::default();
    let mut group = TaskGroup::new();
    group.spawn(async {
        let _guard = poll_fn(|cx| Poll::Ready(NotifyOnDrop(cx.waker().clone()))).await;
        std::future::pending::<()>().await;
    });
    group.spawn(async {});
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &parent).is_pending());
    drop(join);
    assert_eq!(parent.0.load(Ordering::SeqCst), 0);
    assert_eq!(Arc::strong_count(&parent), 1);
}

#[test]
fn empty_and_single_child_groups_complete_directly() {
    let parent = Arc::<Counter>::default();
    let mut empty = Box::pin(TaskGroup::<usize>::new().join());
    assert_eq!(poll(empty.as_mut(), &parent), Poll::Ready(Vec::new()));
    let mut group = TaskGroup::new();
    group.spawn(async {
        yield_now().await;
        42
    });
    let mut join = Box::pin(group.join());
    assert!(poll(join.as_mut(), &parent).is_pending());
    assert_eq!(parent.0.load(Ordering::SeqCst), 1);
    assert_eq!(poll(join.as_mut(), &parent), Poll::Ready(vec![42]));
}

#[test]
fn sharded_job_registry_assigns_distinct_shards_and_revokes_cleanly() {
    use std::collections::BTreeSet;

    let shards_seen: Vec<usize> = (0..8)
        .map(|i| {
            thread::spawn(move || {
                let wakes = Arc::<Counter>::default();
                let mut fut = Box::pin(sleep(Duration::from_millis(10)));
                assert!(poll(fut.as_mut(), &wakes).is_pending());
                let (key, fire) = host::next().expect("registered timer key");
                let shard = (key as usize) & 0xF;
                if i % 2 == 0 {
                    fire(key);
                    assert!(matches!(poll(fut.as_mut(), &wakes), Poll::Ready(Ok(()))));
                } else {
                    drop(fut);
                    fire(key);
                    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
                }
                shard
            })
            .join()
            .unwrap()
        })
        .collect();

    let unique: BTreeSet<usize> = shards_seen.into_iter().collect();
    assert_eq!(unique.len(), 8);
}
