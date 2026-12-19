//! Real Rust futures for the Finch bridge. No third-party executor.
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Poll, Waker};
use std::thread;

static DROPS: AtomicUsize = AtomicUsize::new(0);
static CHECKS: AtomicUsize = AtomicUsize::new(0);
static SAVED: Mutex<Option<Waker>> = Mutex::new(None);

// A wake can happen before the caller sees Pending. The second wake
// must not enqueue this task twice or interfere with its next wait.
async fn notify_twice() {
    let mut first = true;
    poll_fn(move |cx| {
        if first {
            first = false;
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

// Stand in for a Rust library that signals completion on another thread.
// The helper gets a waker and an atomic flag. It cannot access the borrowed
// input or run any Finch closure. The result is copied on the owning worker.
pub async fn reply(text: &str) -> String {
    let owner = thread::current().id();
    let signal = Arc::new(AtomicBool::new(false));
    let mut started = false;
    poll_fn(|cx| {
        if signal.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        if !started {
            started = true;
            let flag = signal.clone();
            let waker = cx.waker().clone();
            thread::spawn(move || {
                flag.store(true, Ordering::Release);
                waker.wake();
            });
        }
        Poll::Pending
    })
    .await;
    assert_eq!(owner, thread::current().id());
    format!("[{text}]")
}

pub async fn echo(input: Option<&[u8]>) -> Result<Option<Vec<u8>>, String> {
    notify_twice().await;
    match input {
        Some([]) => Err("empty".to_owned()),
        bytes => Ok(bytes.map(<[u8]>::to_vec)),
    }
}

// Rc makes this object genuinely thread-local in Rust.
pub struct Local {
    owner: thread::ThreadId,
    label: Rc<String>,
}

impl Local {
    pub async fn new(label: String) -> Self {
        let owner = thread::current().id();
        let label = Rc::new(label);
        notify_twice().await;
        Self { owner, label }
    }

    pub async fn read(&self) -> &str {
        notify_twice().await;
        assert_eq!(self.owner, thread::current().id());
        &self.label
    }

    pub async fn change(&mut self, next: &str) {
        notify_twice().await;
        assert_eq!(self.owner, thread::current().id());
        self.label = Rc::new(next.to_string());
    }

    pub async fn wait(self, label: &str, bytes: &[u8]) -> Result<String, String> {
        let _check = BorrowCheck(&self, label, bytes);
        // The test cancels after it observes this registration. This
        // operation never makes a result, not even an Err.
        poll_fn(|cx| {
            *SAVED.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        assert_eq!(self.owner, thread::current().id());
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

struct BorrowCheck<'a>(&'a Local, &'a str, &'a [u8]);
impl Drop for BorrowCheck<'_> {
    fn drop(&mut self) {
        // The future is cancelled here. Its inputs must still be valid.
        assert_eq!(*self.0.label, self.1);
        assert_eq!(self.2, [0, 255, 26]);
        CHECKS.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn entered() -> bool {
    SAVED.lock().unwrap().is_some()
}

pub fn notify_late() {
    let waker = SAVED.lock().unwrap().take().unwrap();
    waker.wake_by_ref();
    waker.wake();
}

pub fn drops() -> usize {
    DROPS.load(Ordering::SeqCst)
}
pub fn borrow_checks() -> usize {
    CHECKS.load(Ordering::SeqCst)
}
