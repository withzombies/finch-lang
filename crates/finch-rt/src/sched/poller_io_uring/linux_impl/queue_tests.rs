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
