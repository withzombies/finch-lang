//! Production queue and polling logic with bounded outcomes at the kernel
//! boundary. RefCell checks exclusive access and release at the guard
//! boundary without invoking an OS mutex. Linux tests separately exercise
//! SQE pointer and CQE lifetimes.
use crate::sched::poller_io_uring::submission;
use std::cell::RefCell;
use std::collections::VecDeque;

fn admission(first: bool, flushed: bool, second: bool) {
    let mut attempts = 0;
    let mut flushes = 0;
    let result = submission::push(
        &mut attempts,
        |tries| {
            *tries += 1;
            if *tries == 1 { first } else { second }
        },
        |_| {
            flushes += 1;
            if flushed { Ok(()) } else { Err(1) }
        },
        2,
    );
    assert!(flushes == i32::from(!first));
    assert!(attempts == 1 + i32::from(!first && flushed));
    assert!(
        result.is_ok() == (first || (flushed && second)),
        "only an accepted SQE may leave the pending queue"
    );
    if let Err(err) = result {
        assert!(err == if flushed { 2 } else { 1 });
    }
    #[cfg(kani)]
    {
        kani::cover!(first && result.is_ok(), "first push committed");
        kani::cover!(result == Err(1), "submission interrupted");
        kani::cover!(result == Err(2), "queue still full after flushing");
        kani::cover!(!first && result.is_ok(), "retry committed");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_uring_sqe_retry() {
    #[cfg(kani)]
    admission(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for bits in 0..8 {
        admission(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
    }
}

fn order(fail_at: u8, incoming: u8) -> u8 {
    let mut commands = VecDeque::with_capacity(3);
    commands.push_back(1_u8);
    commands.push_back(2);
    let pending = RefCell::new(commands);
    let mut accepted = 0;
    let result = submission::drain(
        || pending.borrow_mut(),
        |&op| {
            if op == 1 {
                // One new arrival while an older operation is being staged.
                pending.borrow_mut().push_back(incoming);
            }
            if op == fail_at {
                return Err(op);
            }
            accepted += 1;
            assert!(op == accepted, "each SQE commits in FIFO order");
            Ok(())
        },
    );
    let left = pending.into_inner();
    let first_left = if accepted == 2 {
        incoming
    } else {
        accepted + 1
    };
    assert!(
        left.len() == 3 - usize::from(accepted)
            && left.front() == Some(&first_left)
            && left.back() == Some(&incoming)
            && (accepted != 0 || left.get(1) == Some(&2)),
        "unaccepted SQEs must precede later arrivals without replay"
    );
    if fail_at == 1 {
        assert!(result == Err(1));
    } else if fail_at == 2 {
        assert!(result == Err(2));
    } else {
        assert!(result.is_ok());
    }
    accepted
}

fn incoming_id() -> u8 {
    #[cfg(kani)]
    {
        let id = kani::any::<u8>();
        kani::assume(id > 2);
        id
    }
    #[cfg(not(kani))]
    u8::MAX
}

// Split the three admission outcomes to keep each CBMC allocation graph
// small. The value of the later producer's command remains symbolic.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_uring_submission_order() {
    let accepted = order(2, incoming_id());
    #[cfg(kani)]
    kani::cover!(accepted == 1, "only failed suffix restored");
    assert!(accepted == 1);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_uring_submission_blocked() {
    let accepted = order(1, incoming_id());
    #[cfg(kani)]
    kani::cover!(accepted == 0, "all original SQEs retained");
    assert!(accepted == 0);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_uring_submission_accepted() {
    let accepted = order(0, incoming_id());
    #[cfg(kani)]
    kani::cover!(accepted == 2, "new arrival deferred");
    assert!(accepted == 2);
}

fn completions(wait_failed: bool, woke: bool, rearm_failed: bool) {
    let ring = RefCell::new(0_u8);
    let mut delivered = 0;
    let mut rearmed = false;
    let status = submission::poll(
        || ring.borrow_mut(),
        0_u8,
        |_| if wait_failed { Err(1) } else { Ok(()) },
        |round, batch| {
            *round += 1;
            *batch = *batch * 10 + *round;
            woke
        },
        |_| {
            rearmed = true;
            if rearm_failed { Err(2) } else { Ok(()) }
        },
        |batch| {
            assert!(
                ring.try_borrow_mut().is_ok(),
                "release the ring before dispatch"
            );
            delivered = batch;
            usize::from(batch)
        },
    );
    assert!(rearmed == (!wait_failed && woke));
    assert!(
        delivered == if rearmed { 12 } else { 1 },
        "dispatch every reaped CQE even when submission fails"
    );
    if wait_failed {
        assert!(status == Err(1));
    } else if rearmed && rearm_failed {
        assert!(status == Err(2));
    } else {
        assert!(status == Ok(usize::from(delivered)));
    }
    #[cfg(kani)]
    {
        kani::cover!(
            status == Err(1) && delivered == 1,
            "initial failure with ready CQE"
        );
        kani::cover!(
            status == Err(2) && delivered == 12,
            "rearm failure with two batches"
        );
        kani::cover!(status == Ok(12), "successful wake and rearm");
        kani::cover!(status == Ok(1), "no wake to rearm");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_uring_reaped_completions() {
    #[cfg(kani)]
    completions(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for bits in 0..8 {
        completions(bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_uring_sqe_retry();
    proof_uring_submission_order();
    proof_uring_submission_blocked();
    proof_uring_submission_accepted();
    proof_uring_reaped_completions();
}

#[cfg(all(test, not(kani)))]
#[test]
fn ring_queue_smoke() {
    smoke();
}
