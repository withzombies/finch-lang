//! Optional helpers for Rust `async fn` exports called by Finch.
//!
//! Finch already polls the imported future. A library that only needs a
//! [waker](std::task::Waker) can export a safe `pub async fn` directly.
//! Add `finch-runtime` as a path dependency when an adapter needs access to
//! the caller's scheduler. The final Finch executable supplies the host
//! functions from `finch-rt`. Use `cargo check` to check the Rust library
//! alone and `finch run` or `finch test` to run it with a host.
//!
//! | Operation | Use |
//! | --- | --- |
//! | Wait without tying up a worker | [`sleep`] |
//! | Cooperate during long calculations | [`is_cancelled`] and [`yield_now`] |
//! | Drive several futures on the calling worker | [`TaskGroup`] |
//! | Offload a synchronous operation with owned inputs | [`blocking`] or [`read`] |
//!
//! # Example
//!
//! This adapter borrows a path from Finch. [`read`] makes an owned path
//! before handing the file to the pool. Only the returned count or error
//! crosses back into Finch.
//!
//! ```no_run
//! pub async fn byte_count(path: &str) -> Result<usize, String> {
//!     let bytes = finch_runtime::read(path).await.map_err(|e| e.to_string())?;
//!     Ok(bytes.len())
//! }
//! ```
//!
//! # Cancellation
//!
//! Returning [`Pending`](std::task::Poll::Pending) lets Finch park the
//! calling task. Its worker can drop the future without another poll.
//! Keep polling and destruction short. Only call the host services from
//! the Finch task. A running [`blocking`] job can outlive its caller.

mod group;
mod host;
mod request;
mod state;

pub use group::TaskGroup;
use request::{Service, schedule};
use std::{future::poll_fn, io, path::PathBuf, task::Poll, time::Duration};

/// Pause this future until the Finch timer fires. Dropping the future
/// cancels the timer. A zero duration returns immediately.
///
/// # Errors
///
/// A duration exceeding `u64::MAX` nanoseconds gives
/// [`InvalidInput`](io::ErrorKind::InvalidInput). Timer registration can
/// also fail if the host is unavailable.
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

/// Run a synchronous operation on Finch's bounded blocking pool.
///
/// The closure and result must be `Send + 'static`. Dropping the wait
/// revokes unclaimed work. If the job has started, it can finish on its
/// own and the unused result is dropped. Return errors as values.
/// A panic must never unwind across the host callback.
///
/// ```no_run
/// use std::{fs, io, path::PathBuf};
///
/// async fn file_size(path: &str) -> io::Result<u64> {
///     let owned = PathBuf::from(path);
///     finch_runtime::blocking(move || fs::metadata(owned).map(|m| m.len())).await
/// }
/// ```
///
/// Moving just the reference still borrows the caller's input.
///
/// ```compile_fail,E0521
/// async fn file_size(path: &str) -> std::io::Result<u64> {
///     finch_runtime::blocking(move || std::fs::metadata(path).map(|m| m.len())).await
/// }
/// ```
///
/// # Errors
///
/// A full queue returns [`WouldBlock`](io::ErrorKind::WouldBlock) immediately,
/// also when Finch tasks already wait in line for a place.
/// Other errors come from registration, pool availability or the job itself.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    schedule(Service::Pool, work).await?
}

/// Read a whole file into memory. The pool receives an owned path.
/// Prefer a streaming reader when the size is unbounded.
///
/// # Errors
///
/// Propagates errors from [`blocking`] and [`std::fs::read`].
pub async fn read(path: impl Into<PathBuf>) -> io::Result<Vec<u8>> {
    let path = path.into();
    blocking(move || std::fs::read(path)).await
}

#[cfg(any(kani, all(test, feature = "kani-check")))]
mod kani_proofs;
#[cfg(any(kani, test))]
#[path = "tests/host.rs"]
mod test_host;
#[cfg(test)]
mod tests;
