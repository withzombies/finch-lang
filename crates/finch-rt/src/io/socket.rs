//! Non-blocking TCP and UDP sockets share the platform poller with independent
//! read and write direction queues (`guide/src/files-and-networking.md#connecting-a-client-and-full-duplex-socket-sharing`,
//! `guide/src/files-and-networking.md`).
//!
//! Key guarantees:
//! - Sockets are `Send + Sync` reference-counted handles (`Arc<SocketInner>`).
//! - Read and write directions have completely separate locks and wait queues so a
//!   concurrent reader and writer NEVER deadlock each other (even when the reader parks first).
//! - No internal lock is ever held across a park.
//! - Two concurrent reads/writes serialize cleanly per direction; cancelling a queued or
//!   active waiter removes ONLY that operation and passes the turn to the next live waiter.
//! - `close()` is idempotent, wakes all active & queued waiters with `IoError::Closed`,
//!   and closes the native OS file descriptor exactly once after in-flight syscalls finish.

use core::ffi::c_void;
use std::collections::VecDeque;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use crate::sched::park::{WakeDecision, WakeReason, WakeReasons};
use crate::sched::poller_kqueue::{EnqueueCallback, KqueuePoller, PollDirection, PollToken};
use crate::sched::task::Task;
use crate::sched::worker::{active_runtime_inner, current_task, park_current_task};

/// Unified I/O error type for Finch `Socket`, `Listener`, and `File` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// Resource was explicitly closed (or peer closed unexpectedly on write).
    Closed,
    /// Non-blocking operation would block without a runtime poller.
    WouldBlock,
    /// Operation timed out.
    TimedOut,
    /// Calling task was cancelled before committing progress.
    Cancelled,
    /// Operation is unsupported for this descriptor (e.g. `pread` / `reader()` on a pipe).
    Unsupported,
    /// Invalid argument or malformed address/path.
    InvalidInput,
    /// Peer refused the connection.
    ConnectionRefused,
    /// Broken pipe / connection reset.
    BrokenPipe,
    /// Name service failure, preserved separately from the TCP stage.
    Lookup(super::resolver::ResolveError),
    /// Other OS `errno` value.
    Os(i32),
}

impl IoError {
    /// Maps a POSIX `errno` value into an `IoError`.
    pub fn from_errno(errno: i32) -> Self {
        match errno {
            libc::EAGAIN => Self::WouldBlock,
            libc::ECANCELED => Self::Cancelled,
            libc::ESPIPE | libc::ENOTSUP => Self::Unsupported,
            #[cfg(not(target_os = "linux"))]
            libc::EOPNOTSUPP => Self::Unsupported,
            libc::EINVAL => Self::InvalidInput,
            libc::ECONNREFUSED => Self::ConnectionRefused,
            libc::EPIPE | libc::ECONNRESET => Self::BrokenPipe,
            libc::ETIMEDOUT => Self::TimedOut,
            libc::EBADF => Self::Closed,
            other => Self::Os(other),
        }
    }

    /// Converts an `IoError` into a negative C ABI `errno` return value.
    pub const fn to_neg_errno(self) -> i32 {
        match self {
            Self::Closed => -libc::EBADF,
            Self::WouldBlock => -libc::EAGAIN,
            Self::TimedOut => -libc::ETIMEDOUT,
            Self::Cancelled => -libc::ECANCELED,
            Self::Unsupported => -libc::ENOTSUP,
            Self::InvalidInput => -libc::EINVAL,
            Self::ConnectionRefused => -libc::ECONNREFUSED,
            Self::BrokenPipe => -libc::EPIPE,
            Self::Lookup(super::resolver::ResolveError::TimedOut) => -libc::ETIMEDOUT,
            Self::Lookup(_) => -libc::EHOSTUNREACH,
            Self::Os(code) => -code.abs(),
        }
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "resource closed"),
            Self::WouldBlock => write!(f, "operation would block"),
            Self::TimedOut => write!(f, "operation timed out"),
            Self::Cancelled => write!(f, "operation cancelled"),
            Self::Unsupported => write!(f, "operation unsupported"),
            Self::InvalidInput => write!(f, "invalid input"),
            Self::ConnectionRefused => write!(f, "connection refused"),
            Self::BrokenPipe => write!(f, "broken pipe"),
            Self::Lookup(error) => write!(f, "host lookup failed ({error:?})"),
            Self::Os(code) => write!(f, "os error {code}"),
        }
    }
}

impl std::error::Error for IoError {}

/// Builds a POSIX/BSD `libc::sockaddr_in` with network-byte-order port and IPv4 address.
pub(crate) fn build_sockaddr_in(addr: SocketAddrV4) -> libc::sockaddr_in {
    let octets = addr.ip().octets();
    libc::sockaddr_in {
        #[cfg(target_os = "macos")]
        sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: addr.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(octets),
        },
        sin_zero: [0; 8],
    }
}

/// Extracts host-byte-order TCP port from a `libc::sockaddr_in`.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn sockaddr_in_port(sa: &libc::sockaddr_in) -> u16 {
    u16::from_be(sa.sin_port)
}

/// Stream socket type flags (`SOCK_NONBLOCK | SOCK_CLOEXEC` atomically on Linux).
#[inline]
const fn stream_socket_type() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        libc::SOCK_STREAM
    }
}

/// Writes `buf` to a live non-blocking socket FD, suppressing `SIGPIPE` on Linux via `MSG_NOSIGNAL`.
///
/// # Safety
/// `raw_fd` must be a valid open socket descriptor guarded against concurrent close.
#[inline]
// KANI: proof_socket_c_abi_handle_and_slice_guards
unsafe fn send_socket_nonblock(raw_fd: RawFd, buf: &[u8]) -> isize {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `raw_fd` is guarded live by caller and `buf` is a valid readable slice.
        // KANI: proof_socket_c_abi_handle_and_slice_guards
        unsafe {
            libc::send(
                raw_fd,
                buf.as_ptr().cast::<c_void>(),
                buf.len(),
                libc::MSG_NOSIGNAL,
            )
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: `raw_fd` is guarded live by caller and `buf` is a valid readable slice.
        // KANI: proof_socket_c_abi_handle_and_slice_guards
        unsafe { libc::write(raw_fd, buf.as_ptr().cast::<c_void>(), buf.len()) }
    }
}

/// Configures `O_NONBLOCK`, `FD_CLOEXEC`, and macOS `SO_NOSIGPIPE` on a socket FD.
#[cfg(not(target_os = "linux"))]
fn configure_socket_fd(fd: RawFd) -> Result<(), IoError> {
    // SAFETY: `fd` is a valid open socket descriptor.
    // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if fl < 0 {
        return Err(IoError::from_errno(last_errno()));
    }
    // SAFETY: Setting `O_NONBLOCK` on a valid open socket descriptor.
    // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
    if unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
        return Err(IoError::from_errno(last_errno()));
    }
    // SAFETY: Setting `FD_CLOEXEC` on a valid open socket descriptor.
    // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
    let fd_fl = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_fl >= 0 {
        // SAFETY: `fd` is valid and `FD_CLOEXEC` is a valid descriptor flag.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        unsafe {
            let _ = libc::fcntl(fd, libc::F_SETFD, fd_fl | libc::FD_CLOEXEC);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let yes: libc::c_int = 1;
        // SAFETY: `fd` is a valid socket descriptor and `&yes` points to a `c_int` of size 4.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&yes as *const libc::c_int).cast::<c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(IoError::from_errno(last_errno()));
        }
    }
    Ok(())
}

#[inline]
fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

struct OsDirWaiter {
    done: Mutex<Option<WakeReason>>,
    cv: Condvar,
}

enum DirWaiterNotify {
    GreenTask {
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    },
    OsThread(Arc<OsDirWaiter>),
}

struct DirWaiter {
    id: u64,
    notify: DirWaiterNotify,
}

impl DirWaiter {
    fn wake(&self, reason: WakeReason) {
        match &self.notify {
            DirWaiterNotify::GreenTask {
                task,
                wait_gen,
                on_enqueue,
            } => {
                let decision = task.park.wake(*wait_gen, reason);
                if decision == WakeDecision::EnqueueOnce {
                    on_enqueue(Arc::clone(task));
                }
            }
            DirWaiterNotify::OsThread(os) => {
                let mut slot = os.done.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(reason);
                    os.cv.notify_one();
                }
            }
        }
    }
}

struct DirectionQueue {
    active: Option<u64>,
    queue: VecDeque<Arc<DirWaiter>>,
    closed: bool,
}

impl DirectionQueue {
    fn new() -> Self {
        Self {
            active: None,
            queue: VecDeque::new(),
            closed: false,
        }
    }
}

struct DirectionTurnGuard<'a> {
    dir: &'a Mutex<DirectionQueue>,
    waiter_id: u64,
}

impl Drop for DirectionTurnGuard<'_> {
    fn drop(&mut self) {
        let next = {
            let mut q = self.dir.lock().unwrap_or_else(|e| e.into_inner());
            if q.active == Some(self.waiter_id) {
                if q.closed {
                    q.active = None;
                    None
                } else if let Some(next_waiter) = q.queue.pop_front() {
                    q.active = Some(next_waiter.id);
                    Some(next_waiter)
                } else {
                    q.active = None;
                    None
                }
            } else {
                None
            }
        };
        if let Some(w) = next {
            // Committed turn grant!
            w.wake(WakeReason::Grant {
                payload: w.id as usize,
            });
        }
    }
}

fn acquire_direction_turn<'a>(
    dir: &'a Mutex<DirectionQueue>,
    poller_enqueue: Option<&EnqueueCallback>,
) -> Result<DirectionTurnGuard<'a>, IoError> {
    let my_id = NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed);

    // Fast path: check cancellation before joining queue.
    super::deadline::check_cancellation()?;

    // Attempt immediate acquisition under lock.
    {
        let mut q = dir.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return Err(IoError::Closed);
        }
        if q.active.is_none() {
            q.active = Some(my_id);
            return Ok(DirectionTurnGuard {
                dir,
                waiter_id: my_id,
            });
        }
    }

    // Contended path: queue a waiter and park without holding `dir` lock!
    if let (Some(task), Some(on_enqueue)) = (current_task(), poller_enqueue) {
        let wait_gen = task.park.prepare_wait();
        let waiter = Arc::new(DirWaiter {
            id: my_id,
            notify: DirWaiterNotify::GreenTask {
                task: Arc::clone(&task),
                wait_gen,
                on_enqueue: Arc::clone(on_enqueue),
            },
        });

        let immediate = {
            let mut q = dir.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                Some(Err(IoError::Closed))
            } else if q.active.is_none() {
                q.active = Some(my_id);
                Some(Ok(()))
            } else {
                q.queue.push_back(Arc::clone(&waiter));
                None
            }
        };

        if let Some(res) = immediate {
            let _ = task.park.abort_wait_before_switch(wait_gen);
            res?;
            return Ok(DirectionTurnGuard {
                dir,
                waiter_id: my_id,
            });
        }

        // Recheck cancellation after queuing; if cancelled before switching, withdraw cleanly!
        if task.park.is_cancel_active() {
            let outcome = task.park.abort_wait_before_switch(wait_gen);
            return finish_cancelled_turn_wait(dir, my_id, outcome.committed_grant.is_some());
        }

        let outcome = park_current_task(wait_gen);
        let got_grant = outcome.committed_grant == Some(my_id as usize);

        if outcome.reasons.contains(WakeReasons::CLOSED) && !got_grant {
            return Err(IoError::Closed);
        }

        if outcome.cancel_requested {
            // If turn was ALREADY granted to us before cancel, `finish_cancelled_turn_wait`
            // hands the turn to the next live waiter so no queued peer stalls!
            return finish_cancelled_turn_wait(dir, my_id, got_grant);
        }

        if got_grant {
            // Check whether socket closed right after grant.
            let closed = dir.lock().unwrap_or_else(|e| e.into_inner()).closed;
            if closed {
                let guard = DirectionTurnGuard {
                    dir,
                    waiter_id: my_id,
                };
                drop(guard);
                return Err(IoError::Closed);
            }
            return Ok(DirectionTurnGuard {
                dir,
                waiter_id: my_id,
            });
        }

        Err(IoError::Closed)
    } else {
        // Fallback for non-green OS threads calling Socket operations directly.
        let os_waiter = Arc::new(OsDirWaiter {
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        let waiter = Arc::new(DirWaiter {
            id: my_id,
            notify: DirWaiterNotify::OsThread(Arc::clone(&os_waiter)),
        });
        {
            let mut q = dir.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return Err(IoError::Closed);
            }
            if q.active.is_none() {
                q.active = Some(my_id);
                return Ok(DirectionTurnGuard {
                    dir,
                    waiter_id: my_id,
                });
            }
            q.queue.push_back(Arc::clone(&waiter));
        }

        let mut slot = os_waiter.done.lock().unwrap_or_else(|e| e.into_inner());
        while slot.is_none() {
            slot = os_waiter.cv.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
        match *slot {
            Some(WakeReason::Grant { .. }) => Ok(DirectionTurnGuard {
                dir,
                waiter_id: my_id,
            }),
            _ => Err(IoError::Closed),
        }
    }
}

fn finish_cancelled_turn_wait<'a>(
    dir: &'a Mutex<DirectionQueue>,
    my_id: u64,
    had_grant: bool,
) -> Result<DirectionTurnGuard<'a>, IoError> {
    let next_to_wake = {
        let mut q = dir.lock().unwrap_or_else(|e| e.into_inner());
        if q.active == Some(my_id) || had_grant {
            // Turn was committed to us; pass it cleanly to the next live waiter!
            if q.active == Some(my_id) {
                if let Some(next_w) = q.queue.pop_front() {
                    q.active = Some(next_w.id);
                    Some(next_w)
                } else {
                    q.active = None;
                    None
                }
            } else {
                None
            }
        } else {
            // Still queued -> remove only ourselves!
            q.queue.retain(|w| w.id != my_id);
            None
        }
    };
    if let Some(w) = next_to_wake {
        w.wake(WakeReason::Grant {
            payload: w.id as usize,
        });
    }
    Err(IoError::Cancelled)
}

pub(crate) mod udp;
pub use udp::UdpSocket;

/// Hold the native descriptor only during a nonblocking operation and while
/// registering interest. UDP keeps its typed owner for safe send_to/recv_from.
struct SocketInner<F: AsRawFd + IntoRawFd = RawFd> {
    fd: RwLock<Option<F>>,
    closed: AtomicBool,
    native_closes: AtomicUsize,
    poller: Option<(Arc<KqueuePoller>, PollToken, EnqueueCallback)>,
    read_dir: Mutex<DirectionQueue>,
    write_dir: Mutex<DirectionQueue>,
}

impl<F: AsRawFd + IntoRawFd> SocketInner<F> {
    fn from_configured_fd(fd: F) -> Arc<Self> {
        let poller = active_runtime_inner().map(|rt| {
            let token = rt.poller.register_fd(fd.as_raw_fd());
            let cb = rt.enqueue_callback();
            (Arc::clone(&rt.poller), token, cb)
        });
        Arc::new(Self {
            fd: RwLock::new(Some(fd)),
            closed: AtomicBool::new(false),
            native_closes: AtomicUsize::new(0),
            poller,
            read_dir: Mutex::new(DirectionQueue::new()),
            write_dir: Mutex::new(DirectionQueue::new()),
        })
    }

    fn close_once(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }

        // Wake all queued read & write waiters with `Closed`.
        let queued_readers: Vec<_> = {
            let mut q = self.read_dir.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.queue.drain(..).collect()
        };
        let queued_writers: Vec<_> = {
            let mut q = self.write_dir.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.queue.drain(..).collect()
        };
        for w in queued_readers {
            w.wake(WakeReason::Closed);
        }
        for w in queued_writers {
            w.wake(WakeReason::Closed);
        }

        // Take `raw_fd` under `fd.write()` BEFORE deregistering & closing so no concurrent
        // `arm_waiter` or non-blocking syscall can ever race `kevent(EV_ADD)` against a
        // closed/recycled FD. Drop `fd.write()` before calling `poller.close_token` to keep
        // lock order strictly `fd -> slots` (deadlock-free).
        let raw_fd = self.fd.write().unwrap_or_else(|e| e.into_inner()).take();

        // Deregister from `kqueue` and wake any active parked read/write waiters while `raw_fd`
        // is still open (not yet recycled by the kernel).
        if let Some((poller, token, _)) = &self.poller {
            poller.close_token(*token);
        }

        if let Some(owner) = raw_fd {
            let fd = owner.into_raw_fd();
            // SAFETY: `fd` was owned exclusively by this `SocketInner`, all in-flight syscalls
            // and `arm_waiter` calls have completed, and it is closed once here.
            // KANI: proof_socket_c_abi_handle_and_slice_guards
            unsafe {
                let _ = libc::close(fd);
            }
            self.native_closes.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn wait_for_readiness<T>(
        &self,
        direction: PollDirection,
        deadline: Option<super::deadline::Deadline>,
        mut try_op: impl FnMut(&F) -> Result<T, IoError>,
    ) -> Result<T, IoError> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(IoError::Closed);
            }
            if let Some(task) = current_task()
                && task.park.is_cancel_active()
            {
                return Err(IoError::Cancelled);
            }

            if let Some(limit) = deadline {
                limit.remaining()?;
            }
            // Hold read guard on `fd` ONLY across the brief non-blocking syscall!
            let attempt = {
                let fd_guard = self.fd.read().unwrap_or_else(|e| e.into_inner());
                let Some(raw_fd) = fd_guard.as_ref() else {
                    return Err(IoError::Closed);
                };
                try_op(raw_fd)
            };

            match attempt {
                Ok(n) => return Ok(n),
                Err(IoError::WouldBlock) => {
                    if let (Some(task), Some((poller, token, on_enqueue))) =
                        (current_task(), &self.poller)
                    {
                        let wait_gen = task.park.prepare_wait();

                        // Hold `self.fd.read()` across `poller.arm_waiter` and the pre-park
                        // retry (strictly released BEFORE `park_current_task`) so `close_once()`
                        // cannot recycle the OS FD while `kevent(EV_ADD)` is in flight.
                        let pre_park_result = {
                            let fd_guard = self.fd.read().unwrap_or_else(|e| e.into_inner());
                            let Some(raw_fd) = fd_guard.as_ref() else {
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            };

                            if poller
                                .arm_waiter(
                                    *token,
                                    direction,
                                    Arc::clone(&task),
                                    wait_gen,
                                    Arc::clone(on_enqueue),
                                )
                                .is_err()
                            {
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            }

                            // `guide/src/green-threads.md`: publish readiness interest, THEN recheck close,
                            // cancellation, and retry the non-blocking op BEFORE sleeping!
                            if self.closed.load(Ordering::Acquire) {
                                poller.disarm_waiter(*token, direction, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            }
                            if task.park.is_cancel_active() {
                                poller.disarm_waiter(*token, direction, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Cancelled);
                            }

                            try_op(raw_fd)
                        };

                        match pre_park_result {
                            Ok(n) => {
                                poller.disarm_waiter(*token, direction, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Ok(n);
                            }
                            Err(IoError::WouldBlock) => {}
                            Err(other) => {
                                poller.disarm_waiter(*token, direction, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(other);
                            }
                        }

                        // A DNS exchange can have a shorter budget than the
                        // enclosing task. Arm one timer for this same wait,
                        // so a stale expiry cannot wake a later operation.
                        let timer = if let Some(limit) = deadline {
                            let alarm = limit.remaining().and_then(|remaining| {
                                poller
                                    .schedule_timer(
                                        remaining,
                                        task.clone(),
                                        wait_gen,
                                        Arc::clone(on_enqueue),
                                    )
                                    .map_err(|_| IoError::Closed)
                            });
                            match alarm {
                                Ok(timer) => Some(timer),
                                Err(err) => {
                                    poller.disarm_waiter(*token, direction, wait_gen);
                                    let _ = task.park.abort_wait_before_switch(wait_gen);
                                    return Err(err);
                                }
                            }
                        } else {
                            None
                        };
                        let outcome = park_current_task(wait_gen);
                        if let Some(timer) = timer {
                            poller.cancel_timer(timer);
                        }
                        poller.disarm_waiter(*token, direction, wait_gen);

                        if outcome.reasons.contains(WakeReasons::CLOSED)
                            || self.closed.load(Ordering::Acquire)
                        {
                            return Err(IoError::Closed);
                        }
                        if outcome.cancel_requested {
                            return Err(IoError::Cancelled);
                        }
                        continue;
                    } else {
                        // External OS-thread fallback: poll briefly with `libc::poll`.
                        let raw_fd = {
                            let fd_guard = self.fd.read().unwrap_or_else(|e| e.into_inner());
                            let Some(raw_fd) = fd_guard.as_ref() else {
                                return Err(IoError::Closed);
                            };
                            raw_fd.as_raw_fd()
                        };
                        let events = match direction {
                            PollDirection::Read => libc::POLLIN,
                            PollDirection::Write => libc::POLLOUT,
                        };
                        let mut pfd = libc::pollfd {
                            fd: raw_fd,
                            events,
                            revents: 0,
                        };
                        let pause = match deadline {
                            Some(limit) => limit.remaining()?.as_millis().clamp(1, 20) as i32,
                            None => 20,
                        };
                        // SAFETY: `pfd` is a valid 1-element `pollfd` array.
                        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                        let _ = unsafe { libc::poll(&mut pfd, 1, pause) };
                        continue;
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }
}

impl<F: AsRawFd + IntoRawFd> Drop for SocketInner<F> {
    fn drop(&mut self) {
        self.close_once();
    }
}

/// Shareable (`Send + Sync`), ARC-style reference-counted non-blocking `Socket`.
#[derive(Clone)]
pub struct Socket {
    inner: Arc<SocketInner>,
}

impl Socket {
    pub(super) fn from_stream(stream: std::net::TcpStream) -> Result<Self, IoError> {
        #[cfg(not(target_os = "linux"))]
        configure_socket_fd(stream.as_raw_fd())?;
        Ok(Self {
            inner: SocketInner::from_configured_fd(stream.into_raw_fd()),
        })
    }

    /// Query the peer while the read guard prevents concurrent descriptor reuse.
    pub fn peer_addr(&self) -> Result<SocketAddr, IoError> {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        let fd = guard.ok_or(IoError::Closed)?;
        // SAFETY: The guard prevents close_once from taking the descriptor.
        // Neither the socket reference nor its borrow escapes this scope.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        socket2::SockRef::from(&borrowed)
            .peer_addr()
            .map_err(super::dial::io_error)?
            .as_socket()
            .ok_or(IoError::Unsupported)
    }

    /// Connect to a numeric peer using the poller for both families.
    pub fn connect(addr: SocketAddr) -> Result<Self, IoError> {
        let deadline = super::deadline::Deadline::new(super::dial::DEFAULT_TIMEOUT_MS)?;
        Self::from_stream(super::dial::tcp(&[addr], deadline)?)
    }

    /// Connects asynchronously to a TCP IPv4 address using non-blocking `connect` + OS poller
    /// (`kqueue` on macOS, `io_uring` `IORING_OP_CONNECT` / readiness ring on Linux).
    pub fn connect_ipv4(addr: SocketAddrV4) -> Result<Self, IoError> {
        // SAFETY: Creating an IPv4 TCP stream socket has no memory safety preconditions.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        let fd = unsafe { libc::socket(libc::AF_INET, stream_socket_type(), 0) };
        if fd < 0 {
            return Err(IoError::from_errno(last_errno()));
        }
        #[cfg(not(target_os = "linux"))]
        if let Err(err) = configure_socket_fd(fd) {
            // SAFETY: Closing freshly created FD on setup failure.
            // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
            unsafe {
                let _ = libc::close(fd);
            }
            return Err(err);
        }

        let sin = build_sockaddr_in(addr);

        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if current_task().is_some()
            && let Some(rt) = active_runtime_inner()
            && rt.poller.is_io_uring_active()
        {
            // SAFETY: Zero-initializing C POD `libc::sockaddr_storage` and copying initialized
            // `sockaddr_in` (strictly smaller) into its prefix is valid.
            // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
            let storage = unsafe {
                let mut s: libc::sockaddr_storage = std::mem::zeroed();
                std::ptr::copy_nonoverlapping(
                    (&sin as *const libc::sockaddr_in).cast::<u8>(),
                    (&mut s as *mut libc::sockaddr_storage).cast::<u8>(),
                    std::mem::size_of::<libc::sockaddr_in>(),
                );
                s
            };
            let addrlen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            match rt.poller.uring_connect(fd, &storage, addrlen) {
                Ok(()) => {
                    return Ok(Self {
                        inner: SocketInner::from_configured_fd(fd),
                    });
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                Err(e) => {
                    // SAFETY: Closing freshly created FD on `io_uring` connect failure.
                    // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                    unsafe {
                        let _ = libc::close(fd);
                    }
                    return Err(IoError::from_errno(e.raw_os_error().unwrap_or(libc::EIO)));
                }
            }
        }

        // SAFETY: `fd` is valid and `sin` is an initialized `sockaddr_in`.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        let rc = unsafe {
            libc::connect(
                fd,
                (&sin as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };

        let sock = Self {
            inner: SocketInner::from_configured_fd(fd),
        };

        if rc == 0 {
            return Ok(sock);
        }
        let err = last_errno();
        if err != libc::EINPROGRESS {
            sock.close();
            return Err(IoError::from_errno(err));
        }

        // Wait for `EVFILT_WRITE` indicating non-blocking connect completion, then check SO_ERROR.
        sock.inner
            .wait_for_readiness(PollDirection::Write, None, |&raw| {
                let mut so_err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: Checking `SO_ERROR` on an open socket descriptor.
                // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                let grc = unsafe {
                    libc::getsockopt(
                        raw,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut so_err as *mut libc::c_int).cast::<c_void>(),
                        &mut len,
                    )
                };
                if grc < 0 {
                    return Err(IoError::from_errno(last_errno()));
                }
                if so_err == libc::EINPROGRESS {
                    return Err(IoError::WouldBlock);
                }
                if so_err != 0 {
                    return Err(IoError::from_errno(so_err));
                }
                // Check peer connection via `getpeername` to distinguish still-connecting from ready.
                // SAFETY: Zero-initializing C POD `libc::sockaddr_in` is valid.
                // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                let mut peer: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                let mut plen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
                // SAFETY: `peer` is zero-initialized `sockaddr_in` and `plen` holds its exact size.
                // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                let prc = unsafe {
                    libc::getpeername(
                        raw,
                        (&mut peer as *mut libc::sockaddr_in).cast::<libc::sockaddr>(),
                        &mut plen,
                    )
                };
                if prc < 0 {
                    let pe = last_errno();
                    if pe == libc::ENOTCONN {
                        return Err(IoError::WouldBlock);
                    }
                    return Err(IoError::from_errno(pe));
                }
                Ok(0)
            })?;

        Ok(sock)
    }

    /// Creates a connected pair of non-blocking Unix stream sockets (great for local tests).
    pub fn pair() -> Result<(Self, Self), IoError> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array for `socketpair`.
        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
        let rc =
            unsafe { libc::socketpair(libc::AF_UNIX, stream_socket_type(), 0, fds.as_mut_ptr()) };
        if rc < 0 {
            return Err(IoError::from_errno(last_errno()));
        }
        #[cfg(not(target_os = "linux"))]
        if let Err(err) = configure_socket_fd(fds[0]).and_then(|()| configure_socket_fd(fds[1])) {
            // SAFETY: Closing freshly created socketpair FDs on configuration error.
            // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
            unsafe {
                let _ = libc::close(fds[0]);
                let _ = libc::close(fds[1]);
            }
            return Err(err);
        }
        Ok((
            Self {
                inner: SocketInner::from_configured_fd(fds[0]),
            },
            Self {
                inner: SocketInner::from_configured_fd(fds[1]),
            },
        ))
    }

    /// Reads up to `buf.len()` bytes cooperatively using the socket's independent read queue.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, IoError> {
        if buf.is_empty() {
            return if self.inner.closed.load(Ordering::Acquire) {
                Err(IoError::Closed)
            } else {
                Ok(0)
            };
        }
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;

        self.inner
            .wait_for_readiness(PollDirection::Read, None, |&raw_fd| {
                loop {
                    // SAFETY: `raw_fd` is guarded live by `fd.read()` and `buf` is a valid writable slice.
                    // KANI: proof_socket_c_abi_handle_and_slice_guards
                    let n =
                        unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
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
    }

    /// Reads a single byte (`Result<u8, IoError>`), returning `Err(IoError::Closed)` on EOF.
    pub fn read_byte(&self) -> Result<u8, IoError> {
        let mut byte = [0u8; 1];
        let n = self.read(&mut byte)?;
        if n == 0 {
            Err(IoError::Closed)
        } else {
            Ok(byte[0])
        }
    }

    /// Writes up to `buf.len()` bytes cooperatively using the socket's independent write queue.
    pub fn write(&self, buf: &[u8]) -> Result<usize, IoError> {
        if buf.is_empty() {
            return if self.inner.closed.load(Ordering::Acquire) {
                Err(IoError::Closed)
            } else {
                Ok(0)
            };
        }
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.write_dir, cb)?;

        self.inner
            .wait_for_readiness(PollDirection::Write, None, |&raw_fd| {
                loop {
                    // SAFETY: `raw_fd` is guarded live by `fd.read()` and `buf` is a valid readable slice.
                    // KANI: proof_socket_c_abi_handle_and_slice_guards
                    let n = unsafe { send_socket_nonblock(raw_fd, buf) };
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
    }

    /// Writes the entire `buf` across short non-blocking writes under one serialized write turn.
    pub fn write_all(&self, buf: &[u8]) -> Result<(), IoError> {
        if buf.is_empty() {
            return if self.inner.closed.load(Ordering::Acquire) {
                Err(IoError::Closed)
            } else {
                Ok(())
            };
        }
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.write_dir, cb)?;

        let mut offset = 0usize;
        while offset < buf.len() {
            let slice = &buf[offset..];
            let written = self
                .inner
                .wait_for_readiness(PollDirection::Write, None, |&raw_fd| {
                    loop {
                        // SAFETY: `raw_fd` is guarded live and `slice` is a valid readable byte slice.
                        // KANI: proof_socket_c_abi_handle_and_slice_guards
                        let n = unsafe { send_socket_nonblock(raw_fd, slice) };
                        if n >= 0 {
                            return Ok(n as usize);
                        }
                        let err = last_errno();
                        if err == libc::EINTR {
                            continue;
                        }
                        return Err(IoError::from_errno(err));
                    }
                })?;
            if written == 0 {
                return Err(IoError::BrokenPipe);
            }
            offset += written;
        }
        Ok(())
    }

    /// Closes this socket (affecting all aliases), waking all active & queued waiters with
    /// `IoError::Closed`, and closing the OS descriptor at most once.
    pub fn close(&self) {
        self.inner.close_once();
    }

    /// Returns `true` if `close()` has been called.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Returns the number of native `libc::close()` calls executed (`0` while open, `1` once closed).
    pub fn native_close_count(&self) -> usize {
        self.inner.native_closes.load(Ordering::Acquire)
    }
}

/// Non-blocking TCP `Listener` backed by `kqueue`.
#[derive(Clone)]
pub struct Listener {
    inner: Arc<ListenerInner>,
}

struct ListenerInner {
    fd: RwLock<Option<RawFd>>,
    closed: AtomicBool,
    native_closes: AtomicUsize,
    local_port: u16,
    poller: Option<(Arc<KqueuePoller>, PollToken, EnqueueCallback)>,
    accept_dir: Mutex<DirectionQueue>,
}

impl ListenerInner {
    fn close_once(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let queued: Vec<_> = {
            let mut q = self.accept_dir.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.queue.drain(..).collect()
        };
        for w in queued {
            w.wake(WakeReason::Closed);
        }
        // Take `raw_fd` under `fd.write()` first (then release lock) so no concurrent
        // `arm_waiter` or `accept` syscall can race `kevent(EV_ADD)` against a closed/reused FD.
        let raw_fd = self.fd.write().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((poller, token, _)) = &self.poller {
            poller.close_token(*token);
        }
        if let Some(fd) = raw_fd {
            // SAFETY: `fd` was owned exclusively by this `ListenerInner`, all in-flight syscalls
            // and `arm_waiter` calls have finished, and it is closed once here.
            // KANI: proof_socket_c_abi_handle_and_slice_guards
            unsafe {
                let _ = libc::close(fd);
            }
            self.native_closes.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Drop for ListenerInner {
    fn drop(&mut self) {
        self.close_once();
    }
}

impl Listener {
    /// Bind an IPv4 listener. Port zero selects an ephemeral port.
    pub fn bind_ipv4(addr: SocketAddrV4) -> Result<Self, IoError> {
        Self::bind(addr.into())
    }

    /// Bind either family. socket2 handles platform layout and network byte order.
    pub fn bind(addr: SocketAddr) -> Result<Self, IoError> {
        super::deadline::check_cancellation()?;
        use super::dial::io_error;
        use socket2::{Domain, Protocol, Type};
        let socket =
            socket2::Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
                .map_err(io_error)?;
        socket.set_nonblocking(true).map_err(io_error)?;
        socket.set_reuse_address(true).map_err(io_error)?;
        socket.bind(&addr.into()).map_err(io_error)?;
        socket.listen(128).map_err(io_error)?;
        let local_port = socket
            .local_addr()
            .map_err(io_error)?
            .as_socket()
            .ok_or(IoError::InvalidInput)?
            .port();
        let fd = socket.into_raw_fd();

        let poller = active_runtime_inner().map(|rt| {
            let token = rt.poller.register_fd(fd);
            let cb = rt.enqueue_callback();
            (Arc::clone(&rt.poller), token, cb)
        });

        Ok(Self {
            inner: Arc::new(ListenerInner {
                fd: RwLock::new(Some(fd)),
                closed: AtomicBool::new(false),
                native_closes: AtomicUsize::new(0),
                local_port,
                poller,
                accept_dir: Mutex::new(DirectionQueue::new()),
            }),
        })
    }

    /// Returns the local TCP port this listener is bound to.
    pub fn local_port(&self) -> u16 {
        self.inner.local_port
    }

    /// Cooperatively accepts the next incoming connection using `kqueue` `EVFILT_READ`.
    pub fn accept(&self) -> Result<Socket, IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = acquire_direction_turn(&self.inner.accept_dir, cb)?;

        let try_accept = |raw_fd: RawFd| -> Result<RawFd, IoError> {
            loop {
                // SAFETY: `raw_fd` is guarded live and null peer address pointers are permitted by POSIX `accept`/`accept4`.
                // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                #[cfg(target_os = "linux")]
                let client_fd = unsafe {
                    libc::accept4(
                        raw_fd,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    )
                };
                // SAFETY: `raw_fd` is guarded live and null peer address pointers are permitted by POSIX `accept`.
                // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                #[cfg(not(target_os = "linux"))]
                let client_fd =
                    unsafe { libc::accept(raw_fd, std::ptr::null_mut(), std::ptr::null_mut()) };
                if client_fd >= 0 {
                    return Ok(client_fd);
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(IoError::from_errno(err));
            }
        };

        loop {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(IoError::Closed);
            }
            if let Some(task) = current_task()
                && task.park.is_cancel_active()
            {
                return Err(IoError::Cancelled);
            }

            let attempt = {
                let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                let Some(raw_fd) = *fd_guard else {
                    return Err(IoError::Closed);
                };
                try_accept(raw_fd)
            };

            match attempt {
                Ok(client_fd) => {
                    #[cfg(not(target_os = "linux"))]
                    if let Err(err) = configure_socket_fd(client_fd) {
                        // SAFETY: Close accepted FD on configuration failure.
                        // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                        unsafe {
                            let _ = libc::close(client_fd);
                        }
                        return Err(err);
                    }
                    return Ok(Socket {
                        inner: SocketInner::from_configured_fd(client_fd),
                    });
                }
                Err(IoError::WouldBlock) => {
                    if let (Some(task), Some((poller, token, on_enqueue))) =
                        (current_task(), &self.inner.poller)
                    {
                        let wait_gen = task.park.prepare_wait();

                        // Hold `self.inner.fd.read()` across `arm_waiter` and pre-park retry
                        // (dropped before `park_current_task`) to prevent FD-reuse `kevent` races.
                        let retry = {
                            let fd_guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
                            let Some(raw_fd) = *fd_guard else {
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            };

                            if poller
                                .arm_waiter(
                                    *token,
                                    PollDirection::Read,
                                    Arc::clone(&task),
                                    wait_gen,
                                    Arc::clone(on_enqueue),
                                )
                                .is_err()
                            {
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            }

                            // Recheck close, cancel, and retry accept before parking.
                            if self.inner.closed.load(Ordering::Acquire) {
                                poller.disarm_waiter(*token, PollDirection::Read, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Closed);
                            }
                            if task.park.is_cancel_active() {
                                poller.disarm_waiter(*token, PollDirection::Read, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(IoError::Cancelled);
                            }

                            try_accept(raw_fd)
                        };

                        match retry {
                            Ok(client_fd) => {
                                poller.disarm_waiter(*token, PollDirection::Read, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                #[cfg(not(target_os = "linux"))]
                                if let Err(err) = configure_socket_fd(client_fd) {
                                    // SAFETY: Close accepted FD on configuration failure.
                                    // KANI: proof_socket_sockaddr_in_and_errno_roundtrip
                                    unsafe {
                                        let _ = libc::close(client_fd);
                                    }
                                    return Err(err);
                                }
                                return Ok(Socket {
                                    inner: SocketInner::from_configured_fd(client_fd),
                                });
                            }
                            Err(IoError::WouldBlock) => {}
                            Err(other) => {
                                poller.disarm_waiter(*token, PollDirection::Read, wait_gen);
                                let _ = task.park.abort_wait_before_switch(wait_gen);
                                return Err(other);
                            }
                        }

                        let outcome = park_current_task(wait_gen);
                        poller.disarm_waiter(*token, PollDirection::Read, wait_gen);
                        if outcome.reasons.contains(WakeReasons::CLOSED)
                            || self.inner.closed.load(Ordering::Acquire)
                        {
                            return Err(IoError::Closed);
                        }
                        if outcome.cancel_requested {
                            return Err(IoError::Cancelled);
                        }
                        continue;
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// Closes this listener idempotently and wakes all parked acceptors with `IoError::Closed`.
    pub fn close(&self) {
        self.inner.close_once();
    }

    /// Returns the number of native `libc::close()` calls executed (`0` or `1`).
    pub fn native_close_count(&self) -> usize {
        self.inner.native_closes.load(Ordering::Acquire)
    }
}

/// Parse a numeric host and port for the low-level C ABI.
///
/// # Safety
/// If `host` is non-null and `host_len > 0`, `host` must point to `host_len` readable bytes.
// KANI: proof_socket_c_abi_handle_and_slice_guards
pub(crate) unsafe fn parse_host_ptr(
    host: *const u8,
    host_len: usize,
    port: u16,
) -> Result<SocketAddr, IoError> {
    if host.is_null() || host_len == 0 {
        return Ok((Ipv4Addr::LOCALHOST, port).into());
    }
    // SAFETY: Caller guarantees `host` points to `host_len` readable bytes.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let bytes = unsafe { std::slice::from_raw_parts(host, host_len) };
    let text = std::str::from_utf8(bytes).map_err(|_| IoError::InvalidInput)?;
    if let Some(host) = super::address::classify_host(text) {
        return super::dial::numeric(host, port);
    }
    let (host, port) = super::address::split_endpoint(text, true).ok_or(IoError::InvalidInput)?;
    super::dial::numeric(host, port)
}

// ---------------------------------------------------------------------------
// C ABI Exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Connects a non-blocking TCP socket to `(host, host_len, port)` (`RT_SOCKET_CONNECT`).
///
/// Returns an opaque heap-allocated `*mut c_void` handle on success, or null on error.
///
/// # Safety
/// - If `host_len > 0`, `host` must point to `host_len` valid UTF-8 bytes.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_socket_connect(
    host: *const u8,
    host_len: usize,
    port: u16,
) -> *mut c_void {
    // SAFETY: Caller guarantees `host` covers `host_len` readable bytes when non-null.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let Ok(addr) = (unsafe { parse_host_ptr(host, host_len, port) }) else {
        return std::ptr::null_mut();
    };
    match Socket::connect(addr) {
        Ok(sock) => Box::into_raw(Box::new(sock)).cast::<c_void>(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Reads up to `len` bytes from a `Socket` handle (`RT_SOCKET_READ`).
///
/// Returns bytes read (`>= 0`) on success, or a negative `errno` code on error.
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_socket_connect` or `rt_listener_accept`.
/// - If `len > 0`, `buf` must be valid for writes of `len` bytes.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_socket_read(handle: *mut c_void, buf: *mut u8, len: usize) -> isize {
    if handle.is_null() {
        return IoError::InvalidInput.to_neg_errno() as isize;
    }
    // SAFETY: Caller guarantees `buf` is valid for `len` writable bytes when `len > 0`.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Ok(slice) = (unsafe { crate::io::file::c_buf_as_slice_mut(buf, len) }) else {
        return IoError::InvalidInput.to_neg_errno() as isize;
    };
    // SAFETY: Caller guarantees `handle` is a live boxed `Socket`.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let sock = unsafe { &*handle.cast::<Socket>() };
    match sock.read(slice) {
        Ok(n) => n as isize,
        Err(err) => err.to_neg_errno() as isize,
    }
}

/// Writes up to `len` bytes to a `Socket` handle (`RT_SOCKET_WRITE`).
///
/// Returns bytes written (`>= 0`) on success, or a negative `errno` code on error.
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_socket_connect` or `rt_listener_accept`.
/// - If `len > 0`, `buf` must be valid for reads of `len` bytes.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_socket_write(handle: *mut c_void, buf: *const u8, len: usize) -> isize {
    if handle.is_null() {
        return IoError::InvalidInput.to_neg_errno() as isize;
    }
    // SAFETY: Caller guarantees `buf` is valid for `len` readable bytes when `len > 0`.
    // KANI: proof_file_c_abi_slice_and_path_guards
    let Ok(slice) = (unsafe { crate::io::file::c_buf_as_slice(buf, len) }) else {
        return IoError::InvalidInput.to_neg_errno() as isize;
    };
    // SAFETY: Caller guarantees `handle` is a live boxed `Socket`.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let sock = unsafe { &*handle.cast::<Socket>() };
    match sock.write(slice) {
        Ok(n) => n as isize,
        Err(err) => err.to_neg_errno() as isize,
    }
}

/// Closes and releases a boxed `Socket` C ABI handle (`RT_SOCKET_CLOSE`).
///
/// # Safety
/// - `handle` must be null or a valid pointer previously returned by `rt_socket_connect` /
///   `rt_listener_accept` that has not already been freed.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_socket_close(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: Caller transfers ownership of the boxed `Socket` handle for close & drop.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let sock = unsafe { Box::from_raw(handle.cast::<Socket>()) };
    sock.close();
    0
}

/// Binds a non-blocking TCP `Listener` on `(host, host_len, port)` (`RT_LISTENER_BIND`).
///
/// # Safety
/// - If `host_len > 0`, `host` must point to `host_len` valid UTF-8 bytes.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_listener_bind(
    host: *const u8,
    host_len: usize,
    port: u16,
) -> *mut c_void {
    // SAFETY: Caller guarantees `host` covers `host_len` readable bytes when non-null.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let Ok(addr) = (unsafe { parse_host_ptr(host, host_len, port) }) else {
        return std::ptr::null_mut();
    };
    match Listener::bind(addr) {
        Ok(listener) => Box::into_raw(Box::new(listener)).cast::<c_void>(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Accepts one incoming `Socket` connection from a `Listener` handle (`RT_LISTENER_ACCEPT`).
///
/// # Safety
/// - `handle` must be a valid pointer returned by `rt_listener_bind`.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_listener_accept(handle: *mut c_void) -> *mut c_void {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `handle` is a live boxed `Listener`.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let listener = unsafe { &*handle.cast::<Listener>() };
    match listener.accept() {
        Ok(sock) => Box::into_raw(Box::new(sock)).cast::<c_void>(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Returns the local TCP port bound by a `Listener` handle (`RT_LISTENER_LOCAL_PORT`),
/// or `0` if `handle` is null.
///
/// # Safety
/// - `handle` must be null or a valid pointer returned by `rt_listener_bind`.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_listener_local_port(handle: *mut c_void) -> u16 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `handle` is a live boxed `Listener`.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let listener = unsafe { &*handle.cast::<Listener>() };
    listener.local_port()
}

/// Closes and releases a boxed `Listener` C ABI handle (`RT_LISTENER_CLOSE`).
///
/// # Safety
/// - `handle` must be null or a valid pointer previously returned by `rt_listener_bind`
///   that has not already been freed.
// KANI: proof_socket_c_abi_handle_and_slice_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_listener_close(handle: *mut c_void) -> i32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: Caller transfers ownership of the boxed `Listener` handle for close & drop.
    // KANI: proof_socket_c_abi_handle_and_slice_guards
    let listener = unsafe { Box::from_raw(handle.cast::<Listener>()) };
    listener.close();
    0
}
