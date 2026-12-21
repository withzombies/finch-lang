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
use std::ffi::CString;
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::ffi::bridge::call_blocking_owned;
use crate::io::socket::IoError;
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
        BlockingError::QueueFull => IoError::WouldBlock,
        BlockingError::ShutDown => IoError::Closed,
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

/// Checks via `fstat` and `lseek(fd, 0, SEEK_CUR)` whether `fd` supports positional `pread`.
fn supports_positional_read(fd: RawFd) -> Result<bool, IoError> {
    // SAFETY: Zero-initializing C POD `libc::stat` is valid.
    // KANI: proof_file_positional_and_offset_bounds
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid open descriptor and `st` points to writable `libc::stat`.
    // KANI: proof_file_positional_and_offset_bounds
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(IoError::from_errno(last_errno()));
    }
    if !classify_fstat_mode_positional(st.st_mode) {
        return Ok(false);
    }
    // SAFETY: `lseek(fd, 0, SEEK_CUR)` queries current offset without moving it.
    // KANI: proof_file_positional_and_offset_bounds
    let pos = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
    if pos < 0 {
        let err = last_errno();
        if err == libc::ESPIPE {
            return Ok(false);
        }
        return Err(IoError::from_errno(err));
    }
    Ok(true)
}

struct FileInner {
    fd: RwLock<Option<RawFd>>,
    closed: AtomicBool,
    positional_supported: AtomicBool,
    #[cfg(test)]
    positional_probes: AtomicUsize,
    native_closes: AtomicUsize,
    /// Serializes shared stream-offset operations (`read`, `read_line`, `write`).
    stream_lock: Mutex<()>,
}

impl FileInner {
    fn new(fd: RawFd) -> Arc<Self> {
        Arc::new(Self {
            fd: RwLock::new(Some(fd)),
            closed: AtomicBool::new(false),
            positional_supported: AtomicBool::new(false),
            #[cfg(test)]
            positional_probes: AtomicUsize::new(0),
            native_closes: AtomicUsize::new(0),
            stream_lock: Mutex::new(()),
        })
    }

    /// Call under the fd read lock. This file never replaces its descriptor,
    /// so a successful probe applies to every reader and refill. The lock
    /// still protects descriptor lifetime. A racing first probe can repeat.
    fn require_positional_read(&self, fd: RawFd) -> Result<(), IoError> {
        if self.positional_supported.load(Ordering::Relaxed) {
            return Ok(());
        }
        #[cfg(test)]
        self.positional_probes.fetch_add(1, Ordering::Relaxed);
        if !supports_positional_read(fd)? {
            return Err(IoError::Unsupported);
        }
        self.positional_supported.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn close_once(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let raw_fd = self.fd.write().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(fd) = raw_fd {
            #[cfg(all(target_os = "linux", not(any(miri, kani))))]
            {
                if uring_fs::is_available() {
                    let _ = uring_fs::close_fd(fd);
                } else {
                    // SAFETY: `fd` was owned exclusively by this `FileInner` and is closed once here.
                    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
                    unsafe {
                        let _ = libc::close(fd);
                    }
                }
            }
            #[cfg(not(all(target_os = "linux", not(any(miri, kani)))))]
            {
                // SAFETY: `fd` was owned exclusively by this `FileInner` and is closed once here.
                // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
                unsafe {
                    let _ = libc::close(fd);
                }
            }
            self.native_closes.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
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
    // KANI: proof_file_single_close_and_c_abi_handle_lifecycle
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
        {
            let lock_opt = match self.inner.stream_lock.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(_stream) = lock_opt {
                if self.inner.is_closed() {
                    return Err(IoError::Closed);
                }
                let raw_fd = {
                    let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                    let Some(fd) = *fd_guard else {
                        return Err(IoError::Closed);
                    };
                    fd
                };
                if current_task().is_some()
                    && let Some(rt) = active_runtime_inner()
                    && rt.poller.is_io_uring_active()
                {
                    match rt.poller.uring_read_at(raw_fd, buf, u64::MAX) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                        Err(e) => return Err(map_std_io_err(e)),
                    }
                }
                if uring_fs::is_available() {
                    return uring_fs::read_stream(raw_fd, buf).map_err(map_std_io_err);
                }
            }
        }
        let inner = Arc::clone(&self.inner);
        let max_len = buf.len();
        let data = call_blocking_owned(move || {
            let _stream = inner.stream_lock.lock().unwrap_or_else(|e| e.into_inner());
            if inner.is_closed() {
                return Err(IoError::Closed);
            }
            let fd_guard = inner.fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(raw_fd) = *fd_guard else {
                return Err(IoError::Closed);
            };
            let mut tmp = vec![0u8; max_len];
            loop {
                check_file_deadline(deadline)?;
                // SAFETY: `raw_fd` is guarded live and `tmp` has `max_len` writable bytes.
                // KANI: proof_file_c_abi_slice_and_path_guards
                let n = unsafe { libc::read(raw_fd, tmp.as_mut_ptr().cast::<c_void>(), max_len) };
                if n >= 0 {
                    tmp.truncate(n as usize);
                    return Ok(tmp);
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(IoError::from_errno(err));
            }
        })
        .map_err(map_blocking_err)??;

        let n = data.len();
        buf[..n].copy_from_slice(&data);
        Ok(n)
    }

    /// Reads a single `\n`-terminated UTF-8 line from the shared stream offset.
    ///
    /// Returns `Ok(None)` at EOF, or `Ok(Some(line))` (excluding the trailing `\n`).
    pub fn read_line(&self) -> Result<Option<String>, IoError> {
        let mut bytes = Vec::new();
        let mut single = [0u8; 1];
        loop {
            let n = self.read(&mut single)?;
            if n == 0 {
                if bytes.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if single[0] == b'\n' {
                break;
            }
            bytes.push(single[0]);
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| IoError::InvalidInput)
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
            let raw_fd = {
                let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                let Some(fd) = *fd_guard else {
                    return Err(IoError::Closed);
                };
                self.inner.require_positional_read(fd)?;
                fd
            };
            if buf.is_empty() {
                return Ok(0);
            }
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.uring_read_at(raw_fd, buf, offset) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            }
            if uring_fs::is_available() {
                return uring_fs::pread(raw_fd, buf, offset).map_err(map_std_io_err);
            }
        }
        let inner = Arc::clone(&self.inner);
        let max_len = buf.len();

        let data = call_blocking_owned(move || {
            if inner.is_closed() {
                return Err(IoError::Closed);
            }
            let fd_guard = inner.fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(raw_fd) = *fd_guard else {
                return Err(IoError::Closed);
            };
            inner.require_positional_read(raw_fd)?;
            if max_len == 0 {
                return Ok(Vec::new());
            }
            let mut tmp = vec![0u8; max_len];
            loop {
                check_file_deadline(deadline)?;
                // SAFETY: `raw_fd` is guarded live and `tmp` has `max_len` writable bytes.
                // KANI: proof_file_positional_and_offset_bounds
                let n =
                    unsafe { libc::pread(raw_fd, tmp.as_mut_ptr().cast::<c_void>(), max_len, off) };
                if n >= 0 {
                    tmp.truncate(n as usize);
                    return Ok(tmp);
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(IoError::from_errno(err));
            }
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
        {
            let lock_opt = match self.inner.stream_lock.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(_stream) = lock_opt {
                if self.inner.is_closed() {
                    return Err(IoError::Closed);
                }
                let raw_fd = {
                    let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                    let Some(fd) = *fd_guard else {
                        return Err(IoError::Closed);
                    };
                    fd
                };
                if current_task().is_some()
                    && let Some(rt) = active_runtime_inner()
                    && rt.poller.is_io_uring_active()
                {
                    match rt.poller.uring_write_at(raw_fd, buf, u64::MAX) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                        Err(e) => return Err(map_std_io_err(e)),
                    }
                }
                if uring_fs::is_available() {
                    return uring_fs::write_stream(raw_fd, buf).map_err(map_std_io_err);
                }
            }
        }
        let inner = Arc::clone(&self.inner);
        let owned = buf.to_vec();
        call_blocking_owned(move || {
            let _stream = inner.stream_lock.lock().unwrap_or_else(|e| e.into_inner());
            if inner.is_closed() {
                return Err(IoError::Closed);
            }
            let fd_guard = inner.fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(raw_fd) = *fd_guard else {
                return Err(IoError::Closed);
            };
            loop {
                check_file_deadline(deadline)?;
                // SAFETY: `raw_fd` is guarded live and `owned` is a valid readable slice.
                // KANI: proof_file_c_abi_slice_and_path_guards
                let n =
                    unsafe { libc::write(raw_fd, owned.as_ptr().cast::<c_void>(), owned.len()) };
                if n >= 0 {
                    return Ok(n as usize);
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
            let raw_fd = {
                let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                let Some(fd) = *fd_guard else {
                    return Err(IoError::Closed);
                };
                fd
            };
            if current_task().is_some()
                && let Some(rt) = active_runtime_inner()
                && rt.poller.is_io_uring_active()
            {
                match rt.poller.uring_fsync(raw_fd) {
                    Ok(()) => return Ok(()),
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                    Err(e) => return Err(map_std_io_err(e)),
                }
            }
            if uring_fs::is_available() {
                return uring_fs::fsync(raw_fd).map_err(map_std_io_err);
            }
        }
        let inner = Arc::clone(&self.inner);
        call_blocking_owned(move || {
            if inner.is_closed() {
                return Err(IoError::Closed);
            }
            let fd_guard = inner.fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(raw_fd) = *fd_guard else {
                return Err(IoError::Closed);
            };
            loop {
                check_file_deadline(deadline)?;
                // SAFETY: `raw_fd` is guarded live by `fd.read()`.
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

    /// Creates an independent positional `FileReader` with a custom read-ahead buffer size
    /// (useful for testing reads across buffer boundaries).
    pub fn reader_with_capacity(&self, buf_cap: usize) -> Result<FileReader, IoError> {
        if self.inner.is_closed() {
            return Err(IoError::Closed);
        }
        {
            let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(raw_fd) = *fd_guard else {
                return Err(IoError::Closed);
            };
            self.inner.require_positional_read(raw_fd)?;
        }
        Ok(FileReader {
            file: self.clone(),
            file_offset: 0,
            buf: vec![0u8; buf_cap.max(1)],
            pos: 0,
            len: 0,
        })
    }

    /// Explicitly closes this file (affecting all aliases and readers) with exactly one native close.
    pub fn close(&self) {
        self.inner.close_once();
    }

    /// Returns `true` if `close()` has been called.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Returns the count of native `libc::close()` calls executed (`0` while open, `1` once closed).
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
    pub(super) fn read_line_view(&mut self) -> Result<Option<Cow<'_, str>>, IoError> {
        let mut line = Vec::new();
        loop {
            if self.file.is_closed() {
                return Err(IoError::Closed);
            }
            if self.pos == self.len && self.refill()? == 0 {
                if line.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(rel_nl) = self.buf[self.pos..self.len]
                .iter()
                .position(|&b| b == b'\n')
            {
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
    fn file_recovers_from_poisoned_stream_and_fd_locks() {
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

        // Poison both `stream_lock` and `fd` RwLock via panicking threads.
        let inner_for_stream = Arc::clone(&file.inner);
        let _ = std::thread::spawn(move || {
            let _g = inner_for_stream.stream_lock.lock().unwrap();
            panic!("poison stream_lock");
        })
        .join();
        let inner_for_fd = Arc::clone(&file.inner);
        let _ = std::thread::spawn(move || {
            let _g = inner_for_fd.fd.write().unwrap();
            panic!("poison fd rwlock");
        })
        .join();

        assert!(file.inner.stream_lock.is_poisoned());
        assert!(file.inner.fd.is_poisoned());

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
