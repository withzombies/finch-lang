//! Rust code that specifically needs the Tokio 1.x drivers.
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

static WAITING: AtomicBool = AtomicBool::new(false);
static DROPS: AtomicUsize = AtomicUsize::new(0);

pub fn entered() -> bool {
    tokio::runtime::Handle::try_current().is_ok()
}

pub async fn double(n: i64) -> i64 {
    let owner = Rc::new(thread::current().id());
    assert!(entered());
    let child = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1)).await;
        (thread::current().id(), n * 2)
    });
    let (other, answer) = child.await.unwrap();
    assert!(entered());
    assert_ne!(other, *owner);
    assert_eq!(thread::current().id(), *owner);
    answer
}

struct Marker;
impl Drop for Marker {
    fn drop(&mut self) {
        assert!(entered(), "cancellation must enter Tokio for Drop");
        DROPS.fetch_add(1, Ordering::SeqCst);
        WAITING.store(false, Ordering::Release);
    }
}

pub async fn never() -> Result<i64, String> {
    let _guard = Marker;
    let timer = tokio::time::sleep(Duration::from_secs(3600));
    WAITING.store(true, Ordering::Release);
    timer.await;
    Ok(0)
}

pub fn waiting() -> bool {
    WAITING.load(Ordering::Acquire)
}

pub fn drops() -> usize {
    DROPS.load(Ordering::SeqCst)
}
