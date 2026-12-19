//! Verify the real transitions under the reply lock for every ordering of
//! registration, re-poll, completion and cancellation in a five-step trace.
use crate::state::{Reply, next_key};
use std::task::Poll;

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(not(kani), test)]
fn proof_callback_keys_never_wrap() {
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
    match next_key(&mut key) {
        Some(id) => assert!(id > start && key == id),
        None => assert!(start == u64::MAX && key == start),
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
                    assert_eq!(result, Poll::Ready(value));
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
                    assert!(wake.is_none() && rejected == Some(step));
                } else {
                    assert_eq!(wake, last_waiter.take());
                    assert!(rejected.is_none());
                    accepted = Some(step);
                }
            }
            _ => {
                match reply.close() {
                    Reply::Closed => assert!(closed),
                    Reply::Waiting(waker) => {
                        assert!(!closed && accepted.is_none());
                        assert_eq!(waker, last_waiter.take());
                    }
                    Reply::Ready(value) => {
                        assert!(!closed && last_waiter.is_none());
                        assert_eq!(Some(value), accepted.take());
                    }
                }
                closed = true;
            }
        }
        assert!(delivered <= 1);
        events >>= 2;
    }
}
