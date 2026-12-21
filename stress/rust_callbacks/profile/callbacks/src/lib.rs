//! Drive real bindgen calls, keeping the native event source visible to a tracer.
use finch_runtime::{TaskGroup, blocking, sleep};
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

// Each process runs one cancellation experiment at a time. The group
// alternates completed values with pending timers. Both own borrowed
// text which must stay valid until the group is dropped on its worker.
const WIDTH: usize = u64::BITS as usize;
static SAVED: Mutex<Vec<Waker>> = Mutex::new(Vec::new());
static DROPPED: AtomicU64 = AtomicU64::new(0);

struct Borrowed<'a> {
    text: &'a str,
    owner: thread::ThreadId,
    bit: u64,
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        if direct(self.text) && self.owner == thread::current().id() {
            DROPPED.fetch_or(self.bit, Ordering::Release);
        }
    }
}

pub fn entered(grouped: bool) -> bool {
    SAVED.lock().unwrap().len() == if grouped { WIDTH / 2 } else { 1 }
}

async fn request(text: &str, index: usize, waits: bool) -> Borrowed<'_> {
    let input = Borrowed {
        text,
        owner: thread::current().id(),
        bit: 1 << index,
    };
    if waits {
        let mut timer = std::pin::pin!(sleep(Duration::from_secs(60)));
        let mut saved = false;
        let _ = poll_fn(|cx| {
            let result = timer.as_mut().poll(cx);
            if !saved && result.is_pending() {
                SAVED.lock().unwrap().push(cx.waker().clone());
                saved = true;
            }
            result
        })
        .await;
    }
    input
}

pub async fn suspend(text: &str, grouped: bool) -> bool {
    DROPPED.store(0, Ordering::Release);
    if grouped {
        let mut group = TaskGroup::new();
        for index in 0..WIDTH {
            group.spawn(request(text, index, index % 2 == 1));
        }
        drop(group.join().await);
    } else {
        drop(request(text, 0, true).await);
    }
    false // the Finch caller expects cancellation, never a return
}

pub async fn late(grouped: bool) -> bool {
    let mut old = std::mem::take(&mut *SAVED.lock().unwrap());
    let expected = if grouped { u64::MAX } else { 1 };
    if old.is_empty() || DROPPED.load(Ordering::Acquire) != expected {
        return false;
    }
    let delay = Duration::from_millis(3);
    let start = Instant::now();
    let mut timer = std::pin::pin!(sleep(delay));
    let mut polls = 0;
    let result = poll_fn(|cx| {
        polls += 1;
        let result = timer.as_mut().poll(cx);
        for old in old.drain(..) {
            old.wake_by_ref();
            old.wake();
        }
        result
    })
    .await;
    // The reactor can deliver the reply before registration returns.
    // Otherwise only the fresh timer may cause a second poll.
    polls <= 2 && result.is_ok() && start.elapsed() >= delay
}
