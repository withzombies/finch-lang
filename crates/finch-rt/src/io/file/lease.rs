//! A descriptor belongs to its open handle and to admitted operations.
//! Closing revokes admission immediately. Only the transition to CLOSED
//! alone may dispose of the descriptor. This includes the last completion
//! of an operation whose original task was cancelled.
//!
//! Count positional operations in units of four. The two low bits track
//! closing and the exclusive stream position. A stream operation can
//! coexist with positional reads but never with another cursor update.

use super::{FileInner, IoError, close_descriptor};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::Ordering::{AcqRel, Acquire};

pub(crate) const CLOSED: usize = 1;
pub(crate) const STREAM: usize = 2;
pub(crate) const INDEPENDENT: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Stream,
    Independent,
}

impl Access {
    fn units(self) -> usize {
        match self {
            Self::Stream => STREAM,
            Self::Independent => INDEPENDENT,
        }
    }
}

/// Admission rule shared by the fast path and the waiting path.
#[inline]
#[cfg_attr(kani, kani::ensures(|out| crate::kani_proofs::uring::valid_admission(state, stream, *out)))]
pub(crate) fn admit(state: usize, stream: bool) -> Option<usize> {
    if state & CLOSED != 0 || (stream && state & STREAM != 0) {
        return None;
    }
    state.checked_add(if stream { STREAM } else { INDEPENDENT })
}

/// A transferable permit, including a claim on the original open file.
/// No thread-affine lock guard leaves the blocking pool or crosses a park.
pub(crate) struct FileLease {
    inner: Arc<FileInner>,
    access: Access,
}

impl AsRawFd for FileLease {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.raw
    }
}

impl Drop for FileLease {
    fn drop(&mut self) {
        let units = self.access.units();
        // This permit was created by one successful admission. It cannot
        // be cloned or used after drop, so its own units are still present.
        let previous = self.inner.usage.fetch_sub(units, AcqRel);
        if self.access == Access::Stream {
            self.inner.notify_waiters();
        }
        if previous == CLOSED + units {
            self.inner.retire();
        }
    }
}

impl FileInner {
    pub(super) fn is_closed(&self) -> bool {
        self.usage.load(Acquire) & CLOSED != 0
    }

    pub(super) fn close_once(&self) {
        let previous = self.usage.fetch_or(CLOSED, AcqRel);
        if previous & CLOSED != 0 {
            return;
        }
        if previous == 0 {
            self.retire();
        } else if previous & STREAM != 0 {
            self.notify_waiters();
        }
    }

    fn retire(&self) {
        // SAFETY: The open or from_raw_fd call transferred a fresh fd.
        // Only one transition reaches CLOSED with no outstanding claim.
        // No later admission can reopen the handle or observe a reused fd.
        // KANI: proof_io_file_close
        if let Some(fd) = unsafe { crate::io::descriptor::take_new(self.raw) } {
            close_descriptor(fd);
            self.native_closes.fetch_add(1, AcqRel);
        }
    }

    pub(super) fn try_acquire(self: &Arc<Self>, access: Access) -> Result<FileLease, IoError> {
        let stream = access == Access::Stream;
        match self
            .usage
            .fetch_update(AcqRel, Acquire, |s| admit(s, stream))
        {
            Ok(_) => Ok(FileLease {
                inner: Arc::clone(self),
                access,
            }),
            Err(state) if state & CLOSED != 0 => Err(IoError::Closed),
            Err(_) if stream => Err(IoError::WouldBlock),
            Err(_) => Err(IoError::Os(libc::EOVERFLOW)),
        }
    }

    pub(super) fn independent(self: &Arc<Self>) -> Result<FileLease, IoError> {
        self.try_acquire(Access::Independent)
    }

    fn notify_waiters(&self) {
        notify(&self.stream_lock, &self.stream_ready);
    }
}

pub(crate) fn notify(lock: &std::sync::Mutex<()>, ready: &std::sync::Condvar) {
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    // Wake every contender. Close can race a release that has
    // cleared STREAM but has not signalled the blocked workers yet.
    ready.notify_all();
}

impl super::File {
    /// Only call on a blocking worker. Retry under the notification lock
    /// so a release between the first attempt and the wait cannot be lost.
    pub(super) fn wait_for_stream(&self) -> Result<FileLease, IoError> {
        if let Some(lease) = self.try_stream()? {
            return Ok(lease);
        }
        let mut guard = self
            .inner
            .stream_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            match self.inner.try_acquire(Access::Stream) {
                Err(IoError::WouldBlock) => {
                    guard = self
                        .inner
                        .stream_ready
                        .wait(guard)
                        .unwrap_or_else(|e| e.into_inner());
                }
                other => return other,
            }
        }
    }

    pub(crate) fn independent(&self) -> Result<FileLease, IoError> {
        self.inner.independent()
    }

    pub(crate) fn try_stream(&self) -> Result<Option<FileLease>, IoError> {
        match self.inner.try_acquire(Access::Stream) {
            Err(IoError::WouldBlock) => Ok(None),
            result => result.map(Some),
        }
    }
}
