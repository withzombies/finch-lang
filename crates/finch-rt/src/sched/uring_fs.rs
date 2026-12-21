//! Thread-local `io_uring` filesystem and linked-timeout engine for Linux.
//!
//! Each OS thread lazily caches a small `IoUring` instance (64 entries) to avoid
//! cross-thread lock contention and per-call `io_uring_setup` overhead. When `io_uring`
//! is unavailable (`ENOSYS`/`EPERM`), `is_available()` returns `false` and every helper
//! transparently falls back to the equivalent POSIX `libc` syscall (`libc::poll` +
//! `libc::read` for [`read_with_timeout`]).
//!
//! [`read_with_timeout`] submits an `IOSQE_IO_LINK` pair (`opcode::Read` linked with
//! `opcode::LinkTimeout`) and always reaps **both** CQEs before returning (retrying on
//! `EINTR`) so caller buffers and the stack `Timespec` remain valid for the entire kernel
//! lifetime of the request.

use core::cell::RefCell;
use core::ffi::CStr;
use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use io_uring::squeue::{self, Flags};
use io_uring::types::{Fd, Timespec};
use io_uring::{IoUring, opcode};

use crate::sched::poller_io_uring::{
    LinkedReadOutcome, clamp_io_len, classify_linked_read_outcome, cqe_result_to_errno,
    duration_to_timer_timespec_parts, is_uring_unavailable_errno, open_ring,
};

const TLS_RING_ENTRIES: u32 = 64;
const SINGLE_OP_UDATA: u64 = 1;
const LINK_READ_UDATA: u64 = 2;
const LINK_TIMEOUT_UDATA: u64 = 3;

enum TlsUring {
    Uninitialized,
    Ready(Box<IoUring>),
    Unavailable,
}

thread_local! {
    static TLS_URING: RefCell<TlsUring> = const { RefCell::new(TlsUring::Uninitialized) };
}

/// Runs `f` with the current thread's cached `IoUring`, returning `None` if `io_uring` is
/// unavailable or already mutably borrowed on this thread.
fn with_ring<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut IoUring) -> R,
{
    TLS_URING.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        if matches!(*guard, TlsUring::Uninitialized) {
            *guard = match open_ring(TLS_RING_ENTRIES) {
                Ok(Some(ring)) => TlsUring::Ready(Box::new(ring)),
                // File operations have always been able to retry with
                // ordinary syscalls even when ring allocation fails.
                Ok(None) | Err(_) => TlsUring::Unavailable,
            };
        }
        match &mut *guard {
            TlsUring::Ready(ring) => Some(f(ring)),
            TlsUring::Uninitialized | TlsUring::Unavailable => None,
        }
    })
}

/// Returns `true` if a real thread-local Linux `io_uring` ring is available on this thread.
pub fn is_available() -> bool {
    with_ring(|_| true).unwrap_or(false)
}

/// Pushes a single SQE with `SINGLE_OP_UDATA` and waits until its CQE is reaped (retrying `EINTR`).
///
/// # Safety
/// Caller guarantees all pointers referenced by `entry` remain valid for the entire duration
/// of this call until the matching CQE is reaped.
// KANI: proof_uring_inflight_buffer_ownership_lifecycle
unsafe fn submit_one(ring: &mut IoUring, entry: &squeue::Entry) -> io::Result<usize> {
    // SAFETY: Caller guarantees every pointer inside `entry` stays alive until CQE completion.
    // KANI: proof_uring_inflight_buffer_ownership_lifecycle
    let pushed = unsafe { ring.submission().push(entry) };
    if pushed.is_err() {
        ring.submit()?;
        // SAFETY: Same lifetime invariant as above after flushing a full SQ.
        // KANI: proof_uring_inflight_buffer_ownership_lifecycle
        unsafe {
            ring.submission()
                .push(entry)
                .map_err(|_| io::Error::from_raw_os_error(libc::EAGAIN))?;
        }
    }

    loop {
        if let Err(err) = ring.submit_and_wait(1)
            && err.kind() != io::ErrorKind::Interrupted
        {
            // Keep polling if the CQE might already be pending; otherwise surface the error.
            if ring.completion().is_empty() {
                return Err(err);
            }
        }
        let mut found = None;
        for cqe in ring.completion() {
            if cqe.user_data() == SINGLE_OP_UDATA {
                found = Some(cqe.result());
            }
        }
        if let Some(res) = found {
            return cqe_result_to_errno(res).map_err(io::Error::from_raw_os_error);
        }
    }
}

#[inline]
fn should_fallback_on_err(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(is_uring_unavailable_errno)
}

#[inline]
fn try_uring<F, T>(f: F) -> Option<io::Result<T>>
where
    F: FnOnce(&mut IoUring) -> io::Result<T>,
{
    let res = with_ring(f)?;
    if res.as_ref().is_err_and(should_fallback_on_err) {
        None
    } else {
        Some(res)
    }
}

/// Positional read from `fd` at `offset` into `buf` (via `io_uring` `Read` or `libc::pread`).
pub fn pread(fd: RawFd, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = clamp_io_len(buf.len());
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Read::new(Fd(fd), buf.as_mut_ptr(), len)
            .offset(offset)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `buf` is exclusively borrowed and stays live until `submit_one` reaps the CQE.
        // KANI: proof_uring_inflight_buffer_ownership_lifecycle
        unsafe { submit_one(ring, &entry) }
    }) {
        return res;
    }

    let off =
        libc::off_t::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `buf` points to `len` writable bytes; fallback when `io_uring` is unavailable.
    // KANI: proof_uring_timespec_and_errno_conversion
    let n = unsafe {
        libc::pread(
            fd,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            len as usize,
            off,
        )
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Positional write of `buf` to `fd` at `offset` (via `io_uring` `Write` or `libc::pwrite`).
pub fn pwrite(fd: RawFd, buf: &[u8], offset: u64) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = clamp_io_len(buf.len());
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Write::new(Fd(fd), buf.as_ptr(), len)
            .offset(offset)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `buf` is borrowed and stays live until `submit_one` reaps the CQE.
        // KANI: proof_uring_inflight_buffer_ownership_lifecycle
        unsafe { submit_one(ring, &entry) }
    }) {
        return res;
    }

    let off =
        libc::off_t::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `buf` points to `len` readable bytes; fallback when `io_uring` is unavailable.
    // KANI: proof_uring_timespec_and_errno_conversion
    let n = unsafe { libc::pwrite(fd, buf.as_ptr().cast::<libc::c_void>(), len as usize, off) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Stream read from `fd` at its current file offset (`offset = u64::MAX` in `io_uring`).
pub fn read_stream(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = clamp_io_len(buf.len());
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Read::new(Fd(fd), buf.as_mut_ptr(), len)
            .offset(u64::MAX)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `buf` is exclusively borrowed and stays live until `submit_one` reaps the CQE.
        // KANI: proof_uring_inflight_buffer_ownership_lifecycle
        unsafe { submit_one(ring, &entry) }
    }) {
        return res;
    }

    // SAFETY: `buf` points to `len` writable bytes; fallback when `io_uring` is unavailable.
    // KANI: proof_uring_timespec_and_errno_conversion
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), len as usize) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Stream write of `buf` to `fd` at its current file offset (`offset = u64::MAX` in `io_uring`).
pub fn write_stream(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = clamp_io_len(buf.len());
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Write::new(Fd(fd), buf.as_ptr(), len)
            .offset(u64::MAX)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `buf` is borrowed and stays live until `submit_one` reaps the CQE.
        // KANI: proof_uring_inflight_buffer_ownership_lifecycle
        unsafe { submit_one(ring, &entry) }
    }) {
        return res;
    }

    // SAFETY: `buf` points to `len` readable bytes; fallback when `io_uring` is unavailable.
    // KANI: proof_uring_timespec_and_errno_conversion
    let n = unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), len as usize) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Flushes `fd` via `io_uring` `Fsync` (or `libc::fsync`).
pub fn fsync(fd: RawFd) -> io::Result<()> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Fsync::new(Fd(fd))
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `Fsync` takes no user-space memory pointers.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| ());
    }

    // SAFETY: `libc::fsync` operates purely on an integer descriptor.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe { libc::fsync(fd) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Opens `c_path` relative to `AT_FDCWD` via `io_uring` `OpenAt` (or `libc::openat`).
pub fn open_at(c_path: &CStr, flags: i32, mode: libc::mode_t) -> io::Result<RawFd> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::OpenAt::new(Fd(libc::AT_FDCWD), c_path.as_ptr())
            .flags(flags)
            .mode(mode)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `c_path` is a valid NUL-terminated string kept alive until `submit_one` returns.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|fd| fd as RawFd);
    }

    // SAFETY: `c_path` is a valid NUL-terminated C string.
    // KANI: proof_uring_timespec_and_errno_conversion
    let fd = unsafe { libc::openat(libc::AT_FDCWD, c_path.as_ptr(), flags, mode) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

/// Closes `fd` via `io_uring` `Close` (or `libc::close`).
pub fn close_fd(fd: RawFd) -> io::Result<()> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Close::new(Fd(fd))
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `Close` takes no user-space memory pointers.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| ());
    }

    // SAFETY: Caller transfers ownership of `fd` to close.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe { libc::close(fd) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Queries extended file metadata for `c_path` via `io_uring` `Statx` (or `libc::statx`).
pub fn statx_path(c_path: &CStr, follow_symlinks: bool) -> io::Result<libc::statx> {
    let flags = if follow_symlinks {
        0
    } else {
        libc::AT_SYMLINK_NOFOLLOW
    };
    let mask = libc::STATX_BASIC_STATS;
    // SAFETY: `libc::statx` is a plain C POD struct where all-zeroes is a valid initial state.
    // KANI: proof_uring_timespec_and_errno_conversion
    let mut stx: libc::statx = unsafe { core::mem::zeroed() };

    if let Some(res) = try_uring(|ring| {
        let entry = opcode::Statx::new(
            Fd(libc::AT_FDCWD),
            c_path.as_ptr(),
            (&mut stx as *mut libc::statx).cast::<io_uring::types::statx>(),
        )
        .flags(flags)
        .mask(mask)
        .build()
        .user_data(SINGLE_OP_UDATA);
        // SAFETY: `c_path` and `stx` stay alive until `submit_one` reaps the CQE.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| stx);
    }

    // SAFETY: `c_path` is NUL-terminated and `&mut stx` points to writable `libc::statx`.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe { libc::statx(libc::AT_FDCWD, c_path.as_ptr(), flags, mask, &mut stx) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(stx)
    }
}

/// Creates directory `c_path` via `io_uring` `MkDirAt` (or `libc::mkdirat`).
pub fn mkdir_at(c_path: &CStr, mode: libc::mode_t) -> io::Result<()> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::MkDirAt::new(Fd(libc::AT_FDCWD), c_path.as_ptr())
            .mode(mode)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `c_path` stays alive until `submit_one` reaps the CQE.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| ());
    }

    // SAFETY: `c_path` is a valid NUL-terminated C string.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe { libc::mkdirat(libc::AT_FDCWD, c_path.as_ptr(), mode) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Unlinks `c_path` (`flags` = `0` or `libc::AT_REMOVEDIR`) via `io_uring` `UnlinkAt` (or `libc::unlinkat`).
pub fn unlink_at(c_path: &CStr, flags: i32) -> io::Result<()> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::UnlinkAt::new(Fd(libc::AT_FDCWD), c_path.as_ptr())
            .flags(flags)
            .build()
            .user_data(SINGLE_OP_UDATA);
        // SAFETY: `c_path` stays alive until `submit_one` reaps the CQE.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| ());
    }

    // SAFETY: `c_path` is a valid NUL-terminated C string.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe { libc::unlinkat(libc::AT_FDCWD, c_path.as_ptr(), flags) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Renames `old_c` to `new_c` via `io_uring` `RenameAt` (or `libc::renameat`).
pub fn rename_at(old_c: &CStr, new_c: &CStr) -> io::Result<()> {
    if let Some(res) = try_uring(|ring| {
        let entry = opcode::RenameAt::new(
            Fd(libc::AT_FDCWD),
            old_c.as_ptr(),
            Fd(libc::AT_FDCWD),
            new_c.as_ptr(),
        )
        .build()
        .user_data(SINGLE_OP_UDATA);
        // SAFETY: `old_c` and `new_c` stay alive until `submit_one` reaps the CQE.
        // KANI: proof_uring_timespec_and_errno_conversion
        unsafe { submit_one(ring, &entry) }
    }) {
        return res.map(|_| ());
    }

    // SAFETY: Both `old_c` and `new_c` are valid NUL-terminated C strings.
    // KANI: proof_uring_timespec_and_errno_conversion
    let rc = unsafe {
        libc::renameat(
            libc::AT_FDCWD,
            old_c.as_ptr(),
            libc::AT_FDCWD,
            new_c.as_ptr(),
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}

/// Reads the entire file at `path` into a `Vec<u8>` using `io_uring` (`open_at` + `read_stream` + `close_fd`).
pub fn read_file_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let c_path = path_to_cstring(path)?;
    let fd = open_at(&c_path, libc::O_RDONLY | libc::O_CLOEXEC, 0)?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    let res = loop {
        match read_stream(fd, &mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(err),
        }
    };
    let _ = close_fd(fd);
    res.map(|()| out)
}

/// Writes `data` to `path` using `io_uring` (`open_at` + `write_stream` + `close_fd`).
pub fn write_file_bytes(
    path: &Path,
    data: &[u8],
    flags: i32,
    mode: libc::mode_t,
) -> io::Result<()> {
    let c_path = path_to_cstring(path)?;
    let fd = open_at(&c_path, flags | libc::O_CLOEXEC, mode)?;
    let mut written = 0usize;
    let res = loop {
        if written >= data.len() {
            break Ok(());
        }
        match write_stream(fd, &data[written..]) {
            Ok(0) => {
                break Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(err),
        }
    };
    let close_res = close_fd(fd);
    res.and(close_res)
}

/// Reads from `fd` into `buf` with a bounded timeout of `timeout_ms` milliseconds using an
/// `IOSQE_IO_LINK` pair (`opcode::Read` linked with `opcode::LinkTimeout`).
///
/// On timeout, returns `Err(io::Error::from_raw_os_error(libc::ETIMEDOUT))` (so
/// `err.kind() == io::ErrorKind::TimedOut`).
pub fn read_with_timeout(fd: RawFd, buf: &mut [u8], timeout_ms: u64) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let len = clamp_io_len(buf.len());
    let (secs, nanos) = duration_to_timer_timespec_parts(Duration::from_millis(timeout_ms));
    let ts = Timespec::new().sec(secs).nsec(nanos);

    if let Some(res) = try_uring(|ring| {
        let need_flush = {
            let sq = ring.submission();
            sq.len() + 2 > sq.capacity()
        };
        if need_flush {
            ring.submit()?;
        }
        let read_entry = opcode::Read::new(Fd(fd), buf.as_mut_ptr(), len)
            .offset(u64::MAX)
            .build()
            .flags(Flags::IO_LINK)
            .user_data(LINK_READ_UDATA);
        let timeout_entry = opcode::LinkTimeout::new(&ts as *const Timespec)
            .build()
            .user_data(LINK_TIMEOUT_UDATA);

        {
            let mut sq = ring.submission();
            // SAFETY: Both `buf` and `ts` stay pinned on this stack frame until both
            // `LINK_READ_UDATA` and `LINK_TIMEOUT_UDATA` CQEs are reaped below.
            // KANI: proof_uring_linked_read_timeout_classification
            unsafe {
                sq.push(&read_entry)
                    .map_err(|_| io::Error::from_raw_os_error(libc::EAGAIN))?;
                sq.push(&timeout_entry)
                    .map_err(|_| io::Error::from_raw_os_error(libc::EAGAIN))?;
            }
        }

        let mut read_res: Option<i32> = None;
        let mut timeout_res: Option<i32> = None;
        let mut submitted = false;
        while read_res.is_none() || timeout_res.is_none() {
            let need = usize::from(read_res.is_none()) + usize::from(timeout_res.is_none());
            match ring.submit_and_wait(need) {
                Ok(_) => submitted = true,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    // Retry without returning early so `buf` and `ts` remain valid!
                }
                Err(err) if !submitted && should_fallback_on_err(&err) => {
                    return Err(err);
                }
                Err(_) if submitted => {
                    // Both SQEs were already submitted; keep reaping CQEs before unwinding stack.
                }
                Err(err) => return Err(err),
            }
            for cqe in ring.completion() {
                match cqe.user_data() {
                    LINK_READ_UDATA => read_res = Some(cqe.result()),
                    LINK_TIMEOUT_UDATA => timeout_res = Some(cqe.result()),
                    _ => {}
                }
            }
        }

        let r = read_res.unwrap_or(-libc::EIO);
        let t = timeout_res.unwrap_or(-libc::ECANCELED);
        match classify_linked_read_outcome(r, t, libc::ECANCELED, libc::ETIME) {
            LinkedReadOutcome::Bytes(n) => Ok(n),
            LinkedReadOutcome::TimedOut => Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
            LinkedReadOutcome::Error(errno) => Err(io::Error::from_raw_os_error(errno)),
        }
    }) {
        return res;
    }

    // Fallback when `io_uring` is unavailable: `libc::poll` + `libc::read`.
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let poll_ms = timeout_ms.min(i32::MAX as u64) as i32;
    // SAFETY: `&mut pfd` is a valid 1-element `pollfd` array.
    // KANI: proof_uring_linked_read_timeout_classification
    let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
    if rc == 0 {
        return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
    }
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `buf` points to `len` writable bytes.
    // KANI: proof_uring_linked_read_timeout_classification
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), len as usize) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    #[test]
    fn file_operations_follow_the_selected_backend() {
        assert_eq!(is_available(), !cfg!(feature = "test-epoll"));

        let base = std::env::temp_dir().join(format!("finch_uring_fs_test_{}", std::process::id()));
        let base_c = path_to_cstring(&base).expect("base cstr");
        let _ = std::fs::remove_dir_all(&base);
        mkdir_at(&base_c, 0o755).expect("mkdir_at");

        let f1 = base.join("a.txt");
        let f2 = base.join("b.txt");
        let f1_c = path_to_cstring(&f1).expect("f1 cstr");
        let f2_c = path_to_cstring(&f2).expect("f2 cstr");

        let fd = open_at(
            &f1_c,
            libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644,
        )
        .expect("open_at");
        assert_eq!(pwrite(fd, b"hello world", 0).expect("pwrite"), 11);
        fsync(fd).expect("fsync");
        let mut buf = [0u8; 11];
        assert_eq!(pread(fd, &mut buf, 0).expect("pread"), 11);
        assert_eq!(&buf, b"hello world");
        close_fd(fd).expect("close_fd");

        let stx = statx_path(&f1_c, true).expect("statx_path");
        assert_eq!(stx.stx_size, 11);

        rename_at(&f1_c, &f2_c).expect("rename_at");
        assert_eq!(
            read_file_bytes(&f2).expect("read_file_bytes"),
            b"hello world"
        );

        write_file_bytes(
            &f2,
            b"updated",
            libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
            0o644,
        )
        .expect("write_file_bytes");
        assert_eq!(read_file_bytes(&f2).expect("read_file_bytes 2"), b"updated");

        unlink_at(&f2_c, 0).expect("unlink_at file");
        unlink_at(&base_c, libc::AT_REMOVEDIR).expect("unlink_at dir");
    }

    #[test]
    fn uring_fs_read_with_timeout_data_and_timeout() {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let rfd = fds[0];
        let wfd = fds[1];

        let mut buf = [0u8; 16];
        let err = read_with_timeout(rfd, &mut buf, 25).expect_err("should time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));

        assert_eq!(write_stream(wfd, b"ping").expect("write pipe"), 4);
        let n = read_with_timeout(rfd, &mut buf, 500).expect("should read data");
        assert_eq!(n, 4);
        assert_eq!(&buf[..4], b"ping");

        close_fd(rfd).expect("close rfd");
        close_fd(wfd).expect("close wfd");
    }
}
