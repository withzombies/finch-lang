//! A Rust adapter uses the optional SDK without linking a second runtime.
use finch_runtime::{TaskGroup, blocking, is_cancelled, sleep, yield_now};
use std::io;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// The group borrows Finch text and keeps a non-Send Rc on one worker.
// Every timer can be pending together. Delivery stays in submission order.
pub async fn timers(text: &str, count: usize) -> Result<usize, String> {
    let owner = Rc::new(thread::current().id());
    let mut group = TaskGroup::new();
    for i in 0..count {
        let owner = owner.clone();
        group.spawn(async move {
            sleep(Duration::from_millis(1 + (i % 3) as u64)).await?;
            yield_now().await;
            assert_eq!(thread::current().id(), *owner);
            assert!(!is_cancelled());
            Ok::<_, io::Error>((i, text.len()))
        });
    }
    let mut total = 0;
    for (expected, result) in group.join().await.into_iter().enumerate() {
        let (index, bytes) = result.map_err(|e| e.to_string())?;
        assert_eq!(expected, index);
        total += bytes;
    }
    Ok(total)
}

pub async fn read(path: &str) -> Result<Vec<u8>, String> {
    finch_runtime::read(path).await.map_err(|e| e.to_string())
}

pub async fn off_worker() -> Result<bool, String> {
    let owner = thread::current().id();
    let other = blocking(|| Ok(thread::current().id()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(other != owner && thread::current().id() == owner)
}

static ENTERED: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicUsize = AtomicUsize::new(0);

pub fn entered() -> bool {
    ENTERED.load(Ordering::Acquire)
}
pub fn cancelled() -> usize {
    CANCELLED.load(Ordering::Acquire)
}

struct Watch;
impl Drop for Watch {
    fn drop(&mut self) {
        if is_cancelled() {
            CANCELLED.fetch_add(1, Ordering::Release);
        }
        ENTERED.store(false, Ordering::Release);
    }
}

pub async fn suspend() -> Result<i64, String> {
    let _watch = Watch;
    let mut timer = std::pin::pin!(sleep(Duration::from_secs(3600)));
    std::future::poll_fn(|cx| {
        let progress = timer.as_mut().poll(cx);
        if progress.is_pending() {
            ENTERED.store(true, Ordering::Release);
        }
        progress
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(0)
}

// Once the pool accepts a job, its result may outlive the caller. Keep
// this job alive until Finch has already observed cancellation.
static STARTED: AtomicBool = AtomicBool::new(false);
static RELEASE: AtomicBool = AtomicBool::new(false);
static COMPLETED: AtomicUsize = AtomicUsize::new(0);

pub fn started() -> bool {
    STARTED.load(Ordering::Acquire)
}
pub fn release() {
    RELEASE.store(true, Ordering::Release);
}
pub fn completed() -> usize {
    COMPLETED.load(Ordering::Acquire)
}

struct Output;
impl Drop for Output {
    fn drop(&mut self) {
        COMPLETED.fetch_add(1, Ordering::Release);
    }
}

pub async fn busy() -> Result<i64, String> {
    blocking(|| {
        let deadline = Instant::now() + Duration::from_secs(5);
        STARTED.store(true, Ordering::Release);
        while !RELEASE.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "cancellation waited for the owned job"
            );
            thread::sleep(Duration::from_millis(1));
        }
        Ok(Output)
    })
    .await
    .map(|_| 0)
    .map_err(|e| e.to_string())
}
