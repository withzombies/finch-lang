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
    deadline_to_poll_timeout_ms, duration_to_poll_timespec_parts, duration_to_timer_timespec_parts,
    epoll_mask_flags, epoll_update, is_uring_unavailable_errno, pack_user_data,
    transition_inflight_on_cqe, transition_inflight_on_waiter_resume, unpack_user_data,
};

/// A successful descriptor result, including zero, has exactly one owner.
/// Use a modeled OS acquisition in Kani and relinquish it without a syscall.
#[cfg_attr(kani, kani::proof_for_contract(crate::io::descriptor::take_new))]
pub(super) fn proof_descriptor_ownership() {
    use std::os::fd::IntoRawFd;
    #[cfg(kani)]
    let fd: i32 = kani::any();
    #[cfg(not(kani))]
    let fd = -1;
    // SAFETY: The model supplies exactly one fresh fd on success. Smoke
    // tests only supply an error, so never forge a live OS descriptor.
    let owner = unsafe { crate::io::descriptor::take_new(fd) };
    let recovered = owner.map(IntoRawFd::into_raw_fd);
    assert!(
        recovered == (fd >= 0).then_some(fd),
        "take exactly the successful descriptor including zero"
    );
    #[cfg(kani)]
    {
        kani::cover!(fd == 0, "descriptor zero");
        kani::cover!(fd > 0, "positive descriptor");
        kani::cover!(fd < 0, "failed acquisition");
    }
}

#[cfg(kani)]
pub(crate) fn valid_admission(state: usize, stream: bool, out: Option<usize>) -> bool {
    let busy = state & 2 != 0;
    let closed = state & 1 != 0;
    let readers = state >> 2;
    let full = readers == usize::MAX >> 2;
    match out {
        None => closed || (stream && busy) || (!stream && full),
        Some(next) => {
            !closed
                && !(stream && busy)
                && (stream || !full)
                && next & 1 == 0
                && (next & 2 != 0) == (stream || busy)
                && (next >> 2) == readers + usize::from(!stream)
        }
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::io::file::lease::admit))]
pub(super) fn proof_file_admission() {
    use crate::io::file::lease::admit;
    #[cfg(kani)]
    {
        let state = kani::any();
        let stream = kani::any();
        let out = admit(state, stream);
        assert!(
            valid_admission(state, stream, out),
            "admission preserves every prior claim"
        );
        kani::cover!(stream && state == 0 && out == Some(2), "stream admitted");
        kani::cover!(stream && state == 2 && out.is_none(), "cursor in use");
        kani::cover!(
            !stream && state == 2 && out == Some(6),
            "pread beside cursor"
        );
        kani::cover!(state == 1 && out.is_none(), "already closed");
        kani::cover!(
            !stream && state == usize::MAX - 1 && out.is_none(),
            "count overflow"
        );
    }
    #[cfg(not(kani))]
    {
        assert_eq!(admit(0, true), Some(2));
        assert_eq!(admit(2, true), None);
        assert_eq!(admit(2, false), Some(6));
        assert_eq!(admit(1, false), None);
        assert_eq!(admit(usize::MAX - 1, false), None);
    }
}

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
/// 5 [`UringTag`] variants and any 60-bit payload (`<= PAYLOAD_MASK`), and that out-of-range
/// 4-bit tags (`5..=15`) decode to `None`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_uring_user_data_tag_roundtrip() {
    let tag_raw: u8 = kani::any();
    let payload: u64 = kani::any();
    let masked = payload & PAYLOAD_MASK;

    if let Some(tag) = UringTag::from_u8(tag_raw) {
        assert!(tag_raw <= 4);
        let packed = pack_user_data(tag, masked);
        assert_eq!(unpack_user_data(packed), Some((tag, masked)));
    } else {
        assert!(tag_raw >= 5);
        if tag_raw <= 15 {
            let raw = ((tag_raw as u64) << 60) | masked;
            assert_eq!(unpack_user_data(raw), None);
        }
    }

    // Smoke-check all 5 variants explicitly so `--features kani-check` exercises every branch.
    let all_tags = [
        UringTag::Wake,
        UringTag::PollRead,
        UringTag::PollWrite,
        UringTag::AsyncOp,
        UringTag::Cancel,
    ];
    for tag in all_tags {
        let p = pack_user_data(tag, PAYLOAD_MASK);
        assert_eq!(unpack_user_data(p), Some((tag, PAYLOAD_MASK)));
    }
    assert_eq!(unpack_user_data(5u64 << 60), None);
    assert_eq!(unpack_user_data(u64::MAX), None);
}

// Linux CQE status, even when the harness runs on macOS.
const ECANCELED: i32 = 125;

/// Check four events for one submitted operation. A set bit is the original
/// operation's CQE (or a duplicate). A clear bit is a waiter resume. Every
/// ordering includes its shorter prefixes. Count *actions* emitted by the
/// production kernels independently of their phase. Linux tests still need
/// to check the map removals, actual buffer lifetime and delivery of CQEs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_uring_inflight_buffer_ownership_lifecycle() {
    check_inflight(kani::any(), kani::any(), kani::any());
}

fn check_inflight(events: u8, first: i32, duplicate: i32) {
    let cqe_first = events & 1 != 0;
    let mut completed = false;
    let mut resumed = false;
    let mut phase = InFlightPhase::Pending;
    let mut wakes = 0;
    let mut cancels = 0;
    let mut drops = 0;
    let mut handed_back = None;
    for bit in 0..4 {
        if events & (1 << bit) != 0 {
            let result = if completed { duplicate } else { first };
            let (next, action) = transition_inflight_on_cqe(phase, result);
            phase = next;
            match action {
                CqeAction::WakeWaiter => wakes += 1,
                CqeAction::DropBufferNow => drops += 1,
                CqeAction::IgnoreDuplicate => {}
            }
            completed = true;
        } else {
            let (next, action) = transition_inflight_on_waiter_resume(phase);
            phase = next;
            match action {
                WaiterAction::SubmitAsyncCancelAndKeepBuffer => cancels += 1,
                WaiterAction::TakeResultAndBuffer(value) => {
                    assert!(
                        handed_back.is_none(),
                        "never hand the same buffer back twice"
                    );
                    handed_back = Some(value);
                }
                WaiterAction::AlreadyHandled => {}
            }
            resumed = true;
        }

        // The first event determines who will reclaim the buffer. Neither
        // party may do so until both events have occurred.
        let done = completed && resumed;
        assert!(
            wakes == u8::from(cqe_first),
            "wake once only if completion wins"
        );
        assert!(
            cancels == u8::from(!cqe_first),
            "cancel once only if resume wins"
        );
        assert!(
            drops == u8::from(done && !cqe_first),
            "drop once on the first late CQE"
        );
        assert!(
            handed_back == (done && cqe_first).then_some(first),
            "hand back the first CQE result on resume"
        );
        let expected_phase = if done {
            InFlightPhase::Reclaimed
        } else if completed {
            InFlightPhase::Completed { result: first }
        } else {
            InFlightPhase::Abandoned
        };
        assert!(
            phase == expected_phase,
            "retain the original result or abandoned buffer until both events"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(
            cancels == 1 && !completed,
            "repeat resumes before the original CQE"
        );
        kani::cover!(
            wakes == 1 && !resumed,
            "completed buffer awaits the first resume"
        );
        kani::cover!(
            events == 0b0011 && first != duplicate && handed_back == Some(first),
            "first result survives a different duplicate and repeated resume"
        );
        kani::cover!(
            handed_back == Some(-ECANCELED),
            "hand back an error completion"
        );
        kani::cover!(
            events == 0b1100 && first >= 0 && drops == 1,
            "late successful completion after repeated resume"
        );
        kani::cover!(
            first == -ECANCELED && drops == 1,
            "late cancelled completion"
        );
    }
}

/// A private file ring accepts an ordered prefix of one or two entries.
/// Check two arbitrary CQEs, including duplicates, before deciding whether
/// the borrow can end. Only a matching completion releases accepted work.
/// No assumptions about successful submits or order of completion.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_file_worker_completion() {
    use crate::sched::file_completion::{Batch, Cache, Command, Next, Pending};
    use std::io::ErrorKind;

    let linked: bool = kani::any();
    let queued: usize = kani::any();
    let first: u64 = kani::any();
    let second: u64 = kani::any();
    let a: i32 = kani::any();
    let b: i32 = kani::any();
    let interrupted: bool = kani::any();
    let failed: bool = kani::any();
    let error = if interrupted {
        Some(ErrorKind::Interrupted)
    } else {
        failed.then_some(ErrorKind::Other)
    };

    let mut pending = Pending::new(if linked {
        Batch::TimedRead
    } else {
        Batch::Single
    });
    pending.observe_queue(queued);
    pending.record(first, a);
    pending.record(second, b);
    let step = pending.next(Command::Enter, error);

    // Independent oracle: File SQE IDs are 1 (single), 2 (read), 3 (timer).
    // A single unsubmitted entry in a linked batch must be the timer.
    let value = |tag| {
        if first == tag {
            Some(a)
        } else {
            (second == tag).then_some(b)
        }
    };
    let sent = queued == 0 || (linked && queued == 1);
    let owes_timer = linked && queued == 0;
    let data = value(if linked { 2 } else { 1 });
    let timer = value(3);
    let ready = sent && data.is_some() && (!owes_timer || timer.is_some());
    assert!(
        matches!(step, Next::Complete { .. }) == ready,
        "wait for every accepted file completion"
    );
    if let Next::Complete {
        result,
        timer: actual,
    } = step
    {
        assert!(
            Some(result) == data,
            "deliver the first matching file result"
        );
        assert!(
            actual == if owes_timer { timer } else { None },
            "pair the first timeout with its read"
        );
    }
    assert!(
        (step == Next::Reject) == (!sent && failed && !interrupted),
        "only an unsubmitted batch can fail without a completion"
    );
    let split = linked && queued == 1 && data.is_none();
    assert!(
        (step == Next::Wait(Command::CancelRead)) == split,
        "cancel a read left without a submitted timer"
    );
    assert!(
        (step == Next::Wait(Command::Drain))
            == (!ready && sent && !split && failed && !interrupted),
        "drain accepted work after an enter error"
    );
    if let Next::Wait(cmd @ (Command::CancelRead | Command::Drain)) = step {
        assert!(
            pending.next(cmd, error) == Next::Wait(Command::Drain),
            "never restart a draining file request"
        );
    }

    if owes_timer && first == 3 && second == 3 {
        pending.record(2, b);
        assert!(
            pending.next(Command::Enter, None)
                == Next::Complete {
                    result: b,
                    timer: Some(a)
                },
            "duplicate timeout cannot replace the first result"
        );
    }

    // The real worker uses this cache wrapper around the entire call.
    let mut slot = Cache::Ready(0usize);
    let result = slot.access(
        |ring| {
            *ring = queued;
            a
        },
        |ring| *ring,
    );
    assert_eq!(result, Some(a));
    assert!(
        matches!(slot, Cache::Ready(_)) == (queued == 0),
        "retire a ring with unsubmitted file pointers"
    );
    let mut offline = Cache::<usize>::Unavailable;
    assert!(offline.access(|_| 1, |_| 0).is_none());

    #[cfg(kani)]
    {
        kani::cover!(
            interrupted && !linked && queued == 1 && step == Next::Wait(Command::Enter),
            "retry before acceptance"
        );
        kani::cover!(
            linked && queued == 2 && step == Next::Reject,
            "reject an untouched queue"
        );
        kani::cover!(
            step == Next::Wait(Command::Drain),
            "wait error after acceptance"
        );
        kani::cover!(
            step == Next::Wait(Command::CancelRead),
            "only the read was submitted"
        );
        kani::cover!(
            linked && queued == 1 && ready && data == Some(-ECANCELED),
            "cancelled partial read"
        );
        kani::cover!(
            !linked && first > 3 && second == 1 && ready,
            "unrelated CQE before the file result"
        );
        kani::cover!(
            owes_timer && first == 2 && second == 3 && ready,
            "read before timer"
        );
        kani::cover!(
            owes_timer && first == 3 && second == 2 && ready,
            "timer before read"
        );
        kani::cover!(
            !linked && first == 1 && second == 1 && a != b && ready,
            "conflicting duplicate result"
        );
        kani::cover!(
            owes_timer && first == 2 && second == 2 && !ready,
            "two reads cannot replace a timer"
        );
    }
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

/// Proves `epoll_mask_flags` and `deadline_to_poll_timeout_ms` stay within `epoll_wait`'s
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

    assert_eq!(deadline_to_poll_timeout_ms(None), -1);
    assert_eq!(deadline_to_poll_timeout_ms(Some(Duration::ZERO)), 0);
    assert_eq!(
        deadline_to_poll_timeout_ms(Some(Duration::from_nanos(1))),
        1
    );
    assert_eq!(
        deadline_to_poll_timeout_ms(Some(Duration::from_nanos(1_000_001))),
        2
    );
    assert_eq!(deadline_to_poll_timeout_ms(Some(Duration::MAX)), i32::MAX);

    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    let valid = nanos < 1_000_000_000;
    kani::assume(valid);
    if !valid {
        return;
    }
    let t = deadline_to_poll_timeout_ms(Some(Duration::new(secs, nanos)));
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
    proof_descriptor_ownership();
    proof_file_admission();
    proof_file_worker_completion();
    for events in 0..16 {
        check_inflight(events, -ECANCELED, 7);
        check_inflight(events, 7, -ECANCELED);
    }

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
