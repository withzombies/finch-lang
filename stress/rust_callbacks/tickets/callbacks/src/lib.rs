//! A one-shot callback. Rust invokes it on a worker, then waits for
//! the Finch owner to send a response or drop its handle.

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

static DROPS: AtomicUsize = AtomicUsize::new(0);
static ABANDONED: AtomicUsize = AtomicUsize::new(0);
const LIMIT: Duration = Duration::from_secs(10);

// Stand in for a Rust library calling us asynchronously. This closure
// owns its input, and outlives the Finch call that registered it.
fn run_callback(
    input: String,
    callback: impl FnOnce(String) -> String + Send + 'static,
) -> thread::JoinHandle<String> {
    let caller = thread::current().id();
    thread::spawn(move || {
        assert_ne!(caller, thread::current().id());
        callback(input)
    })
}

pub struct Ticket {
    creator: thread::ThreadId,
    requests: Mutex<mpsc::Receiver<String>>,
    reply: Option<mpsc::Sender<String>>,
    worker: Option<thread::JoinHandle<String>>,
}

impl Ticket {
    pub fn start(input: String) -> Self {
        let (submit, requests) = mpsc::channel();
        let (reply, receive) = mpsc::channel();
        let worker = run_callback(input, move |data| {
            if submit.send(data).is_ok() {
                match receive.recv_timeout(LIMIT) {
                    Ok(output) => return format!("[{output}]"),
                    Err(mpsc::RecvTimeoutError::Timeout) => return "timeout".into(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {}
                }
            }
            ABANDONED.fetch_add(1, Ordering::SeqCst);
            "closed".into()
        });
        Self {
            creator: thread::current().id(),
            requests: Mutex::new(requests),
            reply: Some(reply),
            worker: Some(worker),
        }
    }

    pub fn request(&mut self) -> Option<String> {
        self.requests.get_mut().ok()?.recv_timeout(LIMIT).ok()
    }

    pub fn respond(&mut self, value: String) -> Result<String, String> {
        let send = self.reply.take().ok_or("already completed")?;
        send.send(value).map_err(|_| "worker closed")?;
        self.worker
            .take()
            .ok_or("missing worker")?
            .join()
            .map_err(|_| "worker failed".into())
    }

    pub fn off_thread(&self) -> bool {
        self.creator != thread::current().id()
    }

    pub fn completed(&self) -> bool {
        self.worker.is_none()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Dropping an unused sender wakes the callback. No join in Drop.
        self.reply.take();
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn drops() -> usize {
    DROPS.load(Ordering::SeqCst)
}
pub fn abandoned() -> bool {
    let start = Instant::now();
    while ABANDONED.load(Ordering::SeqCst) == 0 && start.elapsed() < LIMIT {
        thread::yield_now();
    }
    ABANDONED.load(Ordering::SeqCst) == 1
}
