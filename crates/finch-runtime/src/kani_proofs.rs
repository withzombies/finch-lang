//! Verify the real transitions under the reply lock for every ordering of
//! registration, re-poll, completion and cancellation in a five-step trace.
use crate::state::{Reply, next_key};
use std::task::Poll;

/// Check a single allocation, including saturation. The contract also
/// specifies the counter after the call, even if no key was returned.
#[cfg_attr(kani, kani::proof_for_contract(next_key))]
#[cfg_attr(not(kani), test)]
fn proof_callback_key_transition() {
    #[cfg(kani)]
    let start: u64 = kani::any();
    #[cfg(not(kani))]
    for start in [0, 1, u64::MAX - 1, u64::MAX] {
        check_successor(start);
    }
    #[cfg(kani)]
    check_successor(start);
}

fn check_successor(start: u64) {
    let mut key = start;
    let id = next_key(&mut key);
    if start == u64::MAX {
        assert!(id.is_none(), "exhausted keys must refuse registration");
        assert_eq!(key, start, "exhaustion must leave the counter retired");
    } else {
        assert_eq!(id, Some(start + 1), "registration must issue the next key");
        assert_eq!(key, start + 1, "registration must advance the counter");
    }
    #[cfg(kani)]
    {
        kani::cover!(id == Some(1), "first callback key");
        kani::cover!(id == Some(u64::MAX), "last usable callback key");
        kani::cover!(id.is_none(), "exhausted without wrapping");
    }
}

/// A callback may be late. After retiring one registration, no earlier
/// key may name the next job, even across the last successful issue.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(not(kani), test)]
fn proof_callback_keys_never_wrap() {
    #[cfg(kani)]
    check_pair(kani::any(), kani::any());
    #[cfg(not(kani))]
    for start in [0, 1, u64::MAX - 2, u64::MAX - 1, u64::MAX] {
        check_pair(start, start);
    }
}

fn check_pair(start: u64, previous: u64) {
    let mut counter = start;
    let first = next_key(&mut counter);
    let second = next_key(&mut counter);
    if let Some(id) = second {
        assert!(
            first.is_some_and(|old| old < id),
            "retired key was reissued"
        );
        assert!(
            previous > start || previous != id,
            "late callback matched a new job"
        );
        assert_eq!(counter, id);
    } else {
        assert_eq!(counter, u64::MAX);
    }
    #[cfg(kani)]
    {
        kani::cover!(first == Some(1) && second == Some(2), "two fresh jobs");
        kani::cover!(
            first == Some(u64::MAX) && second.is_none(),
            "retire final key"
        );
        kani::cover!(first.is_none() && second.is_none(), "permanent exhaustion");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(7))]
#[cfg_attr(not(kani), test)]
fn proof_single_delivery_and_waker_replacement() {
    #[cfg(kani)]
    check_trace(kani::any());
    #[cfg(not(kani))]
    for input in 0..1024 {
        check_trace(input);
    }
}

fn check_trace(mut events: u16) {
    let mut reply = Reply::Waiting(None);
    let mut last_waiter = None;
    let mut accepted = None;
    let mut closed = false;
    let mut delivered = 0;
    for step in 1u8..=5 {
        match events & 3 {
            0 | 1 => {
                let (result, replaced) = reply.poll(step);
                if let Some(value) = accepted.take() {
                    assert_eq!(
                        result,
                        Poll::Ready(value),
                        "deliver the accepted result once"
                    );
                    #[cfg(kani)]
                    kani::cover!(value == 1 && step == 2, "completion before the first poll");
                    assert_eq!(replaced, Some(step));
                    delivered += 1;
                    closed = true;
                } else {
                    assert!(result.is_pending());
                    if closed {
                        assert_eq!(replaced, Some(step));
                    } else {
                        assert_eq!(replaced, last_waiter.replace(step));
                    }
                }
            }
            2 => {
                let (wake, rejected) = reply.deliver(step);
                if closed || accepted.is_some() {
                    assert!(wake.is_none(), "a rejected completion cannot wake a waiter");
                    assert_eq!(
                        rejected,
                        Some(step),
                        "return the rejected payload to its sender"
                    );
                    #[cfg(kani)]
                    {
                        kani::cover!(
                            accepted.is_some(),
                            "duplicate completion before consumption"
                        );
                        kani::cover!(
                            closed && delivered == 0,
                            "late completion after cancellation"
                        );
                    }
                } else {
                    assert_eq!(wake, last_waiter.take(), "wake only the newest waiter");
                    assert!(rejected.is_none());
                    #[cfg(kani)]
                    kani::cover!(step == 3 && wake == Some(2), "replacement waiter notified");
                    accepted = Some(step);
                }
            }
            _ => {
                match reply.close() {
                    Reply::Closed => {
                        assert!(closed);
                    }
                    Reply::Waiting(waker) => {
                        assert!(!closed && accepted.is_none());
                        assert_eq!(waker, last_waiter.take(), "return the cancelled waiter");
                        #[cfg(kani)]
                        kani::cover!(waker.is_some(), "cancel with a waiter");
                    }
                    Reply::Ready(value) => {
                        assert!(!closed && last_waiter.is_none());
                        assert_eq!(Some(value), accepted.take(), "return the unclaimed result");
                        #[cfg(kani)]
                        kani::cover!(value == 1 && step == 2, "cancel with a completed result");
                    }
                }
                closed = true;
            }
        }
        // Check the retained state on every step, including the last one.
        // A stale resource might otherwise only be observable on a sixth call.
        match &reply {
            Reply::Waiting(waiter) => {
                assert!(
                    !closed && accepted.is_none(),
                    "a finished reply cannot reopen"
                );
                assert_eq!(*waiter, last_waiter, "keep the latest registered waiter");
            }
            Reply::Ready(value) => {
                assert!(!closed && last_waiter.is_none());
                assert_eq!(Some(*value), accepted, "keep the first accepted result");
            }
            Reply::Closed => {
                assert!(closed, "a live reply cannot retire early");
            }
        }
        assert!(delivered <= 1);
        events >>= 2;
    }
}

mod host;
