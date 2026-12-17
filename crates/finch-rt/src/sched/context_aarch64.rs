//! macOS arm64 (`aarch64-apple-darwin`) cooperative context switch & native stack trampoline.
//!
//! Saves and restores the full AArch64 AAPCS64 callee-saved register set across
//! cooperative call-boundary switches (`book/workers.md#entering-and-leaving-a-stack`):
//! - Stack pointer `sp`
//! - General-purpose callee-saved registers `x19..=x28`
//! - Frame pointer `x29` (`fp`) and link register `x30` (`lr`)
//! - SIMD / floating-point callee-saved registers `d8..=d15`
//!
//! Rust panics NEVER unwind across a context switch; the task entry trampoline
//! invokes a Rust `extern "C"` wrapper that catches unwinds before switching back
//! to the worker's scheduler context.

use core::ffi::c_void;
use core::mem::offset_of;

use finch_abi::STACK_ALIGNMENT_BYTES;

use crate::sched::stack::GuardedStack;

/// Saved AArch64 CPU execution state for a green thread or worker scheduler loop.
///
/// Field offsets are compile-time verified against the `global_asm!` offsets below.
#[repr(C, align(16))]
#[derive(Debug, Default, Clone, Copy)]
pub struct CpuContext {
    /// Stack pointer (`sp`), offset `0`.
    pub sp: u64,
    /// Callee-saved general register `x19`, offset `8`.
    pub x19: u64,
    /// Callee-saved general register `x20`, offset `16`.
    pub x20: u64,
    /// Callee-saved general register `x21`, offset `24`.
    pub x21: u64,
    /// Callee-saved general register `x22`, offset `32`.
    pub x22: u64,
    /// Callee-saved general register `x23`, offset `40`.
    pub x23: u64,
    /// Callee-saved general register `x24`, offset `48`.
    pub x24: u64,
    /// Callee-saved general register `x25`, offset `56`.
    pub x25: u64,
    /// Callee-saved general register `x26`, offset `64`.
    pub x26: u64,
    /// Callee-saved general register `x27`, offset `72`.
    pub x27: u64,
    /// Callee-saved general register `x28`, offset `80`.
    pub x28: u64,
    /// Frame pointer `x29` (`fp`), offset `88`.
    pub x29: u64,
    /// Link register `x30` (`lr`), offset `96`.
    pub x30: u64,
    /// Callee-saved SIMD/FP register `d8`, offset `104`.
    pub d8: u64,
    /// Callee-saved SIMD/FP register `d9`, offset `112`.
    pub d9: u64,
    /// Callee-saved SIMD/FP register `d10`, offset `120`.
    pub d10: u64,
    /// Callee-saved SIMD/FP register `d11`, offset `128`.
    pub d11: u64,
    /// Callee-saved SIMD/FP register `d12`, offset `136`.
    pub d12: u64,
    /// Callee-saved SIMD/FP register `d13`, offset `144`.
    pub d13: u64,
    /// Callee-saved SIMD/FP register `d14`, offset `152`.
    pub d14: u64,
    /// Callee-saved SIMD/FP register `d15`, offset `160`.
    pub d15: u64,
    /// Explicit trailing padding to keep total struct size a multiple of 16 bytes.
    pub _pad: u64,
}

const _: () = {
    assert!(offset_of!(CpuContext, sp) == 0);
    assert!(offset_of!(CpuContext, x19) == 8);
    assert!(offset_of!(CpuContext, x20) == 16);
    assert!(offset_of!(CpuContext, x21) == 24);
    assert!(offset_of!(CpuContext, x22) == 32);
    assert!(offset_of!(CpuContext, x23) == 40);
    assert!(offset_of!(CpuContext, x24) == 48);
    assert!(offset_of!(CpuContext, x25) == 56);
    assert!(offset_of!(CpuContext, x26) == 64);
    assert!(offset_of!(CpuContext, x27) == 72);
    assert!(offset_of!(CpuContext, x28) == 80);
    assert!(offset_of!(CpuContext, x29) == 88);
    assert!(offset_of!(CpuContext, x30) == 96);
    assert!(offset_of!(CpuContext, d8) == 104);
    assert!(offset_of!(CpuContext, d9) == 112);
    assert!(offset_of!(CpuContext, d10) == 120);
    assert!(offset_of!(CpuContext, d11) == 128);
    assert!(offset_of!(CpuContext, d12) == 136);
    assert!(offset_of!(CpuContext, d13) == 144);
    assert!(offset_of!(CpuContext, d14) == 152);
    assert!(offset_of!(CpuContext, d15) == 160);
    assert!(core::mem::size_of::<CpuContext>() == 176);
};

/// Signature of the Rust `extern "C"` task entry function invoked by `_finch_task_trampoline`.
///
/// The function MUST NOT return and MUST NOT unwind across the context switch;
/// it must finish by context-switching back to the worker's scheduler context.
pub type TaskEntryFn = unsafe extern "C" fn(*mut c_void) -> !;

/// Signature of a direct foreign thunk invoked on a native call stack.
pub type NativeThunkFn = unsafe extern "C" fn(*mut c_void) -> i32;

impl CpuContext {
    /// Initializes a fresh context ready to launch `entry(arg)` on `stack`.
    ///
    /// On the first `context_switch` into this context, execution jumps to
    /// `_finch_task_trampoline` with `sp` 16-byte aligned, `x29 == 0`,
    /// `x19 == entry`, and `x20 == arg`.
    pub fn init_for_task(stack: &GuardedStack, entry: TaskEntryFn, arg: *mut c_void) -> Self {
        let sp = stack.initial_sp().addr();
        assert_eq!(
            sp % STACK_ALIGNMENT_BYTES,
            0,
            "initial task sp must be 16-byte aligned"
        );
        Self {
            sp: sp as u64,
            x19: entry as usize as u64,
            x20: arg.addr() as u64,
            x29: 0,
            x30: finch_task_trampoline as *const () as usize as u64,
            ..Self::default()
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", not(miri)))]
core::arch::global_asm!(
    ".text",
    ".globl _finch_context_switch",
    ".p2align 2",
    "_finch_context_switch:",
    // x0 = from (*mut CpuContext), x1 = to (*const CpuContext)
    "mov x2, sp",
    "str x2, [x0, #0]",
    "stp x19, x20, [x0, #8]",
    "stp x21, x22, [x0, #24]",
    "stp x23, x24, [x0, #40]",
    "stp x25, x26, [x0, #56]",
    "stp x27, x28, [x0, #72]",
    "stp x29, x30, [x0, #88]",
    "stp d8,  d9,  [x0, #104]",
    "stp d10, d11, [x0, #120]",
    "stp d12, d13, [x0, #136]",
    "stp d14, d15, [x0, #152]",
    // Restore target context
    "ldr x2, [x1, #0]",
    "mov sp, x2",
    "ldp x19, x20, [x1, #8]",
    "ldp x21, x22, [x1, #24]",
    "ldp x23, x24, [x1, #40]",
    "ldp x25, x26, [x1, #56]",
    "ldp x27, x28, [x1, #72]",
    "ldp x29, x30, [x1, #88]",
    "ldp d8,  d9,  [x1, #104]",
    "ldp d10, d11, [x1, #120]",
    "ldp d12, d13, [x1, #136]",
    "ldp d14, d15, [x1, #152]",
    "ret",
    "",
    ".globl _finch_task_trampoline",
    ".p2align 2",
    "_finch_task_trampoline:",
    // Entered via `ret` from `_finch_context_switch`:
    //   sp  = 16-byte aligned top of guarded task stack
    //   x19 = TaskEntryFn (`extern "C" fn(*mut c_void) -> !`)
    //   x20 = arg (`*mut c_void`)
    //   x29 = 0 (root frame sentinel)
    "mov x0, x20",
    "blr x19",
    // Safety trap: TaskEntryFn is diverging (`-> !`) and must never return.
    "brk #1",
    "",
    ".globl _finch_call_on_stack",
    ".p2align 2",
    "_finch_call_on_stack:",
    // x0 = native_stack_top (*mut u8), x1 = thunk (NativeThunkFn), x2 = arg (*mut c_void)
    // Preserve fp, lr, and callee-saved x19 on the caller's Finch stack.
    "stp x29, x30, [sp, #-32]!",
    "str x19, [sp, #16]",
    "mov x29, sp",
    // Save caller's Finch sp in x19, then switch to 16-byte aligned native stack.
    "mov x19, sp",
    "and x0, x0, #-16",
    "mov sp, x0",
    // Invoke thunk(arg); return value arrives in w0/x0.
    "mov x0, x2",
    "blr x1",
    // Restore caller's Finch sp and saved registers.
    "mov sp, x19",
    "ldr x19, [sp, #16]",
    "ldp x29, x30, [sp], #32",
    "ret",
);

// SAFETY: Assembly symbols `_finch_context_switch`, `_finch_task_trampoline`, and
// `_finch_call_on_stack` are defined immediately above in `global_asm!` with matching
// macOS AArch64 C ABI signatures.
#[cfg(all(target_os = "macos", target_arch = "aarch64", not(miri)))]
unsafe extern "C" {
    /// Saves the current AArch64 callee-saved registers into `from` and restores `to`.
    ///
    /// # Safety
    /// - `from` must be a valid, uniquely owned, 16-byte aligned `*mut CpuContext`.
    /// - `to` must point to a valid, initialized `CpuContext` whose stack is live and
    ///   not currently executing on any other OS thread.
    /// - No scheduler locks or Rust unwinding frames may cross this switch.
    pub fn finch_context_switch(from: *mut CpuContext, to: *const CpuContext);

    /// Assembly trampoline target for newly initialized task contexts.
    fn finch_task_trampoline();

    /// Executes `thunk(arg)` on `native_stack_top` (aligned down to 16 bytes) and restores
    /// the calling Finch stack upon return.
    ///
    /// # Safety
    /// - `native_stack_top` must point to the high end of a live writable stack region
    ///   not currently in use by any other call or thread.
    /// - `thunk` must not unwind (panic must abort or be caught inside `thunk`).
    pub fn finch_call_on_stack(
        native_stack_top: *mut u8,
        thunk: NativeThunkFn,
        arg: *mut c_void,
    ) -> i32;
}

/// Miri stubs for AArch64 assembly primitives so `finch-rt` compiles and runs
/// host-thread / non-asm tests cleanly under `cargo +nightly miri`.
#[cfg(miri)]
fn finch_task_trampoline() {}

/// Miri stub for `finch_context_switch` (inline/global assembly is not executable under Miri).
///
/// # Safety
/// Must never be invoked under Miri; aborts immediately if called.
#[cfg(miri)]
pub unsafe fn finch_context_switch(_from: *mut CpuContext, _to: *const CpuContext) {
    std::process::abort();
}

/// Miri stub for `finch_call_on_stack`: invokes `thunk(arg)` directly on the host stack
/// without switching stack pointers.
///
/// # Safety
/// Caller guarantees `thunk` and `arg` satisfy the `NativeThunkFn` C ABI contract.
#[cfg(miri)]
pub unsafe fn finch_call_on_stack(
    _native_stack_top: *mut u8,
    thunk: NativeThunkFn,
    arg: *mut c_void,
) -> i32 {
    // SAFETY: Caller upholds the `NativeThunkFn` contract.
    unsafe { thunk(arg) }
}

/// Safe-ish Rust wrapper around `_finch_context_switch`.
///
/// # Safety
/// - `from` must be valid for writes and not aliased by another thread.
/// - `to` must point to an initialized `CpuContext` owning an inactive live stack.
/// - Caller must not hold any scheduler mutexes or active exclusive borrows across the switch.
#[inline]
pub unsafe fn context_switch(from: *mut CpuContext, to: *const CpuContext) {
    // SAFETY: Caller upholds all `finch_context_switch` preconditions.
    unsafe { finch_context_switch(from, to) };
}

/// Executes `thunk(arg)` on the supplied dedicated native `GuardedStack`.
///
/// # Safety
/// - `native_stack` must not be concurrently used by any other thread or nested call.
/// - `thunk` must uphold the `extern "C"` ABI and never unwind.
#[inline]
pub unsafe fn call_on_native_stack(
    native_stack: &GuardedStack,
    thunk: NativeThunkFn,
    arg: *mut c_void,
) -> i32 {
    let sp = native_stack.initial_sp();
    // SAFETY: `sp` is the 16-byte aligned top of an owned writable `GuardedStack`
    // and caller guarantees exclusive access and no unwinding from `thunk`.
    unsafe { finch_call_on_stack(sp, thunk, arg) }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64", not(miri)))]
mod tests {
    use super::*;
    use core::cell::UnsafeCell;

    struct SwitchFixture {
        sched_ctx: UnsafeCell<CpuContext>,
        task_ctx: UnsafeCell<CpuContext>,
        observed_sp_mod_16: usize,
        steps: Vec<u64>,
        preserved_ok: bool,
    }

    // SAFETY: Test-only helper; `fixture` must point to a live `SwitchFixture` on the scheduler stack.
    #[inline(never)]
    unsafe fn nested_level_2(fixture: *mut SwitchFixture, a: u64, b: f64) -> (u64, f64) {
        let local_int = a.wrapping_mul(3).wrapping_add(7);
        let local_fp = b * 2.5 + 1.25;
        // SAFETY: Single-threaded test fixture; pointers remain valid across switch.
        unsafe {
            (*fixture).steps.push(2);
            context_switch((*fixture).task_ctx.get(), (*fixture).sched_ctx.get());
            (*fixture).steps.push(4);
        }
        (local_int, local_fp)
    }

    // SAFETY: Test-only helper; `fixture` must point to a live `SwitchFixture` on the scheduler stack.
    #[inline(never)]
    unsafe fn nested_level_1(fixture: *mut SwitchFixture) {
        let mut sp_val: usize;
        // SAFETY: Reading current `sp` on AArch64 is pure and side-effect free.
        unsafe {
            core::arch::asm!("mov {}, sp", out(reg) sp_val);
            (*fixture).observed_sp_mod_16 = sp_val % 16;
            (*fixture).steps.push(1);
        }
        let (r_int, r_fp) = unsafe { nested_level_2(fixture, 19, 3.5) };
        let expected_int = 19u64 * 3 + 7;
        let expected_fp = 3.5f64 * 2.5 + 1.25;
        // SAFETY: Single-threaded test fixture access.
        unsafe {
            (*fixture).preserved_ok =
                r_int == expected_int && (r_fp - expected_fp).abs() < f64::EPSILON;
            (*fixture).steps.push(5);
        }
    }

    // SAFETY: Test trampoline entry; `arg` must be a valid `*mut SwitchFixture`.
    unsafe extern "C" fn test_task_entry(arg: *mut c_void) -> ! {
        let fixture = arg.cast::<SwitchFixture>();
        // SAFETY: `fixture` is live on the scheduler stack for the entire test.
        unsafe {
            nested_level_1(fixture);
            context_switch((*fixture).task_ctx.get(), (*fixture).sched_ctx.get());
        }
        std::process::abort();
    }

    #[test]
    fn context_switch_preserves_nested_frames_and_alignment() {
        let stack = GuardedStack::allocate_default().expect("allocate stack");
        let mut fixture = SwitchFixture {
            sched_ctx: UnsafeCell::new(CpuContext::default()),
            task_ctx: UnsafeCell::new(CpuContext::default()),
            observed_sp_mod_16: 99,
            steps: Vec::new(),
            preserved_ok: false,
        };
        let fixture_ptr = (&mut fixture as *mut SwitchFixture).cast::<c_void>();
        *fixture.task_ctx.get_mut() =
            CpuContext::init_for_task(&stack, test_task_entry, fixture_ptr);

        // SAFETY: Single-threaded switch into valid initialized `task_ctx` and back.
        unsafe {
            context_switch(fixture.sched_ctx.get(), fixture.task_ctx.get());
            fixture.steps.push(3);
            context_switch(fixture.sched_ctx.get(), fixture.task_ctx.get());
        }

        assert_eq!(fixture.observed_sp_mod_16, 0);
        assert_eq!(fixture.steps, vec![1, 2, 3, 4, 5]);
        assert!(fixture.preserved_ok);
    }

    // SAFETY: Test native thunk; `arg` must point to a valid initialized `i32`.
    unsafe extern "C" fn sample_native_thunk(arg: *mut c_void) -> i32 {
        let mut sp_val: usize;
        // SAFETY: Reading `sp` on AArch64 has no side effects.
        unsafe {
            core::arch::asm!("mov {}, sp", out(reg) sp_val);
        }
        assert_eq!(sp_val % 16, 0, "native stack sp must be 16-byte aligned");
        // SAFETY: Caller passes valid `*mut i32`.
        let val = unsafe { *arg.cast::<i32>() };
        val + 23
    }

    #[test]
    fn call_on_native_stack_switches_and_returns_value() {
        let native_stack = GuardedStack::allocate_native_call_stack().expect("native stack");
        let mut input = 19i32;
        // SAFETY: `native_stack` is exclusively owned and `sample_native_thunk` never unwinds.
        let out = unsafe {
            call_on_native_stack(
                &native_stack,
                sample_native_thunk,
                (&mut input as *mut i32).cast::<c_void>(),
            )
        };
        assert_eq!(out, 42);
    }
}
