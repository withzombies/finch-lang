//! Describe Finch's stack switches to AddressSanitizer. A continuation
//! keeps its own fake-stack handle in its suspended frame. The first
//! instruction path on the destination restores that stack's handle.
//! Pinned tasks always return to their original worker.

use super::segments::Bounds;
use super::{GuardedStack, NativeThunkFn, Task};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

// SAFETY: These are the fiber interfaces from compiler-rt's
// sanitizer/common_interface_defs.h and sanitizer/asan_interface.h.
// KANI: proof_guarded_segment_handoff
unsafe extern "C" {
    fn __sanitizer_start_switch_fiber(save: *mut *mut c_void, bottom: *const c_void, size: usize);
    fn __sanitizer_finish_switch_fiber(
        saved: *mut c_void,
        bottom: *mut *const c_void,
        size: *mut usize,
    );
    fn __asan_unpoison_memory_region(base: *const c_void, size: usize);
}

thread_local! {
    static WORKER: Cell<Bounds> = const { Cell::new(Bounds { lo: 0, hi: 0, used: 0 }) };
}

pub(super) struct Saved(*mut c_void);

impl Saved {
    // Neither the switching frame nor its handle may itself be placed
    // on the fake stack that a terminal switch is about to destroy.
    #[sanitize(address = "off")]
    fn leave(target: Bounds, last: bool) -> Self {
        let mut handle = null_mut();
        let save = if last { null_mut() } else { &raw mut handle };
        // SAFETY: Only an exclusive live destination's writable range
        // is passed. A null output retires the departing stack for good.
        // KANI: proof_guarded_segment_handoff
        unsafe {
            __sanitizer_start_switch_fiber(save, target.lo as *const c_void, target.hi - target.lo);
        }
        Self(handle)
    }

    #[sanitize(address = "off")]
    fn arrive(self) -> Bounds {
        let mut bottom = null();
        let mut size = 0;
        // SAFETY: Exactly one matching start preceded this transfer.
        // The handle came from this continuation, or is null on entry.
        // KANI: proof_guarded_segment_handoff
        unsafe { __sanitizer_finish_switch_fiber(self.0, &raw mut bottom, &raw mut size) };
        Bounds::from_span(bottom.addr(), size).unwrap_or_else(|| std::process::abort())
    }

    pub(super) fn resume(self) {
        self.arrive();
    }

    pub(super) fn back_on_worker(self, task: &Task) {
        let suspended = self.arrive();
        *task.resume_bounds.lock().unwrap_or_else(|e| e.into_inner()) = suspended;
    }
}

pub(super) fn to_task(task: &Task) -> Saved {
    let target = *task.resume_bounds.lock().unwrap_or_else(|e| e.into_inner());
    Saved::leave(target, false)
}

pub(super) fn enter_task() {
    let worker = Saved(null_mut()).arrive();
    WORKER.set(worker);
}

// A terminal leave destroys the departing fake stack before this function
// returns. Its return slot and epilogue must stay on the physical stack.
#[sanitize(address = "off")]
pub(super) fn to_worker(complete: bool) -> Saved {
    Saved::leave(WORKER.get(), complete)
}

pub(super) fn retire_root(stack: &GuardedStack) {
    // The terminal switch never returns through the task trampoline.
    // Clear its abandoned red zones only after the worker reclaimed
    // exclusive ownership, before the root goes into the spare pool.
    // SAFETY: The task is complete. No frame can resume on this mapping.
    // The guard page stays inaccessible.
    // KANI: proof_worker_context_switch_and_stack_reclaim_state
    unsafe { __asan_unpoison_memory_region(stack.stack_lo().cast(), stack.usable_size()) };
}

struct Call {
    function: NativeThunkFn,
    argument: *mut c_void,
}

// SAFETY: Called synchronously by call with its stack-local packet.
// KANI: proof_guarded_segment_handoff
#[sanitize(address = "off")]
unsafe extern "C" fn on_stack(arg: *mut c_void) -> i32 {
    let parent = Saved(null_mut()).arrive();
    // SAFETY: The parent keeps the packet live until this call returns.
    // The thunk can park on a linked segment but cannot unwind.
    // KANI: proof_guarded_segment_handoff
    let result = unsafe {
        let call = &*arg.cast::<Call>();
        (call.function)(call.argument)
    };
    Saved::leave(parent, true);
    result
}

type Enter = unsafe extern "C" fn(*mut u8, NativeThunkFn, *mut c_void) -> i32;

/// # Safety
/// The architecture's stack trampoline must invoke its callback once
/// on the exclusively borrowed stack, without unwinding or retaining
/// the packet. The thunk and argument must satisfy the same contract.
// KANI: proof_guarded_segment_handoff
pub(super) unsafe fn call(
    stack: &GuardedStack,
    function: NativeThunkFn,
    argument: *mut c_void,
    enter: Enter,
) -> i32 {
    let mut packet = Call { function, argument };
    let sp = stack.initial_sp();
    let saved = Saved::leave(Bounds::of(stack), false);
    // SAFETY: The caller supplies an empty stack and a synchronous
    // trampoline. The parent frame stays live until control returns.
    // KANI: proof_guarded_segment_handoff
    let result = unsafe { enter(sp, on_stack, (&raw mut packet).cast()) };
    saved.resume();
    result
}
