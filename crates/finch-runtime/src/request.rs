//! One-shot work exchanged with the C host via revocable integer keys.
//! Cancelling a pending future and starting the callback compete for the
//! same entry. Neither the poller nor a pool thread can touch a Finch borrow.

use crate::{
    host,
    state::{Reply, next_key},
};
use std::{
    collections::BTreeMap,
    future::poll_fn,
    io,
    marker::PhantomData,
    num::NonZeroU64,
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard},
    task::Waker,
};

type Job = Box<dyn FnOnce() + Send>;
struct Registry {
    last: u64,
    jobs: BTreeMap<u64, Job>,
}

static JOBS: Mutex<Registry> = Mutex::new(Registry {
    last: 0,
    jobs: BTreeMap::new(),
});

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn reserve(job: Job) -> io::Result<u64> {
    let mut registry = lock(&JOBS);
    let key = next_key(&mut registry.last)
        .ok_or_else(|| io::Error::other("Finch callback keys exhausted"))?;
    registry.jobs.insert(key, job);
    Ok(key)
}

fn take(key: u64) -> Option<Job> {
    lock(&JOBS).jobs.remove(&key)
}

extern "C" fn dispatch(key: u64) {
    if let Some(job) = take(key) {
        job();
    }
}

pub(crate) enum Service {
    Timer(u64),
    Pool,
}

impl Service {
    /// Keep the host timer token distinct from our callback key.
    pub(crate) fn register(self, key: u64, run: host::Callback) -> io::Result<Option<NonZeroU64>> {
        match self {
            Self::Timer(nanos) => NonZeroU64::new(host::timer(nanos, key, run))
                .map(Some)
                .ok_or_else(|| io::Error::other("Finch timer unavailable")),
            Self::Pool => match host::submit(key, run) {
                0 => Ok(None),
                1 => Err(io::ErrorKind::WouldBlock.into()),
                _ => Err(io::Error::other("Finch blocking pool unavailable")),
            },
        }
    }
}

/// If dispatch already claimed the job, the timer has already fired.
pub(crate) fn cancel_if_revoked(timer: Option<NonZeroU64>, revoked: bool) {
    if revoked && let Some(timer) = timer {
        host::cancel_timer(timer.get());
    }
}

struct Registration<T> {
    key: u64,
    timer: Option<NonZeroU64>,
    completed: bool,
    reply: Arc<Mutex<Reply<T, Waker>>>,
    // Register and disarm on the same worker. Only the job is Send.
    owner: PhantomData<Rc<()>>,
}

impl<T> Drop for Registration<T> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let job = take(self.key);
        let old = lock(&self.reply).close();
        cancel_if_revoked(self.timer, job.is_some());
        drop((old, job));
    }
}

pub(crate) async fn schedule<T: Send + 'static>(
    service: Service,
    work: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let reply = Arc::new(Mutex::new(Reply::Waiting(None::<Waker>)));
    let sender = Arc::clone(&reply);
    let key = reserve(Box::new(move || {
        let result = work();
        let (wake, _discard) = lock(&sender).deliver(result);
        if let Some(waker) = wake {
            waker.wake();
        }
    }))?;
    let mut registration = Registration {
        key,
        timer: None,
        completed: false,
        reply,
        owner: PhantomData,
    };
    registration.timer = service.register(key, dispatch)?;
    // The callback may already have completed. Check for a result and
    // replace the previous poll's waker under one lock to avoid lost wakes.
    let result = poll_fn(|cx| {
        let waker = cx.waker().clone();
        let (poll, _previous) = lock(&registration.reply).poll(waker);
        poll
    })
    .await;
    // Dispatch removed the key before publishing the reply. A successful
    // poll already closed it, so there is nothing left to revoke.
    registration.completed = true;
    Ok(result)
}
