//! Optional helpers for Rust `async fn` exports called by Finch.
//!
//! The Finch caller already supplies an executor. Rust futures that only
//! need a `Waker` require no dependency. Use this crate when an adapter
//! needs a timer, a group of local futures, cancellation or a bounded
//! blocking job. The final executable supplies the C hooks from `finch-rt`.
//!
//! Futures run on the worker that owns the calling task. Returning Pending
//! lets Finch park it. Cancellation drops the future on that worker. Keep
//! both polling and destruction short. A running blocking job can finish
//! after its caller goes away, so it can only take owned inputs.

mod group;
mod host;
mod request;
mod state;

pub use group::TaskGroup;
use request::{Service, schedule};
use std::{future::poll_fn, io, path::PathBuf, task::Poll, time::Duration};

/// Pause this future until the Finch timer fires. Dropping the future
/// cancels the timer. A zero duration returns immediately.
pub async fn sleep(duration: Duration) -> io::Result<()> {
    if duration.is_zero() {
        return Ok(());
    }
    let nanos = u64::try_from(duration.as_nanos())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "timer duration too large"))?;
    schedule(Service::Timer(nanos), || ()).await
}

/// Give the executor another chance to poll this task. This does not
/// guarantee a worker switch or force a particular peer to run next.
pub async fn yield_now() {
    let mut yielded = false;
    poll_fn(move |cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// Whether cancellation or deadline expiry is visible to the current
/// Finch task. Useful for chunked work. A suspended future can be dropped
/// without another poll, so always put mandatory cleanup in `Drop`.
pub fn is_cancelled() -> bool {
    host::cancelled()
}

/// Run an owned operation on Finch's bounded blocking pool. Admission is
/// nonblocking. A full queue returns `io::ErrorKind::WouldBlock`. Cancellation
/// revokes a queued callback but cannot roll back an operation in progress.
/// Capture owned data and return errors as values. Never unwind across FFI.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    schedule(Service::Pool, work).await?
}

/// Read a file on the blocking pool, without making the Finch worker wait
/// in a filesystem call. The pool receives an owned path.
pub async fn read(path: impl Into<PathBuf>) -> io::Result<Vec<u8>> {
    let path = path.into();
    blocking(move || std::fs::read(path)).await
}

#[cfg(any(kani, all(test, feature = "kani-check")))]
mod kani_proofs;
#[cfg(test)]
mod tests;
