//! Bounded Kani proofs covering the OS-independent `io_uring` and `epoll` fallback
//! invariants in `sched::poller_io_uring` and `sched::uring_fs`.
//!
//! Because `poller_io_uring`'s pure kernels are compiled on all targets (including macOS),
//! these harnesses run identically under Kani CBMC and Miri (Stacked + Tree Borrows) on
//! macOS arm64 and Linux arm64/x64.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use std::time::Duration;

use crate::sched::poller_io_uring::{
    CqeAction, EpollUpdate, InFlightPhase, LinkedReadOutcome, PAYLOAD_MASK, UringTag, WaiterAction,
    WakePending, clamp_io_len, classify_linked_read_outcome, cqe_result_to_errno,
    deadline_to_epoll_timeout_ms, duration_to_poll_timespec_parts,
    duration_to_timer_timespec_parts, epoll_mask_flags, epoll_update, is_uring_unavailable_errno,
    pack_user_data, transition_inflight_on_cqe, transition_inflight_on_waiter_resume,
    unpack_user_data,
};

/// Model eight producer requests or reactor acknowledgements in any order.
/// One write covers each nonempty batch. The first request after an
/// acknowledgement must write again. Real eventfd delivery needs Linux.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_uring_wake_coalescing_and_rearm() {
    check_wake_sequence(kani::any());
}

fn check_wake_sequence(ops: u8) {
    let pending = WakePending::default();
    let mut batch = 0;
    for bit in 0..8 {
        if ops & (1 << bit) == 0 {
            let write = pending.request();
            assert_eq!(write, batch == 0);
            batch += 1;
        } else if batch > 0 {
            pending.acknowledge();
            batch = 0;
        }
    }
    if batch > 0 {
        pending.acknowledge();
    }
    assert!(pending.request());
    assert!(!pending.request());
}

/// Proves 64-bit `io_uring` `user_data` packing/unpacking is a lossless bijection for all
/// 7 [`UringTag`] variants and any 60-bit payload (`<= PAYLOAD_MASK`), and that out-of-range
/// 4-bit tags (`7..=15`) decode to `None`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_user_data_tag_roundtrip() {
    let tag_raw: u8 = kani::any();
    let payload: u64 = kani::any();
    let masked = payload & PAYLOAD_MASK;

    if let Some(tag) = UringTag::from_u8(tag_raw) {
        assert!(tag_raw <= 6);
        let packed = pack_user_data(tag, masked);
        assert_eq!(unpack_user_data(packed), Some((tag, masked)));
    } else {
        assert!(tag_raw >= 7);
        if tag_raw <= 15 {
            let raw = ((tag_raw as u64) << 60) | masked;
            assert_eq!(unpack_user_data(raw), None);
        }
    }

    // Smoke-check all 7 variants explicitly so `--features kani-check` exercises every branch.
    let all_tags = [
        UringTag::Wake,
        UringTag::PollRead,
        UringTag::PollWrite,
        UringTag::Timer,
        UringTag::AsyncOp,
        UringTag::Cancel,
        UringTag::PollTimeout,
    ];
    for tag in all_tags {
        let p = pack_user_data(tag, PAYLOAD_MASK);
        assert_eq!(unpack_user_data(p), Some((tag, PAYLOAD_MASK)));
    }
    assert_eq!(unpack_user_data(7u64 << 60), None);
    assert_eq!(unpack_user_data(u64::MAX), None);
}

/// Proves the in-flight bounce-buffer ownership state machine prevents kernel DMA
/// use-after-free and double-free across every interleaving of CQE arrival and early
/// waiter cancellation/resumption:
/// - Normal path: `Pending -> (CQE) -> Completed -> (resume) -> Reclaimed` (buffer taken once).
/// - Early cancel: `Pending -> (resume) -> Abandoned -> (CQE) -> Reclaimed` (buffer kept while
///   `Abandoned`, `AsyncCancel` queued, buffer dropped only on late CQE).
/// - Duplicate CQE or duplicate resume never re-drops or re-hands-over a reclaimed buffer.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_inflight_buffer_ownership_lifecycle() {
    let result: i32 = kani::any();
    let cancel_first: bool = kani::any();

    let mut phase = InFlightPhase::Pending;
    let mut buffer_reclaimed_count: u8 = 0;

    if cancel_first {
        // Green thread wakes early before CQE arrives.
        let (p1, wa) = transition_inflight_on_waiter_resume(phase);
        assert_eq!(p1, InFlightPhase::Abandoned);
        assert_eq!(wa, WaiterAction::SubmitAsyncCancelAndKeepBuffer);
        // Buffer MUST NOT be reclaimed yet because kernel may still DMA into it.
        assert_eq!(buffer_reclaimed_count, 0);
        phase = p1;

        // Kernel later delivers the CQE (either `-ECANCELED` or completed result).
        let (p2, ca) = transition_inflight_on_cqe(phase, result);
        assert_eq!(p2, InFlightPhase::Reclaimed);
        assert_eq!(ca, CqeAction::DropBufferNow);
        buffer_reclaimed_count += 1;
        phase = p2;
    } else {
        // Kernel delivers CQE before green thread resumes.
        let (p1, ca) = transition_inflight_on_cqe(phase, result);
        assert_eq!(p1, InFlightPhase::Completed { result });
        assert_eq!(ca, CqeAction::WakeWaiter);
        // Buffer stays owned until the waiter takes it.
        assert_eq!(buffer_reclaimed_count, 0);
        phase = p1;

        // Duplicate CQE before resume is ignored.
        let (p_dup, ca_dup) = transition_inflight_on_cqe(phase, result.wrapping_add(1));
        assert_eq!(p_dup, phase);
        assert_eq!(ca_dup, CqeAction::IgnoreDuplicate);

        // Green thread resumes and takes ownership of the result + buffer.
        let (p2, wa) = transition_inflight_on_waiter_resume(phase);
        assert_eq!(p2, InFlightPhase::Reclaimed);
        assert_eq!(wa, WaiterAction::TakeResultAndBuffer(result));
        buffer_reclaimed_count += 1;
        phase = p2;
    }

    assert_eq!(phase, InFlightPhase::Reclaimed);
    assert_eq!(buffer_reclaimed_count, 1);

    // Terminal `Reclaimed` state ignores any spurious subsequent events.
    assert_eq!(
        transition_inflight_on_cqe(phase, result),
        (InFlightPhase::Reclaimed, CqeAction::IgnoreDuplicate)
    );
    assert_eq!(
        transition_inflight_on_waiter_resume(phase),
        (InFlightPhase::Reclaimed, WaiterAction::AlreadyHandled)
    );
}

/// Proves `Timespec` clamping, `i32::MIN`-safe CQE errno conversion, `clamp_io_len`, and
/// `is_uring_unavailable_errno` never overflow or panic for any input.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_timespec_and_errno_conversion() {
    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    let cond = nanos < 1_000_000_000;
    kani::assume(cond);
    if !cond {
        return;
    }
    let dur = Duration::new(secs, nanos);

    let (ts_sec, ts_nsec) = duration_to_timer_timespec_parts(dur);
    assert!(ts_sec <= i64::MAX as u64);
    assert!(ts_nsec < 1_000_000_000);
    assert!(ts_sec > 0 || ts_nsec >= 1_000);

    let (ps_sec, ps_nsec) = duration_to_poll_timespec_parts(dur);
    assert!(ps_sec <= i64::MAX as u64);
    assert!(ps_nsec < 1_000_000_000);

    assert_eq!(duration_to_timer_timespec_parts(Duration::ZERO), (0, 1_000));
    assert_eq!(duration_to_poll_timespec_parts(Duration::ZERO), (0, 0));

    let res: i32 = kani::any();
    match cqe_result_to_errno(res) {
        Ok(n) => {
            assert!(res >= 0);
            assert_eq!(n, res as usize);
        }
        Err(errno) => {
            assert!(res < 0);
            assert!(errno > 0);
            if res == i32::MIN {
                assert_eq!(errno, libc::EIO);
            } else {
                assert_eq!(errno, -res);
            }
        }
    }
    assert_eq!(cqe_result_to_errno(i32::MIN), Err(libc::EIO));

    let len: usize = kani::any();
    let clamped = clamp_io_len(len);
    assert!(clamped <= i32::MAX as u32);
    assert!((clamped as usize) <= len);

    assert!(is_uring_unavailable_errno(libc::ENOSYS));
    assert!(is_uring_unavailable_errno(libc::EPERM));
    assert!(!is_uring_unavailable_errno(libc::EINVAL));
    assert!(!is_uring_unavailable_errno(0));
}

/// Proves `classify_linked_read_outcome` distinguishes completed reads, `LinkTimeout`
/// cancellations (`-ECANCELED` + `-ETIME`/`0`), and other POSIX read errors without overflow.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_linked_read_timeout_classification() {
    const ECANCELED: i32 = 125;
    const ETIME: i32 = 62;

    let read_res: i32 = kani::any();
    let timeout_res: i32 = kani::any();
    let out = classify_linked_read_outcome(read_res, timeout_res, ECANCELED, ETIME);

    if read_res >= 0 {
        assert_eq!(out, LinkedReadOutcome::Bytes(read_res as usize));
    } else if read_res == -ECANCELED && (timeout_res == -ETIME || timeout_res == 0) {
        assert_eq!(out, LinkedReadOutcome::TimedOut);
    } else {
        match out {
            LinkedReadOutcome::Error(e) => {
                assert!(e > 0);
            }
            LinkedReadOutcome::Bytes(_) | LinkedReadOutcome::TimedOut => unreachable_check(false),
        }
    }

    assert_eq!(
        classify_linked_read_outcome(-ECANCELED, -ETIME, ECANCELED, ETIME),
        LinkedReadOutcome::TimedOut
    );
    assert_eq!(
        classify_linked_read_outcome(-ECANCELED, -ECANCELED, ECANCELED, ETIME),
        LinkedReadOutcome::Error(ECANCELED)
    );
    assert_eq!(
        classify_linked_read_outcome(i32::MIN, 0, ECANCELED, ETIME),
        LinkedReadOutcome::Error(libc::EIO)
    );
}

#[inline]
fn unreachable_check(cond: bool) {
    assert!(cond);
}

/// Given any installed read/write interests and any new pair of waiters,
/// the selected operation leaves exactly those waiters registered on success.
/// The slot lock serializes the operations. The syscall itself needs Linux tests.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_epoll_interest_transitions() {
    let installed = epoll_mask_flags(kani::any(), kani::any(), 1, 4);
    check_epoll_update(installed, kani::any(), kani::any());
}

fn check_epoll_update(installed: u32, read: bool, write: bool) {
    const IN: u32 = 0x001;
    const OUT: u32 = 0x004;
    let desired = epoll_mask_flags(read, write, IN, OUT);
    let result = match epoll_update(installed, desired) {
        EpollUpdate::Unchanged => installed,
        EpollUpdate::Add => {
            assert!(installed == 0 && desired != 0);
            desired
        }
        EpollUpdate::Modify => {
            assert!(installed != 0 && desired != 0 && installed != desired);
            desired
        }
        EpollUpdate::Remove => {
            assert!(installed != 0);
            0
        }
    };
    assert_eq!(result & IN != 0, read);
    assert_eq!(result & OUT != 0, write);
    assert_eq!(epoll_update(result, desired), EpollUpdate::Unchanged);

    // Consuming the old read leaves a concurrent writer installed.
    // Registering the next read must always submit a fresh ADD or MOD.
    let after_read = epoll_mask_flags(false, write, IN, OUT);
    let rearmed = epoll_mask_flags(true, write, IN, OUT);
    let update = epoll_update(after_read, rearmed);
    assert_eq!(
        update,
        if write {
            EpollUpdate::Modify
        } else {
            EpollUpdate::Add
        }
    );
}

/// Proves `epoll_mask_flags` and `deadline_to_epoll_timeout_ms` stay within `epoll_wait`'s
/// `[-1, i32::MAX]` contract without busy-spinning on sub-millisecond positive durations.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_epoll_mask_and_deadline_bounds() {
    const IN: u32 = 0x001;
    const OUT: u32 = 0x004;

    let has_read: bool = kani::any();
    let has_write: bool = kani::any();
    let mask = epoll_mask_flags(has_read, has_write, IN, OUT);
    assert_eq!((mask & IN) != 0, has_read);
    assert_eq!((mask & OUT) != 0, has_write);
    assert_eq!(mask & !(IN | OUT), 0);

    assert_eq!(deadline_to_epoll_timeout_ms(None), -1);
    assert_eq!(deadline_to_epoll_timeout_ms(Some(Duration::ZERO)), 0);
    assert_eq!(
        deadline_to_epoll_timeout_ms(Some(Duration::from_nanos(1))),
        1
    );
    assert_eq!(
        deadline_to_epoll_timeout_ms(Some(Duration::from_nanos(1_000_001))),
        2
    );
    assert_eq!(deadline_to_epoll_timeout_ms(Some(Duration::MAX)), i32::MAX);

    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    let valid = nanos < 1_000_000_000;
    kani::assume(valid);
    if !valid {
        return;
    }
    let t = deadline_to_epoll_timeout_ms(Some(Duration::new(secs, nanos)));
    assert!(t >= 0);
    assert_eq!(t == 0, secs == 0 && nanos == 0);
    if secs > i32::MAX as u64 / 1_000 {
        assert_eq!(t, i32::MAX);
    } else {
        let whole = secs * 1_000 + u64::from(nanos / 1_000_000);
        let partial = !nanos.is_multiple_of(1_000_000);
        let expected = (whole + u64::from(partial)).min(i32::MAX as u64);
        assert_eq!(t as u64, expected);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_uring_user_data_tag_roundtrip();
    proof_uring_wake_coalescing_and_rearm();
    check_wake_sequence(0b1010_0100);
    proof_uring_inflight_buffer_ownership_lifecycle();
    // Explicitly exercise both branches in concrete smoke mode.
    let (p1, wa) = transition_inflight_on_waiter_resume(InFlightPhase::Pending);
    assert_eq!(wa, WaiterAction::SubmitAsyncCancelAndKeepBuffer);
    let (p2, ca) = transition_inflight_on_cqe(p1, -125);
    assert_eq!(
        (p2, ca),
        (InFlightPhase::Reclaimed, CqeAction::DropBufferNow)
    );

    proof_uring_timespec_and_errno_conversion();
    proof_uring_linked_read_timeout_classification();
    proof_uring_epoll_mask_and_deadline_bounds();
    proof_epoll_interest_transitions();
    // The smoke version of kani::any() returns only default values. Exercise
    // all 16 installed / desired mask pairs under both Miri borrow models.
    for installed in [0, 1, 4, 5] {
        for read in [false, true] {
            for write in [false, true] {
                check_epoll_update(installed, read, write);
            }
        }
    }
}
