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

use std::collections::VecDeque;
use std::fmt;
use std::net::{SocketAddr, SocketAddrV4};
use std::os::fd::{AsFd, AsRawFd};

use super::dial::io_error;
#[cfg(kani)]
use crate::kani_proofs::serial::RwLock;
use socket2::{Domain, Protocol, Socket as Native, Type};
#[cfg(not(kani))]
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::sched::park::{WakeDecision, WakeReason, WakeReasons};
use crate::sched::poller::{EnqueueCallback, PlatformPoller, PollDirection, PollToken};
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
    /// The input exceeds a fixed limit.
    LimitExceeded,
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
            Self::LimitExceeded => -libc::EMSGSIZE,
            Self::ConnectionRefused => -libc::ECONNREFUSED,
            Self::BrokenPipe => -libc::EPIPE,
            Self::Lookup(super::resolver::ResolveError::TimedOut) => -libc::ETIMEDOUT,
            Self::Lookup(_) => -libc::EHOSTUNREACH,
            Self::Os(code) => -code.abs(),
        }
    }
}

impl IoError {
    /// What a program prints, except for the cases that carry a detail.
    pub(crate) const fn fixed_text(self) -> Option<&'static str> {
        Some(match self {
            Self::Closed => "the file or connection is closed",
            Self::WouldBlock => "not ready",
            Self::TimedOut => "the operation timed out",
            Self::Cancelled => "the operation was cancelled",
            Self::Unsupported => "the operation is not supported",
            Self::InvalidInput => {
                "the input is not valid, such as an address without a port or text that is not UTF-8"
            }
            Self::LimitExceeded => "the input exceeds a limit",
            Self::ConnectionRefused => "the connection was refused",
            Self::BrokenPipe => "the other side ended the connection",
            Self::Lookup(_) | Self::Os(_) => return None,
        })
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lookup(error) => write!(f, "the lookup of the host name failed: {error}"),
            // The system's own text, with the number behind it.
            Self::Os(code) => std::io::Error::from_raw_os_error(*code).fmt(f),
            other => f.write_str(other.fixed_text().unwrap_or_default()),
        }
    }
}

impl std::error::Error for IoError {}

/// Builds a POSIX/BSD `libc::sockaddr_in` with network-byte-order port and IPv4 address.
#[cfg(any(
    all(target_os = "linux", not(miri)),
    kani,
    feature = "kani-check",
    test
))]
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

pub(crate) mod native;
use native::Missed;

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

/// Refuses later turns and returns the waiters, which the caller wakes.
fn close_queue(dir: &Mutex<DirectionQueue>) -> VecDeque<Arc<DirWaiter>> {
    let mut q = dir.lock().unwrap_or_else(|e| e.into_inner());
    q.closed = true;
    std::mem::take(&mut q.queue)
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

pub(crate) mod batch;
pub(crate) mod option;
pub(crate) mod read;
pub(crate) mod udp;
pub use udp::UdpSocket;

/// TCP, listeners and UDP own their descriptor until the last syscall
/// finishes and the poller has forgotten the token. A bare descriptor
/// cannot be the owner. A borrow never spans a green-thread park.
struct SocketInner<F: AsFd + AsRawFd = Native> {
    fd: RwLock<Option<F>>,
    closed: AtomicBool,
    native_closes: AtomicUsize,
    /// Set once, before anybody else can see this.
    listens: bool,
    poller: Option<(Arc<PlatformPoller>, PollToken, EnqueueCallback)>,
    read_dir: Mutex<DirectionQueue>,
    write_dir: Mutex<DirectionQueue>,
    /// The start of a line whose end has not arrived. Only the task with the
    /// read turn touches it, and every read takes it first. Never holds an LF.
    unfinished: Mutex<VecDeque<u8>>,
}

impl<F: AsFd + AsRawFd> SocketInner<F> {
    fn from_configured_fd(fd: F) -> Arc<Self> {
        Arc::new(Self::configured(fd, false))
    }

    fn configured(fd: F, listens: bool) -> Self {
        let poller = active_runtime_inner().map(|rt| {
            let token = rt.poller.register_fd(fd.as_raw_fd());
            let cb = rt.enqueue_callback();
            (Arc::clone(&rt.poller), token, cb)
        });
        Self {
            fd: RwLock::new(Some(fd)),
            closed: AtomicBool::new(false),
            native_closes: AtomicUsize::new(0),
            listens,
            poller,
            read_dir: Mutex::new(DirectionQueue::new()),
            write_dir: Mutex::new(DirectionQueue::new()),
            unfinished: Mutex::new(VecDeque::new()),
        }
    }

    fn close_once(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }

        // Wake all queued read & write waiters with `Closed`.
        let queued_readers = close_queue(&self.read_dir);
        let queued_writers = close_queue(&self.write_dir);
        for w in queued_readers.into_iter().chain(queued_writers) {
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
            if self.listens {
                // A wait that io_uring still has to cancel keeps the file open
                // for some milliseconds, and the port would answer until then.
                // Other systems refuse this for a listener, and need it less.
                let _ = socket2::SockRef::from(&owner).shutdown(std::net::Shutdown::Both);
            }
            drop(owner);
            self.native_closes.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Wait without looking at the descriptor. Close and cancellation end the
    /// wait early. The caller holds the read turn of a listener, whose write
    /// queue has no other use, so `close_once` finds the waiter there.
    fn pause(&self, length: Duration) -> Result<(), IoError> {
        let queue = |waiter: &Arc<DirWaiter>| {
            let mut q = self.write_dir.lock().unwrap_or_else(|e| e.into_inner());
            if !q.closed {
                q.queue.push_back(Arc::clone(waiter));
            }
            !q.closed
        };
        let id = NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed);
        let result =
            if let (Some(task), Some((poller, _, on_enqueue))) = (current_task(), &self.poller) {
                let wait_gen = task.park.prepare_wait();
                let waiter = Arc::new(DirWaiter {
                    id,
                    notify: DirWaiterNotify::GreenTask {
                        task: Arc::clone(&task),
                        wait_gen,
                        on_enqueue: Arc::clone(on_enqueue),
                    },
                });
                // Publish the waiter before looking at close and cancellation.
                let early = if !queue(&waiter) {
                    Some(IoError::Closed)
                } else if task.park.is_cancel_active() {
                    Some(IoError::Cancelled)
                } else {
                    None
                };
                let timer = match early {
                    Some(error) => Err(error),
                    None => poller
                        .schedule_timer(length, Arc::clone(&task), wait_gen, Arc::clone(on_enqueue))
                        .map_err(|_| IoError::Closed),
                };
                match timer {
                    Err(error) => {
                        let _ = task.park.abort_wait_before_switch(wait_gen);
                        Err(error)
                    }
                    Ok(timer) => {
                        let outcome = park_current_task(wait_gen);
                        poller.cancel_timer(timer);
                        if outcome.cancel_requested {
                            Err(IoError::Cancelled)
                        } else {
                            Ok(())
                        }
                    }
                }
            } else {
                let os = Arc::new(OsDirWaiter {
                    done: Mutex::new(None),
                    cv: Condvar::new(),
                });
                let waiter = Arc::new(DirWaiter {
                    id,
                    notify: DirWaiterNotify::OsThread(Arc::clone(&os)),
                });
                if queue(&waiter) {
                    let done = os.done.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = os
                        .cv
                        .wait_timeout_while(done, length, |done| done.is_none());
                }
                Ok(())
            };
        self.write_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .retain(|waiter| waiter.id != id);
        if self.closed.load(Ordering::Acquire) {
            return Err(IoError::Closed);
        }
        result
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

                            // kqueue also reports data that arrived before the
                            // registration, so a second attempt would only cost
                            // a system call.
                            if cfg!(all(target_vendor = "apple", not(any(miri, kani)))) {
                                Err(IoError::WouldBlock)
                            } else {
                                try_op(raw_fd)
                            }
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

                        // A socket read can have a shorter budget than the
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

impl<F: AsFd + AsRawFd> Drop for SocketInner<F> {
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
    pub(super) fn from_stream(stream: std::net::TcpStream) -> Self {
        // Dial sets nonblocking and close-on-exec before connecting.
        Self::configured(stream.into())
    }

    /// Query the peer while the read guard prevents concurrent descriptor reuse.
    pub fn peer_addr(&self) -> Result<SocketAddr, IoError> {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .ok_or(IoError::Closed)?
            .peer_addr()
            .map_err(io_error)?
            .as_socket()
            .ok_or(IoError::Unsupported)
    }

    /// Whether the peer has neither closed the connection nor sent anything
    /// that is still unread. This looks once and never waits.
    pub fn is_quiet(&self) -> bool {
        if !self.unfinished().is_empty() {
            return false;
        }
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(|socket| {
            native::receive(socket, &mut [0], true) == Err(IoError::WouldBlock)
        })
    }

    /// How many written bytes the peer's system has not confirmed yet. This
    /// looks once and never waits. A closed socket has none.
    pub fn unconfirmed(&self) -> u32 {
        let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .and_then(option::unconfirmed_bytes)
            .unwrap_or(0)
    }

    /// Connect to a numeric peer using the poller for both families.
    pub fn connect(addr: SocketAddr) -> Result<Self, IoError> {
        let deadline = super::deadline::Deadline::new(super::dial::DEFAULT_TIMEOUT_MS)?;
        super::dial::tcp(&[addr], deadline).map(Self::from_stream)
    }

    /// Connects asynchronously to a TCP IPv4 address using non-blocking `connect` + OS poller
    /// (`kqueue` on macOS, `io_uring` `IORING_OP_CONNECT` / readiness ring on Linux).
    pub fn connect_ipv4(addr: SocketAddrV4) -> Result<Self, IoError> {
        super::deadline::check_cancellation()?;
        let socket = native::open()?;
        #[cfg(all(target_os = "linux", not(any(miri, kani))))]
        if current_task().is_some()
            && let Some(rt) = active_runtime_inner()
            && rt.poller.is_io_uring_active()
        {
            let (storage, len) = native::connect_address(addr);
            match rt.poller.uring_connect(socket.as_raw_fd(), &storage, len) {
                Ok(()) => return Ok(Self::configured(socket)),
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                Err(e) => return Err(io_error(e)),
            }
        }

        // Capture the connect result before poller registration can change errno.
        let addr = addr.into();
        match socket.connect(&addr) {
            Ok(()) => return Ok(Self::configured(socket)),
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
            Err(e) => return Err(io_error(e)),
        }
        let sock = Self::configured(socket);
        sock.inner
            .wait_for_readiness(PollDirection::Write, None, |fd| {
                if super::dial::connected(fd)? {
                    Ok(())
                } else {
                    Err(IoError::WouldBlock)
                }
            })?;
        Ok(sock)
    }

    fn configured(socket: Native) -> Self {
        Self {
            inner: SocketInner::from_configured_fd(socket),
        }
    }

    /// Creates a connected pair of nonblocking Unix stream sockets.
    pub fn pair() -> Result<(Self, Self), IoError> {
        let (a, b) = native::pair()?;
        Ok((Self::configured(a), Self::configured(b)))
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

        self.send(buf)
    }

    // The caller owns one turn for the complete write, even if a short
    // write needs several waits. Only the system call borrows the socket.
    fn send(&self, buf: &[u8]) -> Result<usize, IoError> {
        self.inner
            .wait_for_readiness(PollDirection::Write, None, |socket| {
                native::send(socket, buf)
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
            let written = self.send(&buf[offset..])?;
            if written == 0 {
                return Err(IoError::BrokenPipe);
            }
            offset += written;
        }
        Ok(())
    }

    /// Ends the sending direction after the writes that are waiting now. The peer
    /// reads the end, and this side can go on reading. Later writes fail with
    /// `IoError::Closed`, and a second call has nothing left to do.
    pub fn finish(&self) -> Result<(), IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        let _turn = match acquire_direction_turn(&self.inner.write_dir, cb) {
            // Only `finish` closes this queue while the socket is open.
            Err(IoError::Closed) if !self.is_closed() => return Ok(()),
            turn => turn?,
        };
        {
            let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
            native::finish(guard.as_ref().ok_or(IoError::Closed)?)?;
        }
        for waiter in close_queue(&self.inner.write_dir) {
            waiter.wake(WakeReason::Closed);
        }
        Ok(())
    }

    /// Closes this socket (affecting all aliases), waking all active & queued waiters with
    /// `IoError::Closed`, and closing the OS descriptor at most once.
    pub fn close(&self) {
        self.inner.close_once();
    }

    /// As `close`, but the peer sees a broken connection instead of an end. The
    /// system drops what it has not delivered yet.
    pub fn reset(&self) {
        {
            let guard = self.inner.fd.read().unwrap_or_else(|e| e.into_inner());
            if let Some(socket) = guard.as_ref() {
                // Without this option the connection still closes, only politely.
                let _ = socket.set_linger(Some(std::time::Duration::ZERO));
            }
        }
        self.close();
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

const FIRST_PAUSE: Duration = Duration::from_millis(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// A listener shares the socket read queue, including close and cancellation.
#[derive(Clone)]
pub struct Listener {
    inner: Arc<SocketInner>,
    local: SocketAddr,
}

impl Listener {
    /// Bind an IPv4 listener. Port zero selects an ephemeral port.
    pub fn bind_ipv4(addr: SocketAddrV4) -> Result<Self, IoError> {
        Self::bind(addr.into())
    }

    /// Bind either family. socket2 handles platform layout and network byte order.
    pub fn bind(addr: SocketAddr) -> Result<Self, IoError> {
        super::deadline::check_cancellation()?;
        let socket = Native::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
            .map_err(io_error)?;
        socket.set_nonblocking(true).map_err(io_error)?;
        socket.set_reuse_address(true).map_err(io_error)?;
        socket.bind(&addr.into()).map_err(io_error)?;
        // The kernel lowers this to its own limit for waiting connections.
        socket.listen(i32::MAX).map_err(io_error)?;
        let local = socket
            .local_addr()
            .map_err(io_error)?
            .as_socket()
            .ok_or(IoError::InvalidInput)?;
        Ok(Self {
            inner: Arc::new(SocketInner::configured(socket, true)),
            local,
        })
    }

    /// The address this listener was bound to, also after it closed.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Returns the local TCP port this listener is bound to.
    pub fn local_port(&self) -> u16 {
        self.local.port()
    }

    /// Cooperatively accept one connection, in order among live waiters. A lost
    /// client or a lack of descriptors only delays this. An error means that
    /// the listener is closed or cannot accept any more.
    pub fn accept(&self) -> Result<Socket, IoError> {
        self.accept_with(native::accept)
    }

    fn accept_with(
        &self,
        mut attempt: impl FnMut(&Native) -> Result<Result<Native, Missed>, IoError>,
    ) -> Result<Socket, IoError> {
        let cb = self.inner.poller.as_ref().map(|(_, _, cb)| cb);
        // The pauses keep the turn, so only one task at a time tries again.
        let _turn = acquire_direction_turn(&self.inner.read_dir, cb)?;
        let mut pause = FIRST_PAUSE;
        loop {
            match self
                .inner
                .wait_for_readiness(PollDirection::Read, None, &mut attempt)?
            {
                Ok(socket) => return Ok(Socket::configured(socket)),
                Err(Missed::Client) => {}
                Err(Missed::Resources) => {
                    self.inner.pause(pause)?;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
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

#[cfg(all(test, not(any(kani, miri))))]
#[allow(clippy::unwrap_used)]
mod accept_tests {
    use super::*;
    use crate::sched::{Runtime, TaskTerminal};
    use std::net::Ipv4Addr;
    use std::sync::mpsc;

    fn listener() -> Listener {
        Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    fn pausing(listener: &Listener) -> bool {
        !listener.inner.write_dir.lock().unwrap().queue.is_empty()
    }

    // The client waits in the backlog while the system refuses to accept it.
    fn refused_twice_then_served(listener: &Listener) {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
        let _client = Socket::connect_ipv4(addr).unwrap();
        let mut refusals = [Missed::Resources, Missed::Client].into_iter();
        let accepted = listener.accept_with(|fd| match refusals.next() {
            Some(missed) => Ok(Err(missed)),
            None => native::accept(fd),
        });
        assert!(accepted.is_ok());
        assert!(!pausing(listener));
    }

    #[test]
    fn a_passing_error_delays_a_client_and_a_lasting_one_is_reported() {
        let native = listener();
        refused_twice_then_served(&native);
        for lasting in [IoError::InvalidInput, IoError::Closed] {
            let ended = native.accept_with(|_| Err(lasting));
            assert_eq!(ended.err(), Some(lasting));
        }
        let runtime = Runtime::new().unwrap();
        let task = runtime
            .spawn(|| refused_twice_then_served(&listener()))
            .unwrap();
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }

    // The wait of the task is still with the kernel when the listener closes.
    #[test]
    fn a_closed_listener_refuses_clients_at_once() {
        // On macOS a concurrent fork can keep a copy of the listening socket
        // until exec. Give this test its own descriptor table so that the
        // immediate connection attempt measures the lifetime of our listener.
        #[cfg(target_os = "macos")]
        {
            use crate::batteries_sys::process_rt::tests::{run_program, this_program};
            const ALONE: &str = "FINCH_TEST_LISTENER_ALONE";
            if std::env::var_os(ALONE).is_none() {
                let name = "io::socket::accept_tests::a_closed_listener_refuses_clients_at_once";
                let args = ["--exact", name, "--nocapture"];
                let ended = run_program(&this_program(), &args, &[(ALONE, "1")], b"");
                assert!(ended.success, "{}\n{}", ended.out, ended.err);
                assert!(ended.out.contains("1 passed"), "{}", ended.out);
                return;
            }
        }
        let runtime = Runtime::new().unwrap();
        for release in [false, true] {
            for _ in 0..200 {
                let (send, receive) = mpsc::channel();
                let task = runtime
                    .spawn(move || {
                        let listener = listener();
                        send.send(listener.clone()).unwrap();
                        assert!(listener.accept().is_err());
                    })
                    .unwrap();
                let listener = receive.recv().unwrap();
                let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port());
                while listener.inner.read_dir.lock().unwrap().active.is_none() {
                    std::thread::yield_now();
                }
                std::thread::sleep(Duration::from_micros(200));
                if release {
                    runtime.cancel(&task, 0);
                    task.join_blocking();
                    drop(listener);
                } else {
                    listener.close();
                    task.join_blocking();
                }
                assert!(std::net::TcpStream::connect(addr).is_err());
            }
        }
    }

    #[test]
    fn close_and_cancellation_end_the_pause_and_the_turn_goes_on() {
        let runtime = Runtime::new().unwrap();
        for cancel in [true, false] {
            let (send, receive) = mpsc::channel();
            let (errors, error) = mpsc::channel();
            let task = runtime
                .spawn(move || {
                    let listener = listener();
                    let shared = listener.clone();
                    send.send(listener).unwrap();
                    let ended = shared.accept_with(|_| Ok(Err(Missed::Resources))).err();
                    errors.send(ended).unwrap();
                })
                .unwrap();
            let listener = receive.recv().unwrap();
            while !pausing(&listener) {
                std::thread::yield_now();
            }
            if cancel {
                runtime.cancel(&task, 0);
            } else {
                listener.close();
            }
            task.join_blocking();
            let expected = if cancel {
                IoError::Cancelled
            } else {
                IoError::Closed
            };
            assert_eq!(error.recv().unwrap(), Some(expected));
            assert!(!pausing(&listener));
            assert_eq!(listener.inner.read_dir.lock().unwrap().active, None);
        }
    }
}
