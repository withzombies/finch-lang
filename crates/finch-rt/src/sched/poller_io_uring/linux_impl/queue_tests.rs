//! Force a real full SQ without scheduler timing or a worker task.
use super::*;
use std::time::Instant;

fn wait_ready(ring: &mut RingState, count: usize) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while ring.ring.completion().len() < count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "missing ring completions");
        if let Err(error) = ring.submit_and_wait_for(remaining)
            && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(error);
        }
    }
    Ok(())
}

#[test]
fn io_uring_full_sq_and_interrupted_rearm_preserve_cqes() -> io::Result<()> {
    let backend = IoUringBackend::new(IoUring::new(2)?)?;
    // The wake PollAdd occupies the first slot. Both removes target stale
    // polls, so the second must flush a full SQ and both must report ENOENT.
    for id in [1, 2] {
        backend.enqueue_sqe(PendingSqe::PollRemove {
            target_ud: pack_user_data(UringTag::PollRead, id),
        });
    }
    let mut delivered = Vec::new();
    let result = submission::poll(
        || backend.ring_state.lock().expect("ring state lock"),
        Vec::new(),
        |ring| {
            assert_eq!(ring.ring.submission().capacity(), 2);
            assert_eq!(ring.ring.submission().len(), 1);
            backend.drain_pending_sqes(ring)?;
            assert_eq!(ring.ring.submission().len(), 1);
            wait_ready(ring, 3)
        },
        |ring, cqes| backend.reap(ring, cqes),
        // The kernel has supplied all three CQEs. Only the subsequent
        // wake rearm is forced to fail, without consuming another SQ slot.
        |_| Err(io::Error::from_raw_os_error(libc::EAGAIN)),
        |cqes| {
            assert!(backend.ring_state.try_lock().is_ok());
            delivered = cqes;
            delivered.len()
        },
    );
    assert!(matches!(result, Err(e) if e.raw_os_error() == Some(libc::EAGAIN)));
    delivered.sort_unstable();
    assert_eq!(delivered.len(), 3);
    assert_eq!(delivered[0].0, pack_user_data(UringTag::Wake, 0));
    assert_ne!(delivered[0].1 & i32::from(libc::POLLIN), 0);
    assert_eq!(
        delivered[1],
        (pack_user_data(UringTag::Cancel, 1), -libc::ENOENT)
    );
    assert_eq!(
        delivered[2],
        (pack_user_data(UringTag::Cancel, 2), -libc::ENOENT)
    );

    // The next pass restores just the wake poll and accepts a new wake.
    backend.wake();
    let mut ring = backend.ring_state.lock().expect("ring state lock");
    assert!(!ring.wake_armed);
    backend.drain_pending_sqes(&mut ring)?;
    assert!(ring.wake_armed);
    assert_eq!(ring.ring.submission().len(), 1);
    wait_ready(&mut ring, 1)?;
    let mut fresh = Vec::new();
    assert!(backend.reap(&mut ring, &mut fresh));
    assert_eq!(fresh.len(), 1);
    Ok(())
}

/// A request that finds no room in the ring stays in the queue of the poller
/// and its task stays parked. So a ring of two entries serves many tasks.
#[test]
fn io_uring_full_ring_keeps_file_calls_waiting_without_an_error() -> io::Result<()> {
    use crate::sched::sysmon::RuntimeConfig;
    use crate::sched::worker::Runtime;

    const TASKS: usize = 300;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("numbers");
    let bytes: Vec<u8> = (0..TASKS).map(|n| (n % 251) as u8).collect();
    std::fs::write(&path, &bytes)?;
    let file = Arc::new(std::fs::File::open(&path)?);

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })?;
    let ring = IoUringBackend::new(IoUring::new(2)?)?;
    let poller = Arc::new(IoUringPoller::with_backend(Backend::IoUring(Box::new(
        ring,
    ))));
    let Backend::IoUring(uring) = &poller.backend else {
        return Err(io::Error::other("this test requires io_uring"));
    };
    let tasks = (0..TASKS)
        .map(|n| {
            let (poller, file) = (Arc::clone(&poller), Arc::clone(&file));
            rt.spawn(move || {
                let mut byte = [0];
                let read = poller.uring_read_at(file.as_raw_fd(), &mut byte, n as u64);
                assert_eq!(read.map_err(|e| e.to_string()), Ok(1));
                assert_eq!(byte, [(n % 251) as u8]);
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    // Nobody drives the ring yet, so every request is in the queue.
    let deadline = Instant::now() + Duration::from_secs(20);
    while uring.pending_sqes.lock().expect("queue lock").len() < TASKS {
        assert!(Instant::now() < deadline, "a task did not queue its read");
        std::thread::yield_now();
    }
    while !uring.in_flight.lock().expect("map lock").is_empty() {
        assert!(Instant::now() < deadline, "the full ring lost a read");
        // A full completion queue is an error for this pass alone.
        let _ = poller.poll_once(Some(Duration::from_millis(10)));
    }
    for task in tasks {
        assert_eq!(
            task.join_blocking(),
            crate::sched::task::TaskTerminal::Completed
        );
    }
    rt.shutdown();
    Ok(())
}
