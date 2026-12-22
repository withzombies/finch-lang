// Embedded alongside the shared C record in generated async wrappers.
use super::__finch_future_abi::{CANCELLED, FutureStep, PENDING, READY};
use super::__finch_future_slot;
use std::{
    future::Future,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
};

struct Notify {
    wake: extern "C" fn(u64, u64),
    task: u64,
    generation: u64,
}

impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        (self.wake)(self.task, self.generation);
    }
}

/// # Safety
/// The runtime supplies a live frame exclusive to this invocation.
// SAFETY: A step borrows the frame only while its task is running.
// KANI: proof_async_future_slot
#[cfg_attr(kani, kani::requires(kani::mem::can_dereference(ptr)))]
pub(super) unsafe fn frame<'a>(ptr: *mut FutureStep) -> &'a mut FutureStep {
    if ptr.is_null() || !ptr.is_aligned() {
        std::process::abort();
    }
    // SAFETY: The owner keeps one initialized, exclusive frame through this step.
    // KANI: proof_async_future_slot
    unsafe { &mut *ptr }
}

/// # Safety
/// Each invocation uses the same export and live argument storage. The
/// caller keeps the pinned future on its owner and never polls concurrently.
// SAFETY: A generated thunk is the only writer of its state slot.
// KANI: proof_async_future_slot
#[cfg_attr(kani, kani::requires(__finch_future_slot::valid_slot::<F>(frame.state)))]
pub(super) unsafe fn poll<F: Future<Output = ()>>(
    frame: &mut FutureStep,
    create: impl FnOnce() -> F,
) -> i32 {
    let cancel = frame.generation == 0;
    let run = |future: core::pin::Pin<&mut F>| {
        if cancel {
            return true;
        }
        // A retained waker contains only an entry point and two integers.
        // The runtime discards duplicates and notifications for old polls.
        let waker = Waker::from(Arc::new(Notify {
            wake: frame.wake,
            task: frame.task,
            generation: frame.generation,
        }));
        matches!(
            future.poll(&mut Context::from_waker(&waker)),
            Poll::Ready(())
        )
    };
    // SAFETY: The generated closure creates one concrete future per export.
    // On pre-poll cancellation it still takes ownership of consumed boxes.
    // KANI: proof_async_future_slot
    if !unsafe { __finch_future_slot::visit(&mut frame.state, create, run) } {
        PENDING
    } else if cancel {
        CANCELLED
    } else {
        READY
    }
}
