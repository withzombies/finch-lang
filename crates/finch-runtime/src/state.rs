//! Whoever gets the reply lock first owns the next transition. These
//! functions always return replaced resources so user-defined destructors
//! and wakers run after releasing the lock, even on cancellation.
use std::{mem, task::Poll};

pub(crate) enum Reply<T, W> {
    Waiting(Option<W>),
    Ready(T),
    Closed,
}

impl<T, W> Reply<T, W> {
    pub(crate) fn poll(&mut self, waker: W) -> (Poll<T>, Option<W>) {
        match mem::replace(self, Self::Closed) {
            Self::Waiting(previous) => {
                *self = Self::Waiting(Some(waker));
                (Poll::Pending, previous)
            }
            Self::Ready(value) => (Poll::Ready(value), Some(waker)),
            Self::Closed => (Poll::Pending, Some(waker)),
        }
    }

    pub(crate) fn deliver(&mut self, value: T) -> (Option<W>, Option<T>) {
        if let Self::Waiting(waiter) = self {
            let wake = waiter.take();
            *self = Self::Ready(value);
            (wake, None)
        } else {
            (None, Some(value))
        }
    }

    pub(crate) fn close(&mut self) -> Self {
        mem::replace(self, Self::Closed)
    }
}

/// Never wrap and reissue a retired key to a late callback.
#[cfg_attr(kani, kani::modifies(last))]
#[cfg_attr(kani, kani::ensures(|issued: &Option<u64>| transition(old(*last), *last, *issued)))]
pub(crate) fn next_key(last: &mut u64) -> Option<u64> {
    *last = last.checked_add(1)?;
    Some(*last)
}

#[cfg(kani)]
fn transition(previous: u64, current: u64, issued: Option<u64>) -> bool {
    match issued {
        Some(id) => id == current && id > previous && id - previous == 1,
        None => previous == u64::MAX && current == previous,
    }
}
