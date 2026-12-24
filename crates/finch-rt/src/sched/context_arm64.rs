//! AArch64 cooperative context switch & native stack trampoline for macOS arm64
//! (`aarch64-apple-darwin`, Mach-O) and Linux arm64 (`aarch64-unknown-linux-gnu`, ELF).
//!
//! Saves and restores the full AArch64 AAPCS64 callee-saved register set across
//! cooperative call-boundary switches (`guide/src/green-threads.md`):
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

#[cfg(any(target_arch = "aarch64", miri, kani, feature = "kani-check"))]
use finch_abi::STACK_ALIGNMENT_BYTES;

#[cfg(any(target_arch = "aarch64", miri, kani))]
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
// KANI: proof_asm_task_trampoline_entry_and_brk_trap
pub type TaskEntryFn = unsafe extern "C" fn(*mut c_void) -> !;

/// Signature of a direct foreign thunk invoked on a native call stack.
// KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
pub type NativeThunkFn = unsafe extern "C" fn(*mut c_void) -> i32;

/// Initializes a `CpuContext` from raw aligned stack pointer and entry addresses.
///
/// Returns `Err(sp)` if `sp` is not 16-byte aligned (`STACK_ALIGNMENT_BYTES`).
#[cfg(any(target_arch = "aarch64", miri, kani, feature = "kani-check"))]
pub(crate) fn init_cpu_context_from_sp(
    sp: usize,
    entry: usize,
    arg: usize,
    trampoline: usize,
) -> Result<CpuContext, usize> {
    if !sp.is_multiple_of(STACK_ALIGNMENT_BYTES) {
        return Err(sp);
    }
    Ok(CpuContext {
        sp: sp as u64,
        x19: entry as u64,
        x20: arg as u64,
        x29: 0,
        x30: trampoline as u64,
        ..CpuContext::default()
    })
}

#[cfg(any(target_arch = "aarch64", miri, kani))]
impl CpuContext {
    /// Initializes a fresh context ready to launch `entry(arg)` on `stack`.
    ///
    /// On the first `context_switch` into this context, execution jumps to
    /// `_finch_task_trampoline` with `sp` 16-byte aligned, `x29 == 0`,
    /// `x19 == entry`, and `x20 == arg`.
    pub fn init_for_task(stack: &GuardedStack, entry: TaskEntryFn, arg: *mut c_void) -> Self {
        let sp = stack.initial_sp().addr();
        let Ok(ctx) = init_cpu_context_from_sp(
            sp,
            entry as usize,
            arg.addr(),
            finch_task_trampoline as *const () as usize,
        ) else {
            eprintln!("finch runtime fatal: initial task sp {sp:#x} is not 16-byte aligned");
            std::process::abort();
        };
        ctx
    }
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    target_arch = "aarch64",
    not(miri),
    not(kani)
))]
macro_rules! arm64_context_asm {
    (
        switch = $switch:literal,
        trampoline = $trampoline:literal,
        call = $call:literal,
        switch_type = $switch_type:literal,
        switch_size = $switch_size:literal,
        trampoline_type = $trampoline_type:literal,
        trampoline_size = $trampoline_size:literal,
        call_type = $call_type:literal,
        call_size = $call_size:literal,
        trailer = $trailer:literal $(,)?
    ) => {
        core::arch::global_asm!(
            ".text",
            concat!(".globl ", $switch),
            $switch_type,
            ".p2align 2",
            concat!($switch, ":"),
            // x0 = from (*mut CpuContext), x1 = to (*const CpuContext)
            "mov x2, sp",
            "str x2, [x0, #{sp}]",
            "stp x19, x20, [x0, #{x19}]",
            "stp x21, x22, [x0, #{x21}]",
            "stp x23, x24, [x0, #{x23}]",
            "stp x25, x26, [x0, #{x25}]",
            "stp x27, x28, [x0, #{x27}]",
            "stp x29, x30, [x0, #{x29}]",
            "stp d8,  d9,  [x0, #{d8}]",
            "stp d10, d11, [x0, #{d10}]",
            "stp d12, d13, [x0, #{d12}]",
            "stp d14, d15, [x0, #{d14}]",
            // Restore target context
            "ldr x2, [x1, #{sp}]",
            "mov sp, x2",
            "ldp x19, x20, [x1, #{x19}]",
            "ldp x21, x22, [x1, #{x21}]",
            "ldp x23, x24, [x1, #{x23}]",
            "ldp x25, x26, [x1, #{x25}]",
            "ldp x27, x28, [x1, #{x27}]",
            "ldp x29, x30, [x1, #{x29}]",
            "ldp d8,  d9,  [x1, #{d8}]",
            "ldp d10, d11, [x1, #{d10}]",
            "ldp d12, d13, [x1, #{d12}]",
            "ldp d14, d15, [x1, #{d14}]",
            "ret",
            $switch_size,
            "",
            concat!(".globl ", $trampoline),
            $trampoline_type,
            ".p2align 2",
            concat!($trampoline, ":"),
            // Entered via `ret` from `finch_context_switch`:
            //   sp  = 16-byte aligned top of guarded task stack
            //   x19 = TaskEntryFn (`extern "C" fn(*mut c_void) -> !`)
            //   x20 = arg (`*mut c_void`)
            //   x29 = 0 (root frame sentinel)
            "mov x0, x20",
            "blr x19",
            // Safety trap: TaskEntryFn is diverging (`-> !`) and must never return.
            "brk #1",
            $trampoline_size,
            "",
            concat!(".globl ", $call),
            $call_type,
            ".p2align 2",
            concat!($call, ":"),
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
            $call_size,
            $trailer,
            sp = const offset_of!(CpuContext, sp),
            x19 = const offset_of!(CpuContext, x19),
            x21 = const offset_of!(CpuContext, x21),
            x23 = const offset_of!(CpuContext, x23),
            x25 = const offset_of!(CpuContext, x25),
            x27 = const offset_of!(CpuContext, x27),
            x29 = const offset_of!(CpuContext, x29),
            d8 = const offset_of!(CpuContext, d8),
            d10 = const offset_of!(CpuContext, d10),
            d12 = const offset_of!(CpuContext, d12),
            d14 = const offset_of!(CpuContext, d14),
        );
    };
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", not(miri), not(kani)))]
arm64_context_asm!(
    switch = "_finch_context_switch",
    trampoline = "_finch_task_trampoline",
    call = "_finch_call_on_stack",
    switch_type = "",
    switch_size = "",
    trampoline_type = "",
    trampoline_size = "",
    call_type = "",
    call_size = "",
    trailer = "",
);

#[cfg(all(target_os = "linux", target_arch = "aarch64", not(miri), not(kani)))]
arm64_context_asm!(
    switch = "finch_context_switch",
    trampoline = "finch_task_trampoline",
    call = "finch_call_on_stack",
    switch_type = ".type finch_context_switch, %function",
    switch_size = ".size finch_context_switch, . - finch_context_switch",
    trampoline_type = ".type finch_task_trampoline, %function",
    trampoline_size = ".size finch_task_trampoline, . - finch_task_trampoline",
    call_type = ".type finch_call_on_stack, %function",
    call_size = ".size finch_call_on_stack, . - finch_call_on_stack",
    trailer = ".section .note.GNU-stack,\"\",%progbits",
);

// SAFETY: Assembly symbols `finch_context_switch`, `finch_task_trampoline`, and
// `finch_call_on_stack` (prefixed with `_` on macOS Mach-O, unprefixed on Linux ELF)
// are defined immediately above in `global_asm!` with matching AArch64 C ABI signatures.
// KANI: proof_asm_context_switch_roundtrip_and_aapcs64_preservation
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    target_arch = "aarch64",
    not(miri),
    not(kani)
))]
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
    pub(crate) fn finch_task_trampoline();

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

/// Miri/Kani stubs for AArch64 assembly primitives so `finch-rt` compiles and runs
/// host-thread / symbolic verification cleanly under `cargo +nightly miri` and `cargo kani`.
#[cfg(any(miri, kani))]
pub(crate) fn finch_task_trampoline() {}

/// Miri/Kani stub for `finch_context_switch` (inline/global assembly is verified via `asm_verify_arm64`).
///
/// # Safety
/// Must never be invoked under Miri/Kani; aborts immediately if called.
// KANI: proof_asm_context_switch_roundtrip_and_aapcs64_preservation
#[cfg(any(miri, kani))]
pub unsafe fn finch_context_switch(_from: *mut CpuContext, _to: *const CpuContext) {
    std::process::abort();
}

/// Miri/Kani stub for `finch_call_on_stack`: invokes `thunk(arg)` directly on the host stack
/// without switching stack pointers.
///
/// # Safety
/// Caller guarantees `thunk` and `arg` satisfy the `NativeThunkFn` C ABI contract.
// KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
#[cfg(any(miri, kani))]
pub unsafe fn finch_call_on_stack(
    _native_stack_top: *mut u8,
    thunk: NativeThunkFn,
    arg: *mut c_void,
) -> i32 {
    // SAFETY: Caller upholds the `NativeThunkFn` contract.
    // KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
    unsafe { thunk(arg) }
}

/// Safe-ish Rust wrapper around `_finch_context_switch`.
///
/// # Safety
/// - `from` must be valid for writes and not aliased by another thread.
/// - `to` must point to an initialized `CpuContext` owning an inactive live stack.
/// - Caller must not hold any scheduler mutexes or active exclusive borrows across the switch.
// KANI: proof_asm_context_switch_roundtrip_and_aapcs64_preservation
#[inline]
#[cfg(any(target_arch = "aarch64", miri, kani))]
pub unsafe fn context_switch(from: *mut CpuContext, to: *const CpuContext) {
    // SAFETY: Caller upholds all `finch_context_switch` preconditions.
    // KANI: proof_asm_context_switch_roundtrip_and_aapcs64_preservation
    unsafe { finch_context_switch(from, to) };
}

/// Executes `thunk(arg)` on the supplied dedicated native `GuardedStack`.
///
/// # Safety
/// - `native_stack` must not be concurrently used by any other thread or nested call.
/// - `thunk` must uphold the `extern "C"` ABI and never unwind.
// KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
#[inline]
#[cfg(any(target_arch = "aarch64", miri, kani))]
pub unsafe fn call_on_native_stack(
    native_stack: &GuardedStack,
    thunk: NativeThunkFn,
    arg: *mut c_void,
) -> i32 {
    #[cfg(finch_sanitize = "address")]
    // SAFETY: The caller lends a live stack and non-unwinding thunk to this call.
    // KANI: proof_guarded_segment_handoff
    unsafe {
        crate::sched::asan::call(native_stack, thunk, arg, finch_call_on_stack)
    }
    #[cfg(not(finch_sanitize = "address"))]
    {
        let sp = native_stack.initial_sp();
        // SAFETY: `sp` is the 16-byte aligned top of an owned writable `GuardedStack`
        // and caller guarantees exclusive access and no unwinding from `thunk`.
        // KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
        unsafe { finch_call_on_stack(sp, thunk, arg) }
    }
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    target_arch = "aarch64",
    not(miri)
))]
#[cfg(test)]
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

    struct ClobberFixture {
        sched_ctx: UnsafeCell<CpuContext>,
        task_ctx: UnsafeCell<CpuContext>,
        child_ran: bool,
    }

    /// Child task that overwrites ALL 18 callee-saved data registers (`x19..=x28`,
    /// `d8..=d15`) with inverted poison bit patterns before switching back to the
    /// parent context!
    unsafe extern "C" fn clobber_all_callee_saved_child(arg: *mut c_void) -> ! {
        let fixture = arg.cast::<ClobberFixture>();
        // SAFETY: `fixture` is live on the scheduler stack; clobbering callee-saved
        // registers inside a diverging task entry before switching back tests that
        // `_finch_context_switch` fully saves & restores every single register.
        unsafe {
            (*fixture).child_ran = true;
            let from = (*fixture).task_ctx.get();
            let to = (*fixture).sched_ctx.get();
            // Load inverted poison patterns into x19..=x28 and d8..=d15, then call
            // `_finch_context_switch(from, to)` without letting the compiler save them.
            core::arch::asm!(
                "movz x19, #0xDEAD",
                "movk x19, #0xBEEF, lsl #16",
                "movz x20, #0xCAFE",
                "movk x20, #0xBABE, lsl #16",
                "movz x21, #0x1111",
                "movk x21, #0x2222, lsl #16",
                "movz x22, #0x3333",
                "movk x22, #0x4444, lsl #16",
                "movz x23, #0x5555",
                "movk x23, #0x6666, lsl #16",
                "movz x24, #0x7777",
                "movk x24, #0x8888, lsl #16",
                "movz x25, #0x9999",
                "movk x25, #0xAAAA, lsl #16",
                "movz x26, #0xBBBB",
                "movk x26, #0xCCCC, lsl #16",
                "movz x27, #0xDDDD",
                "movk x27, #0xEEEE, lsl #16",
                "movz x28, #0xF0F0",
                "movk x28, #0x0F0F, lsl #16",
                "fmov d8, x19",
                "fmov d9, x20",
                "fmov d10, x21",
                "fmov d11, x22",
                "fmov d12, x23",
                "fmov d13, x24",
                "fmov d14, x25",
                "fmov d15, x26",
                // Bind both pointers before the clobbers. With generic inputs,
                // moving `from` into x0 can overwrite a `to` held in x0.
                "bl {ctx_switch}",
                in("x0") from,
                in("x1") to,
                ctx_switch = sym finch_context_switch,
                options(noreturn),
            );
        }
    }

    #[test]
    fn context_switch_preserves_all_callee_saved_gp_and_simd_registers_under_clobber() {
        let stack = GuardedStack::allocate_default().expect("allocate stack");
        let mut fixture = ClobberFixture {
            sched_ctx: UnsafeCell::new(CpuContext::default()),
            task_ctx: UnsafeCell::new(CpuContext::default()),
            child_ran: false,
        };
        let fixture_ptr = (&mut fixture as *mut ClobberFixture).cast::<c_void>();
        *fixture.task_ctx.get_mut() =
            CpuContext::init_for_task(&stack, clobber_all_callee_saved_child, fixture_ptr);

        let canaries_gp: [u64; 10] = [
            0x0123_4567_89AB_CDEF,
            0x1122_3344_5566_7788,
            0x2233_4455_6677_8899,
            0x3344_5566_7788_99AA,
            0x4455_6677_8899_AABB,
            0x5566_7788_99AA_BBCC,
            0x6677_8899_AABB_CCDD,
            0x7788_99AA_BBCC_DDEE,
            0x8899_AABB_CCDD_EEFF,
            0x99AA_BBCC_DDEE_FF00,
        ];
        let canaries_fp: [u64; 8] = [
            0x3FF0_0000_0000_0001,
            0x4000_0000_0000_0002,
            0x4008_0000_0000_0003,
            0x4010_0000_0000_0004,
            0x4014_0000_0000_0005,
            0x4018_0000_0000_0006,
            0x401C_0000_0000_0007,
            0x4020_0000_0000_0008,
        ];
        let mut observed_gp = [0u64; 10];
        let mut observed_fp = [0u64; 8];

        let from = fixture.sched_ctx.get();
        let to = fixture.task_ctx.get();
        // SAFETY: We explicitly save and restore `x19..=x28` and `d8..=d15` on the stack
        // around the inline assembly block so the surrounding Rust function's ABI is intact,
        // while testing that `_finch_context_switch` preserves all 18 registers + fp/lr
        // across the child's full poison clobber!
        unsafe {
            core::arch::asm!(
                // Save Rust caller's callee-saved registers + pointers on stack.
                "stp x19, x20, [sp, #-160]!",
                "stp x21, x22, [sp, #16]",
                "stp x23, x24, [sp, #32]",
                "stp x25, x26, [sp, #48]",
                "stp x27, x28, [sp, #64]",
                "stp d8,  d9,  [sp, #80]",
                "stp d10, d11, [sp, #96]",
                "stp d12, d13, [sp, #112]",
                "stp d14, d15, [sp, #128]",
                "stp x4,  x5,  [sp, #144]",
                // Load all 10 GP canaries (`x19..=x28`) and 8 SIMD canaries (`d8..=d15`).
                "ldp x19, x20, [x2, #0]",
                "ldp x21, x22, [x2, #16]",
                "ldp x23, x24, [x2, #32]",
                "ldp x25, x26, [x2, #48]",
                "ldp x27, x28, [x2, #64]",
                "ldp d8,  d9,  [x3, #0]",
                "ldp d10, d11, [x3, #16]",
                "ldp d12, d13, [x3, #32]",
                "ldp d14, d15, [x3, #48]",
                // Switch to child (which clobbers x19..=x28 and d8..=d15) and switch back.
                "bl {ctx_switch}",
                // Reload output buffer pointers and store observed x19..=x28 & d8..=d15.
                "ldp x4,  x5,  [sp, #144]",
                "stp x19, x20, [x4, #0]",
                "stp x21, x22, [x4, #16]",
                "stp x23, x24, [x4, #32]",
                "stp x25, x26, [x4, #48]",
                "stp x27, x28, [x4, #64]",
                "stp d8,  d9,  [x5, #0]",
                "stp d10, d11, [x5, #16]",
                "stp d12, d13, [x5, #32]",
                "stp d14, d15, [x5, #48]",
                // Restore Rust caller's original callee-saved registers.
                "ldp d14, d15, [sp, #128]",
                "ldp d12, d13, [sp, #112]",
                "ldp d10, d11, [sp, #96]",
                "ldp d8,  d9,  [sp, #80]",
                "ldp x27, x28, [sp, #64]",
                "ldp x25, x26, [sp, #48]",
                "ldp x23, x24, [sp, #32]",
                "ldp x21, x22, [sp, #16]",
                "ldp x19, x20, [sp], #160",
                in("x0") from,
                in("x1") to,
                in("x2") canaries_gp.as_ptr(),
                in("x3") canaries_fp.as_ptr(),
                in("x4") observed_gp.as_mut_ptr(),
                in("x5") observed_fp.as_mut_ptr(),
                ctx_switch = sym finch_context_switch,
                clobber_abi("C"),
            );
        }

        assert!(fixture.child_ran);
        assert_eq!(
            observed_gp, canaries_gp,
            "x19..=x28 must survive context switch bit-for-bit"
        );
        assert_eq!(
            observed_fp, canaries_fp,
            "d8..=d15 must survive context switch bit-for-bit"
        );
    }

    unsafe extern "C" fn clobber_caller_saved_thunk(arg: *mut c_void) -> i32 {
        let mut sp_val: usize;
        // SAFETY: Read `sp` and clobber caller-saved scratch registers before returning.
        unsafe {
            core::arch::asm!(
                "mov {sp_out}, sp",
                "mov x9, #0x1234",
                "mov x10, #0x5678",
                "mov x11, #0x9ABC",
                "mov x12, #0xDEF0",
                sp_out = out(reg) sp_val,
                out("x9") _,
                out("x10") _,
                out("x11") _,
                out("x12") _,
            );
        }
        assert_eq!(
            sp_val % 16,
            0,
            "finch_call_on_stack must enforce 16-byte SP alignment"
        );
        // SAFETY: Caller passes valid `*mut i32`.
        let v = unsafe { *arg.cast::<i32>() };
        v.wrapping_mul(3).wrapping_add(5)
    }

    #[test]
    fn call_on_stack_aligns_unaligned_top_and_survives_caller_saved_clobber() {
        let native_stack = GuardedStack::allocate_native_call_stack().expect("native stack");
        // Intentionally pass an unaligned top (`initial_sp - 7`) to test `and x0, x0, #-16`.
        // SAFETY: `initial_sp - 7` lies well inside the writable native stack.
        let unaligned_top = unsafe { native_stack.initial_sp().sub(7) };
        assert_ne!(unaligned_top.addr() % 16, 0);

        let mut input = 11i32;
        // SAFETY: `unaligned_top` points inside an exclusively owned writable `GuardedStack`.
        let res = unsafe {
            finch_call_on_stack(
                unaligned_top,
                clobber_caller_saved_thunk,
                (&mut input as *mut i32).cast::<c_void>(),
            )
        };
        assert_eq!(res, 38);
    }
}
