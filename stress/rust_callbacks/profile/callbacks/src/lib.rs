//! Drive real bindgen calls, keeping the native event source visible to a tracer.
use finch_runtime::{TaskGroup, blocking, sleep};
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

pub fn direct(text: &str) -> bool {
    text == "finch🐦"
}

pub async fn ready(text: &str) -> bool {
    direct(text)
}

// Both notifications arrive before the first poll returns. The bridge must
// preserve one wake and resume on the same worker with the same borrowed text.
pub async fn notify(text: &str) -> bool {
    let owner = Rc::new(thread::current().id());
    let mut polls = 0;
    poll_fn(|cx| {
        polls += 1;
        if polls == 1 {
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    polls == 2 && *owner == thread::current().id() && direct(text)
}

pub async fn timer() -> bool {
    let start = Instant::now();
    let delay = Duration::from_secs(1);
    sleep(delay).await.is_ok() && start.elapsed() >= delay
}

pub async fn timers() -> bool {
    let mut group = TaskGroup::new();
    for i in 0..128 {
        group.spawn(async move { sleep(Duration::from_millis(5 + i % 8)).await.map(|_| i) });
    }
    let results = group.join().await;
    results.len() == 128
        && results
            .into_iter()
            .enumerate()
            .all(|(index, answer)| answer.ok() == Some(index as u64))
}

// Only this fixture creates a helper thread. It models a Rust library that
// owns its own event source. No borrowed Finch text goes to that thread.
pub async fn external(text: &str) -> bool {
    let owner = Rc::new(thread::current().id());
    let fired = Arc::new(AtomicBool::new(false));
    let mut helper = None;
    let mut polls = 0;
    poll_fn(|cx| {
        polls += 1;
        if fired.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        if helper.is_none() {
            let wake = cx.waker().clone();
            let flag = Arc::clone(&fired);
            helper = Some(thread::spawn(move || {
                thread::sleep(Duration::from_millis(30));
                flag.store(true, Ordering::Release);
                wake.wake();
            }));
        }
        Poll::Pending
    })
    .await;
    let joined = helper.is_some_and(|thread| thread.join().is_ok());
    joined && polls == 2 && *owner == thread::current().id() && direct(text)
}

pub fn off_worker() -> bool {
    thread::current()
        .name()
        .is_some_and(|name| name.starts_with("finch-blocking-"))
}

pub async fn pooled() -> bool {
    blocking(|| Ok(off_worker())).await.unwrap_or(false)
}

pub async fn read(path: &str) -> bool {
    finch_runtime::read(path).await.is_ok_and(|bytes| {
        bytes.len() == 2_048 * 6 && bytes.chunks_exact(6).all(|line| line == b"value\n")
    })
}

// Deliberately hold a worker past the handoff threshold. This fixture
// exercises foreign-call recovery. Real blocking calls use off_worker.
pub fn slow() -> bool {
    thread::sleep(Duration::from_millis(80));
    !off_worker()
}

static SAVED: Mutex<Option<Waker>> = Mutex::new(None);
static DROPPED: AtomicBool = AtomicBool::new(false);

struct Borrowed<'a>(&'a str, thread::ThreadId);

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        DROPPED.store(
            self.0 == "finch🐦" && self.1 == thread::current().id(),
            Ordering::Release,
        );
    }
}

pub fn entered() -> bool {
    SAVED.lock().unwrap().is_some()
}

pub async fn suspend(text: &str) -> bool {
    DROPPED.store(false, Ordering::Release);
    let _borrow = Borrowed(text, thread::current().id());
    let mut timer = std::pin::pin!(sleep(Duration::from_secs(60)));
    poll_fn(|cx| {
        let result = timer.as_mut().poll(cx);
        if result.is_pending() {
            *SAVED.lock().unwrap() = Some(cx.waker().clone());
        }
        result
    })
    .await
    .is_ok()
}

pub async fn late() -> bool {
    let mut old = SAVED.lock().unwrap().take();
    if old.is_none() || !DROPPED.load(Ordering::Acquire) {
        return false;
    }
    let mut timer = std::pin::pin!(sleep(Duration::from_millis(3)));
    let mut polls = 0;
    let result = poll_fn(|cx| {
        polls += 1;
        let result = timer.as_mut().poll(cx);
        if let Some(old) = old.take() {
            old.wake_by_ref();
            old.wake();
        }
        result
    })
    .await;
    polls == 2 && result.is_ok()
}
