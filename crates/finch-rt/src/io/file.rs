//! Reference-counted `File` and independent positional `FileReader` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
//!
//! Guarantees:
//! - `File` aliases share one open descriptor and one stream offset (`File::read`, `File::read_line`).
//! - `File::reader()` returns a fresh independent `FileReader` starting at byte `0`, using
//!   `libc::pread` so advancing one reader leaves other readers and `File`'s shared stream
//!   offset completely untouched.
//! - Non-seekable descriptors (pipes, FIFOs, sockets) return `Err(IoError::Unsupported)` from
//!   `File::reader()` and `File::pread()` before consuming any input.
//! - Explicit `File::close()` is idempotent, closes the native OS FD exactly once, and makes
//!   every alias and every `FileReader` (even with unread buffered bytes!) report `IoError::Closed`.

use core::ffi::c_void;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use crate::ffi::bridge::{call_blocking_owned, call_blocking_with};
use crate::io::socket::IoError;
use crate::io::socket::read::{MAX_LINE, take_first};
use crate::sched::blocking_pool::BlockingError;
#[cfg(all(target_os = "linux", not(any(miri, kani))))]
use crate::sched::uring_fs;
#[cfg(all(target_os = "linux", not(any(miri, kani))))]
use crate::sched::worker::{active_runtime_inner, current_task};

#[cfg(all(target_os = "linux", not(any(miri, kani))))]
#[inline]
fn map_std_io_err(err: std::io::Error) -> IoError {
    if let Some(code) = err.raw_os_error() {
        return IoError::from_errno(code);
    }
    match err.kind() {
        std::io::ErrorKind::WouldBlock => IoError::WouldBlock,
        std::io::ErrorKind::TimedOut => IoError::TimedOut,
        std::io::ErrorKind::Interrupted => IoError::Cancelled,
        std::io::ErrorKind::BrokenPipe => IoError::BrokenPipe,
        std::io::ErrorKind::Unsupported => IoError::Unsupported,
        _ => IoError::InvalidInput,
    }
}

const DEFAULT_READER_BUF_CAP: usize = 4096;
/// A reader at an offset usually copies a part of a large file to a socket.
const PART_READER_BUF_CAP: usize = 16 * 1024;

mod handoff;
pub(crate) mod lease;
#[cfg(all(test, not(miri)))]
mod lifetime_tests;
mod line;

#[inline]
fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn check_file_deadline(limit: Option<std::time::Instant>) -> Result<(), IoError> {
    if crate::scope::deadline::expired_at(limit) {
        Err(IoError::TimedOut)
    } else {
        Ok(())
    }
}

fn map_blocking_err(err: BlockingError) -> IoError {
    match err {
        BlockingError::Cancelled => IoError::Cancelled,
        BlockingError::TimedOut => IoError::TimedOut,
        BlockingError::ShutDown => IoError::Closed,
        BlockingError::Failed => IoError::Os(libc::EIO),
        // A file call waits for a place, so only a missing thread remains.
        BlockingError::QueueFull | BlockingError::NoThread => IoError::Os(libc::EAGAIN),
    }
}

/// Pure classifier for whether a POSIX `st_mode` file type permits positional `pread`.
pub(crate) fn classify_fstat_mode_positional(st_mode: libc::mode_t) -> bool {
    let file_type = st_mode & libc::S_IFMT;
    file_type != libc::S_IFIFO && file_type != libc::S_IFSOCK
}

/// Checked conversion of a Finch `u64` byte offset into POSIX `libc::off_t`.
pub(crate) fn checked_pread_offset(offset: u64) -> Result<libc::off_t, IoError> {
    libc::off_t::try_from(offset).map_err(|_| IoError::InvalidInput)
}

/// Check both the relative seek and the expected cursor before consuming a block.
pub(crate) fn checked_line_advance(
    offset: libc::off_t,
    consumed: usize,
) -> Result<(libc::off_t, libc::off_t), IoError> {
    if offset < 0 || consumed == 0 {
        return Err(IoError::InvalidInput);
    }
    let advance = checked_pread_offset(consumed as u64)?;
    let next = offset.checked_add(advance).ok_or(IoError::InvalidInput)?;
    Ok((advance, next))
}

/// Validates a C ABI UTF-8 path buffer `(path, path_len)` without touching OS syscalls.
///
/// # Safety
/// If `path` is non-null and `path_len > 0`, `path` must point to `path_len` readable bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
pub(crate) unsafe fn c_path_bytes_to_str<'a>(path: *const u8, path_len: usize) -> Option<&'a str> {
    if path.is_null() || path_len == 0 {
        return None;
    }
    // SAFETY: Caller guarantees `path` points to `path_len` readable bytes.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let bytes = unsafe { std::slice::from_raw_parts(path, path_len) };
    std::str::from_utf8(bytes).ok()
}

/// Safely constructs an immutable byte slice from C ABI `(buf, len)` with null/zero-len guard.
///
/// # Safety
/// If `len > 0`, `buf` must point to `len` readable bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
pub(crate) unsafe fn c_buf_as_slice<'a>(buf: *const u8, len: usize) -> Result<&'a [u8], IoError> {
    if len == 0 {
        return Ok(&[]);
    }
    if buf.is_null() {
        return Err(IoError::InvalidInput);
    }
    // SAFETY: Caller guarantees `buf` is non-null and valid for `len` readable bytes.
    // KANI: proof_file_c_abi_slice_and_path_guards
    Ok(unsafe { std::slice::from_raw_parts(buf, len) })
}

/// Safely constructs a mutable byte slice from C ABI `(buf, len)` with null/zero-len guard.
///
/// # Safety
/// If `len > 0`, `buf` must point to `len` writable bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
pub(crate) unsafe fn c_buf_as_slice_mut<'a>(
    buf: *mut u8,
    len: usize,
) -> Result<&'a mut [u8], IoError> {
    if len == 0 {
        return Ok(&mut []);
    }
    if buf.is_null() {
        return Err(IoError::InvalidInput);
    }
    // SAFETY: Caller guarantees `buf` is non-null and valid for `len` writable bytes.
    // KANI: proof_file_c_abi_slice_and_path_guards
    Ok(unsafe { std::slice::from_raw_parts_mut(buf, len) })
}

fn file_status(fd: RawFd) -> Result<libc::stat, IoError> {
    // SAFETY: Zero-initializing C POD `libc::stat` is valid.
    // KANI: proof_file_positional_and_offset_bounds
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid open descriptor and `st` points to writable `libc::stat`.
    // KANI: proof_file_positional_and_offset_bounds
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(IoError::from_errno(last_errno()));
    }
    Ok(st)
}

/// Only a regular file has a size that says how much can be read.
pub(crate) fn regular_size(st_mode: libc::mode_t, st_size: libc::off_t) -> Result<u64, IoError> {
    if st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(IoError::Unsupported);
    }
    u64::try_from(st_size).map_err(|_| IoError::InvalidInput)
}

/// Query the current offset with zero or advance by the consumed byte count.
fn seek_relative(fd: RawFd, bytes: libc::off_t) -> Result<libc::off_t, IoError> {
    // SAFETY: The caller holds the fd read lock and supplies a checked offset.
    // KANI: proof_file_positional_and_offset_bounds
    let pos = unsafe { libc::lseek(fd, bytes, libc::SEEK_CUR) };
    if pos < 0 {
        return Err(IoError::from_errno(last_errno()));
    }
    Ok(pos)
}

/// Read at the shared position. The caller holds the stream lease.
fn read_stream(
    fd: RawFd,
    buf: &mut [u8],
    deadline: Option<std::time::Instant>,
) -> Result<usize, IoError> {
    loop {
        check_file_deadline(deadline)?;
        // SAFETY: The lease keeps `fd` live and `buf` is writable for its length.
        // KANI: proof_file_c_abi_slice_and_path_guards
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = last_errno();
        if err != libc::EINTR {
            return Err(IoError::from_errno(err));
        }
    }
}

fn read_at(
    fd: RawFd,
    buf: &mut [u8],
    offset: libc::off_t,
    deadline: Option<std::time::Instant>,
) -> Result<usize, IoError> {
    loop {
        check_file_deadline(deadline)?;
        // SAFETY: The caller holds the fd read lock. The slice is valid
        // and writable for the exact byte count supplied to pread.
        // KANI: proof_file_positional_and_offset_bounds
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), offset) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = last_errno();
        if err != libc::EINTR {
            return Err(IoError::from_errno(err));
        }
    }
}

struct FileInner {
    raw: RawFd,
    usage: AtomicUsize,
    positional_kind: OnceLock<libc::mode_t>,
    #[cfg(test)]
    positional_probes: AtomicUsize,
    native_closes: AtomicUsize,
    /// Only for sleeping and waking blocking workers contending for the cursor.
    stream_lock: Mutex<()>,
    stream_ready: Condvar,
    /// Bytes of a pipe or a device that no caller has yet, because the line has
    /// no end so far or its reader stopped waiting. Changed only with the stream
    /// lease. Always empty for a regular file, whose position goes back instead.
    unread: Mutex<VecDeque<u8>>,
}

impl FileInner {
    fn new(fd: RawFd) -> Arc<Self> {
        Arc::new(Self {
            raw: fd,
            usage: AtomicUsize::new(0),
            positional_kind: OnceLock::new(),
            #[cfg(test)]
            positional_probes: AtomicUsize::new(0),
            native_closes: AtomicUsize::new(0),
            stream_lock: Mutex::new(()),
            stream_ready: Condvar::new(),
            unread: Mutex::new(VecDeque::new()),
        })
    }

    /// A lease protects the descriptor. Its type and positional
    /// capability stay fixed for its lifetime, while the cursor can move.
    fn require_positional_read(&self, fd: RawFd) -> Result<(), IoError> {
        if self.positional_kind.get().is_none() {
            self.position(fd)?;
        }
        Ok(())
    }

    fn position(&self, fd: RawFd) -> Result<(libc::mode_t, libc::off_t), IoError> {
        if let Some(&kind) = self.positional_kind.get() {
            return Ok((kind, seek_relative(fd, 0)?));
        }
        #[cfg(test)]
        self.positional_probes.fetch_add(1, Ordering::Relaxed);
        let kind = file_status(fd)?.st_mode & libc::S_IFMT;
        if !classify_fstat_mode_positional(kind) {
            return Err(IoError::Unsupported);
        }
        let offset = seek_relative(fd, 0)?;
        let _ = self.positional_kind.set(kind);
        Ok((kind, offset))
    }

    fn unread(&self) -> MutexGuard<'_, VecDeque<u8>> {
        self.unread.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Undo a read whose caller stopped waiting. Needs the stream lease.
    fn give_back(&self, fd: RawFd, data: &[u8]) {
        let back = -(data.len() as libc::off_t);
        let regular = matches!(self.position(fd), Ok((libc::S_IFREG, _)));
        if !regular || seek_relative(fd, back).is_err() {
            self.unread().extend(data);
        }
    }
}

/// Consume the descriptor exactly once. On Linux, transfer ownership
/// to the ring when available. Otherwise use the platform close in Drop.
fn close_descriptor(fd: OwnedFd) {
    #[cfg(all(target_os = "linux", not(any(miri, kani))))]
    if uring_fs::is_available() {
        use std::os::fd::IntoRawFd;
        let _ = uring_fs::close_fd(fd.into_raw_fd());
        return;
    }
    drop(fd);
}

impl Drop for FileInner {
    fn drop(&mut self) {
        self.close_once();
    }
}

/// Reference-counted open file handle sharing one OS descriptor and stream offset across aliases.
#[derive(Clone)]
pub struct File {
    inner: Arc<FileInner>,
}

impl File {
    /// Opens a file at `path` with POSIX `flags` (e.g. `O_RDONLY`, `O_RDWR | O_CREAT | O_TRUNC`)
    /// and `mode` (e.g. `0o644`), offloading the blocking open to the runtime's `BlockingPool`.
    pub fn open(path: impl AsRef<Path>, flags: i32, mode: u32) -> Result<Self, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        let path_bytes = path.as_ref().as_os_str().as_encoded_bytes();
        let cpath = CString::new(path_bytes).map_err(|_| IoError::InvalidInput)?;
        let open_flags = flags | libc::O_CLOEXEC;

        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if uring_fs::is_available() {
            let fd = uring_fs::open_at(&cpath, open_flags, mode as libc::mode_t)
                .map_err(map_std_io_err)?;
            return Ok(Self {
                inner: FileInner::new(fd),
            });
        }

        let inner = call_blocking_owned(move || {
            check_file_deadline(deadline)?;
            // SAFETY: `cpath` is a valid NUL-terminated path string. On macOS, `mode_t` is
            // promoted to `c_uint` when passed through variadic `libc::open`.
            // KANI: proof_file_c_abi_slice_and_path_guards
            let raw = unsafe { libc::open(cpath.as_ptr(), open_flags, mode as libc::c_uint) };
            if raw < 0 {
                Err(IoError::from_errno(last_errno()))
            } else {
                // If cancellation wins while open is running, discarding
                // the unclaimed result still closes the descriptor.
                Ok(FileInner::new(raw))
            }
        })
        .map_err(map_blocking_err)??;

        Ok(Self { inner })
    }

    /// Wraps an already-open OS file descriptor (taking ownership for single close).
    ///
    /// # Safety
    /// `fd` must be a valid, uniquely owned open file descriptor.
    // KANI: proof_io_file_close
    pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
        Self {
            inner: FileInner::new(fd),
        }
    }

    /// Reads up to `buf.len()` bytes from the file's shared stream offset.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if let Some(lease) = self.try_stream()? {
            match take_first(&mut self.inner.unread(), buf) {
                0 => {}
                n => return Ok(n),
            }
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.read_lease(lease, buf, u64::MAX) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            } else if uring_fs::is_available() {
                return uring_fs::read_stream(lease.as_raw_fd(), buf).map_err(map_std_io_err);
            }
        }
        let file = self.clone();
        let max_len = buf.len();
        let data = handoff::call(move |handoff| {
            let lease = file.wait_for_stream()?;
            let held = file.inner.unread().len();
            if held > 0 {
                handoff.deliver(|| {
                    let mut data = vec![0; held.min(max_len)];
                    take_first(&mut file.inner.unread(), &mut data);
                    Ok(data)
                });
                return Ok(());
            }
            let mut data = vec![0u8; max_len];
            let n = read_stream(lease.as_raw_fd(), &mut data, deadline)?;
            data.truncate(n);
            let mut data = Some(data);
            handoff.deliver(|| Ok(data.take().unwrap_or_default()));
            if let Some(data) = data {
                file.inner.give_back(lease.as_raw_fd(), &data);
            }
            Ok(())
        })?;

        let n = data.len();
        buf[..n].copy_from_slice(&data);
        Ok(n)
    }

    /// Positional read at `offset` via `libc::pread` without moving the shared stream offset.
    ///
    /// Returns `Err(IoError::Unsupported)` for pipes, FIFOs, and non-seekable descriptors.
    pub fn pread(&self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        let off = checked_pread_offset(offset)?;
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        {
            let lease = self.independent()?;
            let raw_fd = lease.as_raw_fd();
            self.inner.require_positional_read(raw_fd)?;
            if buf.is_empty() {
                return Ok(0);
            }
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.read_lease(lease, buf, offset) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            } else if uring_fs::is_available() {
                return uring_fs::pread(raw_fd, buf, offset).map_err(map_std_io_err);
            }
        }
        let inner = Arc::clone(&self.inner);
        let max_len = buf.len();

        let data = call_blocking_owned(move || {
            let lease = inner.independent()?;
            let raw_fd = lease.as_raw_fd();
            inner.require_positional_read(raw_fd)?;
            if max_len == 0 {
                return Ok(Vec::new());
            }
            let mut tmp = vec![0u8; max_len];
            let n = read_at(raw_fd, &mut tmp, off, deadline)?;
            tmp.truncate(n);
            Ok(tmp)
        })
        .map_err(map_blocking_err)??;

        let n = data.len();
        buf[..n].copy_from_slice(&data);
        Ok(n)
    }

    /// Writes `buf` at the file's shared stream offset.
    pub fn write(&self, buf: &[u8]) -> Result<usize, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if let Some(lease) = self.try_stream()? {
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.write_lease(lease, buf, u64::MAX) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            } else if uring_fs::is_available() {
                return uring_fs::write_stream(lease.as_raw_fd(), buf).map_err(map_std_io_err);
            }
        }
        let file = self.clone();
        // A task that waits for a place does not hold a second copy.
        call_blocking_with(|| {
            let owned = buf.to_vec();
            move || {
                let lease = file.wait_for_stream()?;
                let raw_fd = lease.as_raw_fd();
                loop {
                    check_file_deadline(deadline)?;
                    // SAFETY: `raw_fd` is guarded live and `owned` is a valid readable slice.
                    // KANI: proof_file_c_abi_slice_and_path_guards
                    let n = unsafe {
                        libc::write(raw_fd, owned.as_ptr().cast::<c_void>(), owned.len())
                    };
                    if n >= 0 {
                        return Ok(n as usize);
                    }
                    let err = last_errno();
                    if err == libc::EINTR {
                        continue;
                    }
                    return Err(IoError::from_errno(err));
                }
            }
        })
        .map_err(map_blocking_err)?
    }

    /// Writes the entire `buf` to the file.
    pub fn write_all(&self, mut buf: &[u8]) -> Result<(), IoError> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            if n == 0 {
                return Err(IoError::BrokenPipe);
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Flushes all modified data and metadata for this file to durable storage (`fsync`).
    pub fn sync(&self) -> Result<(), IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        {
            let lease = self.independent()?;
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.sync_lease(lease) {
                    Ok(()) => return Ok(()),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            } else if uring_fs::is_available() {
                return uring_fs::fsync(lease.as_raw_fd()).map_err(map_std_io_err);
            }
        }
        let inner = Arc::clone(&self.inner);
        call_blocking_owned(move || {
            let lease = inner.independent()?;
            let raw_fd = lease.as_raw_fd();
            loop {
                check_file_deadline(deadline)?;
                // SAFETY: `raw_fd` is kept live by the lease.
                // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
                let rc = unsafe { libc::fsync(raw_fd) };
                if rc == 0 {
                    return Ok(());
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(IoError::from_errno(err));
            }
        })
        .map_err(map_blocking_err)?
    }

    /// Creates an independent positional `FileReader` starting at byte `0` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
    ///
    /// Returns `Err(IoError::Unsupported)` on pipes/FIFOs before consuming any input.
    pub fn reader(&self) -> Result<FileReader, IoError> {
        self.reader_with_capacity(DEFAULT_READER_BUF_CAP)
    }

    /// As `reader`, but starting at byte `offset`. An offset past the end reads nothing.
    pub fn reader_at(&self, offset: u64) -> Result<FileReader, IoError> {
        checked_pread_offset(offset)?;
        let mut reader = self.reader_with_capacity(PART_READER_BUF_CAP)?;
        reader.file_offset = offset;
        Ok(reader)
    }

    /// The current size of a regular file in bytes. Other kinds are `Unsupported`.
    pub fn size(&self) -> Result<u64, IoError> {
        let deadline = crate::scope::deadline::current();
        check_file_deadline(deadline)?;
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        // Asking a network file system can take long, so no worker waits for it.
        let inner = Arc::clone(&self.inner);
        call_blocking_owned(move || {
            let lease = inner.independent()?;
            let status = file_status(lease.as_raw_fd())?;
            regular_size(status.st_mode, status.st_size)
        })
        .map_err(map_blocking_err)?
    }

    /// Creates an independent positional `FileReader` with a custom read-ahead buffer size
    /// (useful for testing reads across buffer boundaries).
    pub fn reader_with_capacity(&self, buf_cap: usize) -> Result<FileReader, IoError> {
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        {
            let lease = self.independent()?;
            self.inner.require_positional_read(lease.as_raw_fd())?;
        }
        Ok(FileReader {
            file: self.clone(),
            file_offset: 0,
            buf: vec![0u8; buf_cap.max(1)],
            pos: 0,
            len: 0,
        })
    }

    /// Rejects new work through all aliases and readers immediately. The last
    /// already admitted operation closes the native descriptor exactly once.
    pub fn close(&self) {
        self.inner.close_once();
    }

    /// Returns `true` if `close()` has been called.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Counts native close operations (`0` while open, `1` once closed).
    pub fn native_close_count(&self) -> usize {
        self.inner.native_closes.load(Ordering::Acquire)
    }
}

/// Independent positional reader retaining the underlying `File` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
pub struct FileReader {
    file: File,
    file_offset: u64,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl FileReader {
    /// Returns the reader's logical byte offset.
    pub fn logical_offset(&self) -> u64 {
        self.file_offset - (self.len - self.pos) as u64
    }

    fn go_to(&mut self, offset: u64) {
        self.file_offset = offset;
        self.pos = 0;
        self.len = 0;
    }

    fn refill(&mut self) -> Result<usize, IoError> {
        if self.file.is_closed() {
            return Err(IoError::Closed);
        }
        self.pos = 0;
        self.len = 0;
        let n = self.file.pread(self.file_offset, &mut self.buf)?;
        self.len = n;
        self.file_offset += n as u64;
        Ok(n)
    }

    /// Reads up to `out.len()` bytes using this reader's independent positional cursor.
    ///
    /// Explicitly closing the parent `File` makes this return `Err(IoError::Closed)` even when
    /// unread bytes remain buffered (`guide/src/files-and-networking.md#independent-positional-readers`).
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, IoError> {
        let chunk = self.read_chunk(out.len())?;
        out[..chunk.len()].copy_from_slice(chunk);
        Ok(chunk.len())
    }

    /// Advance by at most one buffered chunk. Borrow it until the caller
    /// copies it into its own storage, even for an arbitrarily large limit.
    pub(super) fn read_chunk(&mut self, limit: usize) -> Result<&[u8], IoError> {
        if self.file.is_closed() {
            return Err(IoError::Closed);
        }
        if limit == 0 || (self.pos == self.len && self.refill()? == 0) {
            return Ok(&[]);
        }
        let start = self.pos;
        self.pos += limit.min(self.len - start);
        Ok(&self.buf[start..self.pos])
    }

    /// Reads the next `\n`-terminated UTF-8 line using this reader's independent position.
    pub fn read_line(&mut self) -> Result<Option<String>, IoError> {
        Ok(self.read_line_view()?.map(Cow::into_owned))
    }

    /// A complete line in one buffer can go straight to the caller. Keep
    /// bytes across refills until the entire line is ready to validate.
    /// Without the whole line, the reader stays at its start.
    pub(super) fn read_line_view(&mut self) -> Result<Option<Cow<'_, str>>, IoError> {
        let start = self.logical_offset();
        let mut line = Vec::new();
        loop {
            if self.file.is_closed() {
                return Err(IoError::Closed);
            }
            if self.pos == self.len {
                let more = if line.len() > MAX_LINE {
                    Err(IoError::LimitExceeded)
                } else {
                    self.refill()
                };
                match more {
                    Ok(0) if line.is_empty() => return Ok(None),
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => {
                        self.go_to(start);
                        return Err(error);
                    }
                }
            }
            if let Some(rel_nl) = self.buf[self.pos..self.len]
                .iter()
                .position(|&b| b == b'\n')
            {
                if line.len() + rel_nl > MAX_LINE {
                    self.go_to(start);
                    return Err(IoError::LimitExceeded);
                }
                let tail = &self.buf[self.pos..self.pos + rel_nl];
                self.pos += rel_nl + 1;
                if line.is_empty() {
                    let text = std::str::from_utf8(tail).map_err(|_| IoError::InvalidInput)?;
                    return Ok(Some(Cow::Borrowed(text)));
                }
                line.extend_from_slice(tail);
                break;
            }
            line.extend_from_slice(&self.buf[self.pos..self.len]);
            self.pos = self.len;
        }
        String::from_utf8(line)
            .map(|text| Some(Cow::Owned(text)))
            .map_err(|_| IoError::InvalidInput)
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Opens a file at `(path, path_len)` with POSIX `flags` and `mode` (`RT_FILE_OPEN`).
///
/// Returns an opaque heap-allocated `*mut c_void` handle on success, or null on failure.
///
/// # Safety
/// - `path` must be non-null and point to `path_len` valid UTF-8 bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_file_open(
    path: *const u8,
    path_len: usize,
    flags: i32,
    mode: u32,
) -> *mut c_void {
    // SAFETY: Caller guarantees `path` points to `path_len` readable bytes when non-null.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Some(path_str) = (unsafe { c_path_bytes_to_str(path, path_len) }) else {
        return std::ptr::null_mut();
    };
    match File::open(path_str, flags, mode) {
        Ok(file) => Box::into_raw(Box::new(file)).cast::<c_void>(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Reads up to `len` bytes from a `File` handle's shared stream offset (`RT_FILE_READ`).
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_file_open`.
/// - If `len > 0`, `buf` must be valid for `len` writable bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_file_read(handle: *mut c_void, buf: *mut u8, len: usize) -> isize {
    if handle.is_null() {
        return IoError::InvalidInput.to_neg_errno() as isize;
    }
    // SAFETY: Caller guarantees `buf` is valid for `len` writable bytes when `len > 0`.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Ok(slice) = (unsafe { c_buf_as_slice_mut(buf, len) }) else {
        return IoError::InvalidInput.to_neg_errno() as isize;
    };
    // SAFETY: Caller guarantees `handle` is a live boxed `File`.
    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
    let file = unsafe { &*handle.cast::<File>() };
    match file.read(slice) {
        Ok(n) => n as isize,
        Err(err) => err.to_neg_errno() as isize,
    }
}

/// Positional read at `offset` from a `File` handle via `libc::pread` (`RT_FILE_PREAD`).
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_file_open`.
/// - If `len > 0`, `buf` must be valid for `len` writable bytes.
// KANI: proof_file_positional_and_offset_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_file_pread(
    handle: *mut c_void,
    offset: u64,
    buf: *mut u8,
    len: usize,
) -> isize {
    if handle.is_null() {
        return IoError::InvalidInput.to_neg_errno() as isize;
    }
    // SAFETY: Caller guarantees `buf` is valid for `len` writable bytes when `len > 0`.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Ok(slice) = (unsafe { c_buf_as_slice_mut(buf, len) }) else {
        return IoError::InvalidInput.to_neg_errno() as isize;
    };
    // SAFETY: Caller guarantees `handle` is a live boxed `File`.
    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
    let file = unsafe { &*handle.cast::<File>() };
    match file.pread(offset, slice) {
        Ok(n) => n as isize,
        Err(err) => err.to_neg_errno() as isize,
    }
}

/// Writes up to `len` bytes to a `File` handle (`RT_FILE_WRITE`).
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_file_open`.
/// - If `len > 0`, `buf` must be valid for `len` readable bytes.
// KANI: proof_file_c_abi_slice_and_path_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_file_write(handle: *mut c_void, buf: *const u8, len: usize) -> isize {
    if handle.is_null() {
        return IoError::InvalidInput.to_neg_errno() as isize;
    }
    // SAFETY: Caller guarantees `buf` is valid for `len` readable bytes when `len > 0`.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Ok(slice) = (unsafe { c_buf_as_slice(buf, len) }) else {
        return IoError::InvalidInput.to_neg_errno() as isize;
    };
    // SAFETY: Caller guarantees `handle` is a live boxed `File`.
    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
    let file = unsafe { &*handle.cast::<File>() };
    match file.write(slice) {
        Ok(n) => n as isize,
        Err(err) => err.to_neg_errno() as isize,
    }
}

/// Closes and releases a boxed `File` C ABI handle (`RT_FILE_CLOSE`).
///
/// # Safety
/// - `handle` must be null or a valid pointer previously returned by `rt_file_open`
///   that has not already been freed.
// KANI: proof_file_single_close_and_c_abi_handle_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_file_close(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: Caller transfers ownership of the boxed `File` handle for close & drop.
    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
    let file = unsafe { Box::from_raw(handle.cast::<File>()) };
    file.close();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(any(miri, kani)))]
    fn reader_borrows_complete_lines_and_validates_split_utf8_once() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), b"a\n\n\xf0\x9f\xaa\xb6\n\xff\nb\nz").unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        let mut reader = file.reader_with_capacity(4).unwrap();
        assert!(matches!(
            reader.read_line_view(),
            Ok(Some(Cow::Borrowed("a")))
        ));
        assert!(matches!(
            reader.read_line_view(),
            Ok(Some(Cow::Borrowed("")))
        ));
        assert_eq!(reader.read_line().unwrap().as_deref(), Some("🪶"));
        assert_eq!(reader.read_line_view(), Err(IoError::InvalidInput));
        assert_eq!(reader.read_line().unwrap().as_deref(), Some("b"));
        assert_eq!(reader.read_line().unwrap().as_deref(), Some("z"));
        assert_eq!(reader.read_line_view().unwrap(), None);
    }

    #[test]
    #[cfg(not(any(miri, kani)))]
    fn readers_share_one_positional_probe_across_refills() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), b"abc\ndefgh").unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        let mut reader = file.reader_with_capacity(3).unwrap();
        let mut other = file.reader_with_capacity(2).unwrap();
        assert_eq!(file.inner.positional_probes.load(Ordering::Relaxed), 1);

        let buffer = reader.buf.as_ptr();
        assert_eq!(reader.read_chunk(0), Ok(&[][..]));
        let first = reader.read_chunk(2).unwrap();
        assert_eq!(first.as_ptr(), buffer);
        assert_eq!(first, b"ab");
        assert_eq!(reader.read_line().unwrap().as_deref(), Some("c"));
        assert_eq!(reader.logical_offset(), 4);
        assert_eq!(reader.read_chunk(usize::MAX).unwrap(), b"de");
        assert_eq!(reader.read_chunk(usize::MAX).unwrap(), b"fgh");
        assert!(reader.read_chunk(usize::MAX).unwrap().is_empty());
        assert_eq!(other.read_chunk(1).unwrap(), b"a");
        assert_eq!(file.pread(7, &mut [0; 2]), Ok(2));
        assert_eq!(file.inner.positional_probes.load(Ordering::Relaxed), 1);

        file.close();
        assert_eq!(other.read_chunk(usize::MAX), Err(IoError::Closed));
    }

    #[test]
    #[cfg(not(any(miri, kani)))]
    fn readers_at_an_offset_share_a_file_between_threads() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let bytes: Vec<u8> = (0..100_000u32).map(|n| (n % 251) as u8).collect();
        std::fs::write(path.path(), &bytes).unwrap();
        let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
        assert_eq!(file.size(), Ok(100_000));
        std::thread::scope(|scope| {
            for start in [0usize, 1, 16_383, 16_384, 50_000, 99_999, 100_000, 1 << 40] {
                let (file, bytes) = (&file, &bytes);
                scope.spawn(move || {
                    let mut reader = file.reader_at(start as u64).unwrap();
                    let mut got = Vec::new();
                    loop {
                        let chunk = reader.read_chunk(usize::MAX).unwrap();
                        if chunk.is_empty() {
                            break;
                        }
                        got.extend_from_slice(chunk);
                    }
                    assert_eq!(got, bytes[start.min(bytes.len())..]);
                });
            }
        });
        // None of them moved the position of the file itself.
        let mut first = [9; 3];
        assert_eq!(file.read(&mut first), Ok(3));
        assert_eq!(first, [0, 1, 2]);
        assert!(matches!(
            file.reader_at(u64::MAX),
            Err(IoError::InvalidInput)
        ));

        let reader = file.reader_at(5).unwrap();
        drop(file);
        assert_eq!(
            reader.file.native_close_count(),
            0,
            "a reader keeps the file"
        );
        reader.file.close();
        assert_eq!(reader.file.size(), Err(IoError::Closed));
        let folder = File::open(std::env::temp_dir(), libc::O_RDONLY, 0).unwrap();
        assert_eq!(folder.size(), Err(IoError::Unsupported));
    }

    #[test]
    fn only_a_regular_file_has_a_size() {
        assert_eq!(regular_size(libc::S_IFREG | 0o644, 7), Ok(7));
        assert_eq!(regular_size(libc::S_IFREG, -1), Err(IoError::InvalidInput));
        for kind in [libc::S_IFDIR, libc::S_IFIFO, libc::S_IFCHR, libc::S_IFSOCK] {
            assert_eq!(regular_size(kind | 0o644, 7), Err(IoError::Unsupported));
        }
    }

    #[test]
    fn file_rejects_nul_bytes_invalid_utf8_and_null_c_abi_args_without_panicking() {
        // Embedded NUL byte in path returns Err(InvalidInput) instead of panicking.
        let err = File::open("bad\0path.txt", libc::O_RDONLY, 0)
            .err()
            .expect("embedded NUL must fail");
        assert_eq!(err, IoError::InvalidInput);

        // SAFETY: C ABI functions explicitly validate null / empty / invalid UTF-8 inputs.
        unsafe {
            assert!(rt_file_open(std::ptr::null(), 4, libc::O_RDONLY, 0).is_null());
            assert!(rt_file_open(b"abc".as_ptr(), 0, libc::O_RDONLY, 0).is_null());
            let invalid_utf8: [u8; 2] = [0xFF, 0xFE];
            assert!(rt_file_open(invalid_utf8.as_ptr(), 2, libc::O_RDONLY, 0).is_null());
            let with_nul = b"dir/a\0b";
            assert!(rt_file_open(with_nul.as_ptr(), with_nul.len(), libc::O_RDONLY, 0).is_null());

            let mut buf = [0u8; 4];
            assert!(rt_file_read(std::ptr::null_mut(), buf.as_mut_ptr(), 4) < 0);
            assert!(rt_file_pread(std::ptr::null_mut(), 0, buf.as_mut_ptr(), 4) < 0);
            assert!(rt_file_write(std::ptr::null_mut(), buf.as_ptr(), 4) < 0);
            assert_eq!(rt_file_close(std::ptr::null_mut()), 0);
        }
    }

    #[test]
    fn file_recovers_from_poisoned_cursor_wait_lock() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "finch_rt_poison_file_{}_{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let file = File::open(&path, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o600).unwrap();
        file.write_all(b"hello").unwrap();

        // Poison the cursor wait lock before returning a stream permit.
        let inner_for_stream = Arc::clone(&file.inner);
        let _ = std::thread::spawn(move || {
            let _g = inner_for_stream.stream_lock.lock().unwrap();
            panic!("poison stream_lock");
        })
        .join();
        assert!(file.inner.stream_lock.is_poisoned());
        drop(file.wait_for_stream().unwrap());

        // Operations must recover from poison without panicking.
        let mut buf = [0u8; 5];
        let n = file.pread(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");

        let mut reader = file.reader().unwrap();
        let mut rbuf = [0u8; 5];
        let rn = reader.read(&mut rbuf).unwrap();
        assert_eq!(&rbuf[..rn], b"hello");

        file.close();
        assert!(file.is_closed());
        let _ = std::fs::remove_file(&path);
    }
}
