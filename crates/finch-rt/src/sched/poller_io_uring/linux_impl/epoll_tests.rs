//! Readiness, deadlines and registration order on the Linux reactors.

use super::*;
use crate::sched::park::{ParkCommit, WakeDecision, WakeReasons};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

// Force the fallback even on CI hosts where io_uring is available.
fn epoll_poller() -> io::Result<Arc<IoUringPoller>> {
    Ok(Arc::new(IoUringPoller::with_backend(Backend::Epoll(
        EpollBackend::new()?,
    ))))
}

#[cfg(not(miri))]
#[test]
fn earlier_timer_wakes_either_linux_backend_and_the_later_timer_can_be_cancelled() -> io::Result<()>
{
    for poller in [epoll_poller()?, Arc::new(IoUringPoller::new()?)] {
        crate::sched::timers::tests::check_timer_handoff(&poller, &poller.deadlines);
    }
    Ok(())
}

#[cfg(feature = "test-epoll")]
#[test]
fn scheduler_and_file_workers_start_without_a_ring() -> io::Result<()> {
    let poller = IoUringPoller::new()?;
    assert!(!poller.is_io_uring_active());
    assert!(!crate::sched::uring_fs::is_available());
    let worker = std::thread::spawn(crate::sched::uring_fs::is_available);
    assert!(!worker.join().expect("file worker"));
    Ok(())
}

#[cfg(not(feature = "test-epoll"))]
#[test]
fn earlier_timer_wakes_a_ring_without_extended_wait() -> io::Result<()> {
    // Exercise the ring descriptor wait even on newer CI kernels.
    let poller = IoUringPoller::new()?;
    if let Backend::IoUring(backend) = &poller.backend {
        backend.ring_state.lock().unwrap().extended_wait = false;
        crate::sched::timers::tests::check_timer_handoff(&poller, &poller.deadlines);
    }
    Ok(())
}

#[cfg(not(miri))]
#[test]
fn delayed_first_poll_fires_overdue_timers_in_bounded_batches() -> io::Result<()> {
    // A timer starts when the task asks for it. Hold the reactor back
    // until all deadlines have passed, then give it nonblocking turns.
    for poller in [epoll_poller()?, Arc::new(IoUringPoller::new()?)] {
        let fired = Arc::new(AtomicUsize::new(0));
        let delay = Duration::from_millis(20);
        let mut tokens = Vec::new();
        for _ in 0..130 {
            let count = Arc::clone(&fired);
            tokens.push(
                poller
                    .schedule_callback_timer(
                        delay,
                        Box::new(move || {
                            count.fetch_add(1, Ordering::Relaxed);
                        }),
                    )
                    .expect("schedule callback"),
            );
        }
        std::thread::sleep(delay);
        poller.cancel_timer(tokens[0]);
        for expected in [64, 64, 1, 0] {
            assert_eq!(poller.poll_once(Some(Duration::ZERO))?, expected);
        }
        assert_eq!(fired.load(Ordering::Relaxed), 129);
    }
    Ok(())
}

#[test]
fn wake_bursts_rearm_on_both_linux_backends() -> io::Result<()> {
    for poller in [epoll_poller()?, Arc::new(IoUringPoller::new()?)] {
        let pending = match &poller.backend {
            Backend::IoUring(ring) => &ring.wake_pending,
            Backend::Epoll(epoll) => &epoll.wake_pending,
        };
        // Each burst must interrupt a fresh wait, including a wake sent
        // before the reactor has submitted the next PollAdd.
        for _ in 0..64 {
            for _ in 0..128 {
                poller.wake();
            }
            assert!(pending.0.load(Ordering::Acquire));
            let deadline = Instant::now() + Duration::from_secs(2);
            while pending.0.load(Ordering::Acquire) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "wake not consumed by reactor");
                assert_eq!(poller.poll_once(Some(remaining))?, 0);
            }
        }
    }
    Ok(())
}

fn running_task() -> io::Result<Arc<Task>> {
    extern "C" fn never_entered(_: *mut std::ffi::c_void) -> ! {
        std::process::abort()
    }
    let task = Task::new(Box::new(|| {}), never_entered)?;
    assert_eq!(task.park.claim_runnable(), Ok(()));
    Ok(task)
}

fn arm(
    poller: &Arc<IoUringPoller>,
    token: PollToken,
    direction: PollDirection,
    task: &Arc<Task>,
) -> Result<u64, PollError> {
    let gen_id = task.park.prepare_wait();
    let weak = Arc::downgrade(poller);
    let enqueue = Arc::new(move |_: Arc<Task>| {
        // A resumed task can immediately register another wait.
        assert!(
            weak.upgrade()
                .is_some_and(|poller| poller.slots.try_lock().is_ok())
        );
    });
    poller.arm_waiter(token, direction, Arc::clone(task), gen_id, enqueue)?;
    Ok(gen_id)
}

#[track_caller]
fn assert_ready(poller: &IoUringPoller, task: &Task, wait: u64) {
    assert_eq!(
        poller.poll_once(Some(Duration::from_millis(250))).ok(),
        Some(1)
    );
    assert_eq!(task.park.claim_runnable(), Ok(()));
    assert_eq!(
        task.park.retire_after_resume(wait).reasons,
        WakeReasons::READY
    );
}

#[test]
fn epoll_retry_then_rearm_before_old_wake_keeps_the_new_read() {
    let poller = epoll_poller().unwrap();
    let Backend::Epoll(epoll) = &poller.backend else {
        panic!("expected epoll")
    };
    let (mut reader, mut peer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let token = poller.register_fd(reader.as_raw_fd());
    let task = running_task().unwrap();
    let first = arm(&poller, token, PollDirection::Read, &task).unwrap();
    peer.write_all(b"a").unwrap();

    // Pause between taking readiness and delivering the wake. The
    // pre-park retry can consume the byte and start another read here.
    let (old, _) = poller.take_epoll_ready(epoll, token, true, false);
    assert_eq!(
        poller
            .slots
            .lock()
            .unwrap()
            .slot_mut(token)
            .unwrap()
            .epoll_mask,
        0
    );
    let mut byte = [0];
    reader.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"a");
    poller.disarm_waiter(token, PollDirection::Read, first);
    task.park.abort_wait_before_switch(first);

    let next = arm(&poller, token, PollDirection::Read, &task).unwrap();
    poller.disarm_waiter(token, PollDirection::Read, first);
    assert_eq!(
        old.unwrap().deliver(WakeReason::Ready),
        WakeDecision::IgnoredStale
    );
    assert_eq!(task.park.commit_park_after_switch(next), ParkCommit::Parked);
    peer.write_all(b"hello finch\n").unwrap();
    assert_ready(&poller, &task, next);
    let mut data = [0; 12];
    reader.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"hello finch\n");
    assert_eq!(poller.poll_once(Some(Duration::ZERO)).unwrap(), 0);
    poller.close_token(token);
}

#[test]
fn epoll_disarm_preserves_the_other_direction_and_close_recycles_cleanly() {
    let poller = epoll_poller().unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let token = poller.register_fd(socket.as_raw_fd());
    let reader = running_task().unwrap();
    let writer = running_task().unwrap();
    let read = arm(&poller, token, PollDirection::Read, &reader).unwrap();
    let write = arm(&poller, token, PollDirection::Write, &writer).unwrap();
    poller.disarm_waiter(token, PollDirection::Write, write);
    writer.park.abort_wait_before_switch(write);
    assert_eq!(poller.poll_once(Some(Duration::ZERO)).unwrap(), 0);
    assert_eq!(
        reader.park.commit_park_after_switch(read),
        ParkCommit::Parked
    );
    peer.write_all(b"a").unwrap();
    assert_ready(&poller, &reader, read);

    // Close while armed. A stale close or readiness event must not
    // disturb the same file descriptor registered under a new token.
    let old = arm(&poller, token, PollDirection::Read, &reader).unwrap();
    assert_eq!(
        reader.park.commit_park_after_switch(old),
        ParkCommit::Parked
    );
    poller.close_token(token);
    reader.park.claim_runnable().unwrap();
    assert_eq!(
        reader.park.retire_after_resume(old).reasons,
        WakeReasons::CLOSED
    );
    let replacement = poller.register_fd(socket.as_raw_fd());
    assert_eq!(replacement.slot_index, token.slot_index);
    assert_ne!(replacement.open_gen, token.open_gen);
    let new = arm(&poller, replacement, PollDirection::Read, &reader).unwrap();
    let Backend::Epoll(epoll) = &poller.backend else {
        panic!("expected epoll")
    };
    poller.close_token(token);
    assert!(
        poller
            .take_epoll_ready(epoll, token, true, true)
            .0
            .is_none()
    );
    assert_eq!(
        reader.park.commit_park_after_switch(new),
        ParkCommit::Parked
    );
    assert_ready(&poller, &reader, new);
    poller.close_token(replacement);
}

#[test]
fn epoll_disarm_removes_the_interest_in_the_kernel() {
    let poller = epoll_poller().unwrap();
    let Backend::Epoll(epoll) = &poller.backend else {
        panic!("expected epoll")
    };
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let token = poller.register_fd(socket.as_raw_fd());
    let reader = running_task().unwrap();
    let writer = running_task().unwrap();
    let read = arm(&poller, token, PollDirection::Read, &reader).unwrap();
    let write = arm(&poller, token, PollDirection::Write, &writer).unwrap();
    let ready = || {
        let mut event = libc::epoll_event { events: 0, u64: 0 };
        // SAFETY: The descriptor is open and there is room for one event.
        match unsafe { libc::epoll_wait(epoll.epfd, &mut event, 1, 0) } {
            0 => 0,
            count => {
                assert_eq!(count, 1);
                event.events & (libc::EPOLLIN | libc::EPOLLOUT) as u32
            }
        }
    };

    // The socket stays ready. Only the interest decides what is reported.
    peer.write_all(b"a").unwrap();
    assert_eq!(ready(), (libc::EPOLLIN | libc::EPOLLOUT) as u32);
    poller.disarm_waiter(token, PollDirection::Write, write);
    writer.park.abort_wait_before_switch(write);
    assert_eq!(ready(), libc::EPOLLIN as u32, "only the reader still waits");
    poller.disarm_waiter(token, PollDirection::Read, read);
    reader.park.abort_wait_before_switch(read);
    assert_eq!(ready(), 0, "nobody waits for this socket");
    poller.close_token(token);
}

#[test]
fn epoll_consuming_readiness_keeps_the_other_waiter_armed() {
    let poller = epoll_poller().unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let token = poller.register_fd(socket.as_raw_fd());
    let reader = running_task().unwrap();
    let writer = running_task().unwrap();
    let read = arm(&poller, token, PollDirection::Read, &reader).unwrap();
    let write = arm(&poller, token, PollDirection::Write, &writer).unwrap();
    assert_eq!(
        reader.park.commit_park_after_switch(read),
        ParkCommit::Parked
    );
    assert_eq!(
        writer.park.commit_park_after_switch(write),
        ParkCommit::Parked
    );

    // Only the writer is ready. A MOD must leave the read interest active.
    assert_ready(&poller, &writer, write);
    peer.write_all(b"x").unwrap();
    assert_ready(&poller, &reader, read);
    poller.close_token(token);
}

#[test]
fn epoll_failed_add_rolls_back_the_waiter() {
    let poller = epoll_poller().unwrap();
    // Linux rejects epoll registrations on /dev/null with EPERM.
    let file = std::fs::File::open("/dev/null").unwrap();
    let token = poller.register_fd(file.as_raw_fd());
    let task = running_task().unwrap();
    let wait = task.park.prepare_wait();
    let result = poller.arm_waiter(
        token,
        PollDirection::Read,
        Arc::clone(&task),
        wait,
        Arc::new(|_| {}),
    );
    assert!(
        matches!(result, Err(PollError::Os(ref err)) if err.raw_os_error() == Some(libc::EPERM))
    );
    {
        let mut table = poller.slots.lock().unwrap();
        let slot = table.slot_mut(token).unwrap();
        assert!(slot.read_waiter.is_none());
        assert_eq!(slot.epoll_mask, 0);
    }
    task.park.abort_wait_before_switch(wait);
    poller.close_token(token);
}
