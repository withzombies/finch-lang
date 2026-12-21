#![cfg(test)]
//! Drive a separate ring from the test thread. The worker parks and resumes
//! normally, but only this test can submit its request or deliver a CQE.

use super::*;
use crate::sched::park::ParkState;
use crate::sched::sysmon::RuntimeConfig;
use crate::sched::task::TaskHandle;
use crate::sched::worker::Runtime;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::{MutexGuard, mpsc};
use std::time::Instant;

const LIMIT: Duration = Duration::from_secs(5);

#[derive(PartialEq)]
enum CancelAt {
    BeforeSubmission,
    PendingRead,
    ReadWinsRace,
}

#[test]
fn io_uring_cancel_before_submission_skips_the_read() -> io::Result<()> {
    cancel_read(CancelAt::BeforeSubmission)
}

#[test]
fn io_uring_cancel_ack_cannot_retire_an_abandoned_read() -> io::Result<()> {
    cancel_read(CancelAt::PendingRead)
}

#[test]
fn io_uring_late_success_after_abandonment_retires_only_the_buffer() -> io::Result<()> {
    cancel_read(CancelAt::ReadWinsRace)
}

fn cancel_read(timing: CancelAt) -> io::Result<()> {
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })?;
    let (reader, mut writer) = io::pipe()?;
    use std::os::fd::IntoRawFd;
    // SAFETY: Transfer the only reader descriptor to the Finch file.
    let file = unsafe { crate::io::File::from_raw_fd(reader.into_raw_fd()) };
    let Ok(Some(lease)) = file.try_stream() else {
        return Err(io::Error::other("new pipe has no stream permit"));
    };
    let poller = Arc::new(IoUringPoller::new()?);
    let Backend::IoUring(uring) = &poller.backend else {
        return Err(io::Error::other("this test requires io_uring"));
    };
    let (tx, rx) = mpsc::channel();
    let worker_poller = Arc::clone(&poller);
    let child = rt.spawn(move || {
        let mut out = [0xff];
        let result = worker_poller.read_lease(lease, &mut out, u64::MAX);
        let _ = tx.send((result, out));
    })?;

    let (id, address) = parked_read(uring, &child)?;
    let read = pack_user_data(UringTag::AsyncOp, id);
    let cancel = pack_user_data(UringTag::Cancel, id);
    let mut ring = lock(&uring.ring_state)?;
    if timing != CancelAt::BeforeSubmission {
        submit_one(uring, &mut ring)?;
    }

    rt.cancel(&child, 0);
    let (result, out) = rx.recv_timeout(LIMIT).map_err(io::Error::other)?;
    child.join_blocking();
    assert!(matches!(result, Err(err) if err.raw_os_error() == Some(libc::ECANCELED)));
    assert_eq!(out, [0xff]);
    assert!(
        matches!(file.try_stream(), Ok(None)),
        "cancellation released the cursor before completion"
    );
    file.close();
    assert!(file.is_closed());
    assert_eq!(file.native_close_count(), 0);
    {
        let map = lock(&uring.in_flight)?;
        let op = &map[&id];
        assert_eq!(op.phase, InFlightPhase::Abandoned);
        assert!(op.waiter.is_none());
        assert!(matches!(&op.buf, OwnedOpBuffer::Bytes(_)));
    }
    assert!(matches!(
        lock(&uring.pending_sqes)?.back(),
        Some(PendingSqe::AsyncCancel { target_ud }) if *target_ud == read
    ));

    // Let the kernel finish a real read after the waiter left, before it
    // even sees the cancellation. Hold back delivery to the in-flight map.
    let mut completions = HashMap::new();
    if timing == CancelAt::ReadWinsRace {
        writer.write_all(&[42])?;
        receive(&mut ring, &mut completions, 1)?;
        assert_eq!(completions[&read], 1);
    }
    // Even with the read still queued, draining an abandoned request must
    // submit only the cancellation. No SQE can point into a removed buffer.
    submit_one(uring, &mut ring)?;
    if timing == CancelAt::BeforeSubmission {
        assert!(lock(&uring.in_flight)?.is_empty());
        receive(&mut ring, &mut completions, 1)?;
        assert_eq!(completions[&cancel], -libc::ENOENT);
    } else {
        receive(&mut ring, &mut completions, 2)?;
        if timing == CancelAt::PendingRead {
            assert_eq!(completions[&read], -libc::ECANCELED);
        }
    }
    drop(ring);

    // Deliver the two real kernel completions in the harder order even if
    // the local kernel produced them in the opposite order.
    assert_eq!(
        poller.dispatch_uring_completions(uring, [(cancel, completions[&cancel])]),
        0
    );
    if timing != CancelAt::BeforeSubmission {
        assert_eq!(
            file.native_close_count(),
            0,
            "cancel acknowledgement is not retirement"
        );
        {
            let map = lock(&uring.in_flight)?;
            let op = &map[&id];
            assert_eq!(op.phase, InFlightPhase::Abandoned);
            assert!(op.waiter.is_none());
            let OwnedOpBuffer::Bytes(bytes) = &op.buf else {
                return Err(io::Error::other("missing abandoned buffer"));
            };
            assert_eq!(bytes.as_ptr().addr(), address);
            if timing == CancelAt::ReadWinsRace {
                assert_eq!(bytes.as_ref(), &[42]);
            }
        }
        assert_eq!(
            poller.dispatch_uring_completions(uring, [(read, completions[&read])]),
            0
        );
    }
    assert!(lock(&uring.in_flight)?.is_empty());
    assert_eq!(poller.delivered_events(), 0);
    assert_eq!(file.native_close_count(), 1);
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| io::Error::other("poisoned io_uring lock"))
}

fn parked_read(uring: &IoUringBackend, child: &TaskHandle) -> io::Result<(u64, usize)> {
    let id = parked_operation(uring, child)?;
    let map = lock(&uring.in_flight)?;
    let OwnedOpBuffer::Bytes(bytes) = &map[&id].buf else {
        return Err(io::Error::other("missing read buffer"));
    };
    Ok((id, bytes.as_ptr().addr()))
}

fn parked_operation(uring: &IoUringBackend, child: &TaskHandle) -> io::Result<u64> {
    let deadline = Instant::now() + LIMIT;
    let generation = loop {
        if let ParkState::Parked { generation } = child.task().park.state() {
            break generation;
        }
        assert!(Instant::now() < deadline, "read did not park");
        std::thread::yield_now();
    };
    {
        let map = lock(&uring.in_flight)?;
        assert_eq!(map.len(), 1);
        let (&id, op) = map
            .iter()
            .next()
            .ok_or_else(|| io::Error::other("missing read operation"))?;
        assert_eq!(op.phase, InFlightPhase::Pending);
        let waiter = op
            .waiter
            .as_ref()
            .ok_or_else(|| io::Error::other("missing read waiter"))?;
        assert_eq!(waiter.wait_gen, generation);
        assert!(Arc::ptr_eq(&waiter.task, child.task()));
        Ok(id)
    }
}

fn submit_one(uring: &IoUringBackend, ring: &mut RingState) -> io::Result<()> {
    // The ring also starts with a PollAdd for its own wake descriptor.
    let queued = ring.ring.submission().len();
    uring.drain_pending_sqes(ring)?;
    assert_eq!(ring.ring.submission().len(), queued + 1);
    ring.ring.submit()?;
    assert!(ring.ring.submission().is_empty());
    Ok(())
}

fn receive(
    ring: &mut RingState,
    completions: &mut HashMap<u64, i32>,
    count: usize,
) -> io::Result<()> {
    let deadline = Instant::now() + LIMIT;
    loop {
        for cqe in ring.ring.completion() {
            if cqe.user_data() != pack_user_data(UringTag::Wake, 0) {
                assert!(completions.insert(cqe.user_data(), cqe.result()).is_none());
            }
        }
        if completions.len() >= count {
            assert_eq!(completions.len(), count);
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "missing CQEs, got {completions:?}");
        if let Err(err) = ring.submit_and_wait_for(remaining)
            && err.kind() != io::ErrorKind::Interrupted
        {
            return Err(err);
        }
    }
}
#[test]
fn late_accept_closes_the_unclaimed_socket_only_on_the_original_completion() -> io::Result<()> {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })?;
    let poller = Arc::new(IoUringPoller::new()?);
    let Backend::IoUring(uring) = &poller.backend else {
        return Err(io::Error::other("this test requires io_uring"));
    };
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut peer = TcpStream::connect(listener.local_addr()?)?;
    let fd = listener.as_raw_fd();
    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&poller);
    let child = runtime.spawn(move || {
        let result = worker.uring_accept(fd);
        let _ = tx.send(result.err().and_then(|e| e.raw_os_error()));
    })?;

    let id = parked_operation(uring, &child)?;
    let accept = pack_user_data(UringTag::AsyncOp, id);
    let cancel = pack_user_data(UringTag::Cancel, id);
    let mut completions = HashMap::new();
    {
        let mut ring = lock(&uring.ring_state)?;
        submit_one(uring, &mut ring)?;
        receive(&mut ring, &mut completions, 1)?;
        assert!(completions[&accept] >= 0);
        // The kernel has already created a socket. Only the test can
        // deliver that result. Have cancellation win the waiter first.
        runtime.cancel(&child, 0);
        assert_eq!(
            rx.recv_timeout(LIMIT).map_err(io::Error::other)?,
            Some(libc::ECANCELED)
        );
        child.join_blocking();
        submit_one(uring, &mut ring)?;
        receive(&mut ring, &mut completions, 2)?;
    }
    poller.dispatch_uring_completions(uring, [(cancel, completions[&cancel])]);
    let mut byte = [0u8];
    peer.set_nonblocking(true)?;
    assert!(matches!(peer.read(&mut byte), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    peer.set_nonblocking(false)?;
    peer.set_read_timeout(Some(LIMIT))?;
    poller.dispatch_uring_completions(uring, [(accept, completions[&accept])]);
    assert!(lock(&uring.in_flight)?.is_empty());
    assert_eq!(
        peer.read(&mut byte)?,
        0,
        "the unclaimed connection must be closed"
    );
    Ok(())
}

// Keep the kernel queue empty until an independent close and an attempt to
// reuse the same descriptor number. F_DUPFD_CLOEXEC only uses an unused fd.
#[test]
fn queued_read_keeps_the_original_description() -> io::Result<()> {
    use std::os::fd::IntoRawFd;
    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })?;
    let poller = Arc::new(IoUringPoller::new()?);
    let Backend::IoUring(uring) = &poller.backend else {
        return Err(io::Error::other("this test requires io_uring"));
    };
    let mut first = tempfile::tempfile()?;
    let mut second = tempfile::tempfile()?;
    first.write_all(b"F")?;
    second.write_all(b"S")?;
    let owner = rustix::io::fcntl_dupfd_cloexec(&first, 96)?;
    let fd = owner.as_raw_fd();
    // SAFETY: The new File owns the sole close responsibility for this fd.
    let file = unsafe { crate::io::File::from_raw_fd(owner.into_raw_fd()) };
    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&poller);
    let child = runtime.spawn(move || {
        let mut data = [0u8; 1];
        let result = worker.uring_read_at(fd, &mut data, 0);
        let _ = tx.send((result, data));
    })?;
    let (id, _) = parked_read(uring, &child)?;
    file.close();
    assert!(file.is_closed());
    let replacement = rustix::io::fcntl_dupfd_cloexec(&second, fd)?;
    let mut completions = HashMap::new();
    {
        let mut ring = lock(&uring.ring_state)?;
        submit_one(uring, &mut ring)?;
        receive(&mut ring, &mut completions, 1)?;
    }
    let tag = pack_user_data(UringTag::AsyncOp, id);
    poller.dispatch_uring_completions(uring, [(tag, completions[&tag])]);
    let (result, data) = rx.recv_timeout(LIMIT).map_err(io::Error::other)?;
    child.join_blocking();
    assert_eq!(result?, 1);
    assert_eq!(
        data,
        *b"F",
        "queued read was redirected from fd {fd} to replacement {}",
        replacement.as_raw_fd()
    );
    assert!(lock(&uring.in_flight)?.is_empty());
    Ok(())
}
