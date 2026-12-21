//! Cooperative System V x64 switches at ordinary call boundaries on Linux.
//!
//! An existing task resumes at the return instruction, with its original
//! return address still on its own stack. A new task jumps to a trampoline
//! with an aligned, empty stack. Capture the callee-saved floating point
//! controls too, since the next turn may run on a different OS thread.

use finch_abi::STACK_ALIGNMENT_BYTES;

#[repr(C, align(16))]
#[derive(Debug, Default, Clone, Copy)]
pub struct CpuContext {
    pub(crate) rsp: u64,
    pub(crate) rbx: u64,
    pub(crate) rbp: u64,
    pub(crate) r12: u64,
    pub(crate) r13: u64,
    pub(crate) r14: u64,
    pub(crate) r15: u64,
    pub(crate) rip: u64,
    pub(crate) mxcsr: u32,
    pub(crate) control: u16,
    reserved: [u8; 10],
}

const _: () = {
    assert!(STACK_ALIGNMENT_BYTES == 16);
    assert!(core::mem::size_of::<CpuContext>() == 80);
    assert!(core::mem::align_of::<CpuContext>() == 16);
};

pub(crate) fn initial_context(
    stack: usize,
    entry: usize,
    arg: usize,
    trampoline: usize,
) -> Result<CpuContext, usize> {
    if !stack.is_multiple_of(STACK_ALIGNMENT_BYTES) {
        return Err(stack);
    }
    Ok(CpuContext {
        rsp: stack as u64,
        r12: entry as u64,
        r13: arg as u64,
        rip: trampoline as u64,
        // Standard initial x87 and SSE controls. No unmasked exceptions.
        mxcsr: 0x1f80,
        control: 0x037f,
        ..CpuContext::default()
    })
}

#[cfg(target_arch = "x86_64")]
pub use platform::*;

#[cfg(target_arch = "x86_64")]
mod platform {
    use super::{CpuContext, initial_context};
    use crate::sched::stack::GuardedStack;
    use core::ffi::c_void;

    /// Executes the task and switches back to the scheduler. Must never unwind.
    // KANI: proof_x64_task_entry_and_return_trap
    pub type TaskEntryFn = unsafe extern "C" fn(*mut c_void) -> !;
    /// Synchronous native call. Must return normally on the same OS thread.
    // KANI: proof_x64_call_on_stack_frame_and_reply
    pub type NativeThunkFn = unsafe extern "C" fn(*mut c_void) -> i32;

    impl CpuContext {
        pub fn init_for_task(stack: &GuardedStack, entry: TaskEntryFn, arg: *mut c_void) -> Self {
            let top = stack.initial_sp().addr();
            let Ok(ctx) = initial_context(
                top,
                entry as usize,
                arg.addr(),
                finch_task_trampoline as *const () as usize,
            ) else {
                eprintln!("finch runtime fatal: initial task sp {top:#x} is not 16-byte aligned");
                std::process::abort();
            };
            ctx
        }
    }

    // The interrupted stack owns both its return address and the red zone.
    // Use only caller-saved registers as scratch. Offsets are provided by
    // the actual Rust type, never a second manually encoded layout.
    #[cfg(not(any(miri, kani)))]
    core::arch::global_asm!(
        r#"
        .text
        .p2align 4
        .globl finch_context_switch
        .type finch_context_switch, @function
    finch_context_switch:
        mov [rdi + {sp}], rsp
        mov [rdi + {bx}], rbx
        mov [rdi + {bp}], rbp
        mov [rdi + {r12}], r12
        mov [rdi + {r13}], r13
        mov [rdi + {r14}], r14
        mov [rdi + {r15}], r15
        lea rax, [rip + .Lfinch_resume]
        mov [rdi + {ip}], rax
        stmxcsr [rdi + {mxcsr}]
        fnstcw [rdi + {control}]
        fnclex
        fldcw [rsi + {control}]
        ldmxcsr [rsi + {mxcsr}]
        mov rbx, [rsi + {bx}]
        mov rbp, [rsi + {bp}]
        mov r12, [rsi + {r12}]
        mov r13, [rsi + {r13}]
        mov r14, [rsi + {r14}]
        mov r15, [rsi + {r15}]
        mov rsp, [rsi + {sp}]
        jmp qword ptr [rsi + {ip}]
    .Lfinch_resume:
        endbr64
        ret
        .size finch_context_switch, .-finch_context_switch

        .p2align 4
        .globl finch_task_trampoline
        .type finch_task_trampoline, @function
    finch_task_trampoline:
        endbr64
        mov rdi, r13
        call r12
        ud2
        .size finch_task_trampoline, .-finch_task_trampoline

        .p2align 4
        .globl finch_call_on_stack
        .type finch_call_on_stack, @function
    finch_call_on_stack:
        push rbp
        mov rbp, rsp
        mov rsp, rdi
        and rsp, -16
        mov rdi, rdx
        call rsi
        mov rsp, rbp
        pop rbp
        ret
        .size finch_call_on_stack, .-finch_call_on_stack
        "#,
        sp = const core::mem::offset_of!(CpuContext, rsp),
        bx = const core::mem::offset_of!(CpuContext, rbx),
        bp = const core::mem::offset_of!(CpuContext, rbp),
        r12 = const core::mem::offset_of!(CpuContext, r12),
        r13 = const core::mem::offset_of!(CpuContext, r13),
        r14 = const core::mem::offset_of!(CpuContext, r14),
        r15 = const core::mem::offset_of!(CpuContext, r15),
        ip = const core::mem::offset_of!(CpuContext, rip),
        mxcsr = const core::mem::offset_of!(CpuContext, mxcsr),
        control = const core::mem::offset_of!(CpuContext, control),
    );

    // SAFETY: These are the three SysV routines defined immediately above.
    // Each Rust declaration uses the same pointer, argument and result slots.
    // KANI: proof_x64_context_switch_roundtrip
    #[cfg(not(any(miri, kani)))]
    unsafe extern "C" {
        fn finch_task_trampoline();
        fn finch_context_switch(from: *mut CpuContext, to: *const CpuContext);
        fn finch_call_on_stack(top: *mut u8, thunk: NativeThunkFn, arg: *mut c_void) -> i32;
    }

    #[cfg(any(miri, kani))]
    extern "C" fn finch_task_trampoline() {
        std::process::abort()
    }

    /// # Safety
    /// The current worker owns `from` exclusively. The saved context in `to`
    /// has a live, inactive stack. Neither rustc borrows nor scheduler locks
    /// may alias state transferred across the switch.
    // KANI: proof_x64_context_switch_roundtrip
    #[inline]
    pub unsafe fn context_switch(from: *mut CpuContext, to: *const CpuContext) {
        #[cfg(not(any(miri, kani)))]
        // SAFETY: The caller guarantees exclusive contexts and live stacks.
        // KANI: proof_x64_context_switch_roundtrip
        unsafe {
            finch_context_switch(from, to)
        }
        #[cfg(any(miri, kani))]
        {
            let _ = (from, to);
            std::process::abort()
        }
    }

    /// # Safety
    /// The stack must be unused and live until return. The caller provides
    /// a valid argument to a non-unwinding C ABI thunk.
    // KANI: proof_x64_call_on_stack_frame_and_reply
    #[inline]
    pub unsafe fn call_on_native_stack(
        stack: &GuardedStack,
        thunk: NativeThunkFn,
        arg: *mut c_void,
    ) -> i32 {
        #[cfg(finch_sanitize = "address")]
        // SAFETY: The caller lends a live stack and non-unwinding thunk to this call.
        // KANI: proof_guarded_segment_handoff
        unsafe {
            crate::sched::asan::call(stack, thunk, arg, finch_call_on_stack)
        }
        #[cfg(not(any(miri, kani, finch_sanitize = "address")))]
        // SAFETY: Owned guarded storage is aligned, with room for the call
        // and the red zone. The caller upholds the callback's ABI contract.
        // KANI: proof_x64_call_on_stack_frame_and_reply
        unsafe {
            finch_call_on_stack(stack.initial_sp(), thunk, arg)
        }
        #[cfg(any(miri, kani))]
        {
            let _ = stack;
            // SAFETY: Under the interpreters call directly on the host stack.
            // KANI: proof_x64_call_on_stack_frame_and_reply
            unsafe { thunk(arg) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_uses_an_aligned_empty_stack_and_argument_registers() {
        let cpu = initial_context(0x8000, 0x1230, 0xabcd, 0xbeef).unwrap();
        assert_eq!(
            (cpu.rsp, cpu.r12, cpu.r13, cpu.rip),
            (0x8000, 0x1230, 0xabcd, 0xbeef)
        );
        assert_eq!((cpu.mxcsr, cpu.control), (0x1f80, 0x037f));
        for offset in 1..16 {
            assert!(initial_context(0x8000 + offset, 1, 2, 3).is_err());
        }
    }

    #[cfg(all(target_arch = "x86_64", not(any(miri, kani))))]
    mod native {
        use super::*;
        use crate::sched::GuardedStack;
        use core::cell::UnsafeCell;
        use core::ffi::c_void;
        use core::mem::offset_of;

        // Use an assembly entry to clobber *every* saved register, including
        // rbp and rbx which cannot both be expressed as Rust asm operands.
        #[derive(Default)]
        #[repr(C)]
        struct Frames {
            caller: CpuContext,
            child: CpuContext,
            entry_sp: usize,
            restored: [u64; 6],
            mxcsr: u32,
            control: u16,
        }

        #[repr(C)]
        struct Callback {
            entry_sp: usize,
            reply: i32,
        }

        core::arch::global_asm!(
            r#"
            .text
            .p2align 4
            .globl finch_test_x64_turn
            .type finch_test_x64_turn, @function
        finch_test_x64_turn:
            endbr64
            mov [rdi + {entry_sp}], rsp
            stmxcsr [rdi + {mxcsr}]
            fnstcw [rdi + {control}]
            sub rsp, 24
            mov [rsp], rdi
            mov dword ptr [rsp + 8], 0x3f80
            mov word ptr [rsp + 12], 0x077f
            ldmxcsr [rsp + 8]
            fldcw [rsp + 12]
            mov rbx, 101
            mov rbp, 102
            mov r12, 103
            mov r13, 104
            mov r14, 105
            mov r15, 106
            mov rsi, rdi
            add rdi, {child}
            call finch_context_switch
            mov rsi, [rsp]
            mov [rsi + {restored}], rbx
            mov [rsi + {restored} + 8], rbp
            mov [rsi + {restored} + 16], r12
            mov [rsi + {restored} + 24], r13
            mov [rsi + {restored} + 32], r14
            mov [rsi + {restored} + 40], r15
            stmxcsr [rsi + {mxcsr}]
            fnstcw [rsi + {control}]
            lea rdi, [rsi + {child}]
            call finch_context_switch
            ud2
            .size finch_test_x64_turn, .-finch_test_x64_turn

            .globl finch_test_x64_callback
            .type finch_test_x64_callback, @function
        finch_test_x64_callback:
            endbr64
            mov [rdi + {callback_sp}], rsp
            mov eax, [rdi + {reply}]
            mov [rsp - 128], eax
            mov eax, [rsp - 128]
            ret
            .size finch_test_x64_callback, .-finch_test_x64_callback
            "#,
            callback_sp = const offset_of!(Callback, entry_sp),
            reply = const offset_of!(Callback, reply),
            entry_sp = const offset_of!(Frames, entry_sp),
            child = const offset_of!(Frames, child),
            restored = const offset_of!(Frames, restored),
            mxcsr = const offset_of!(Frames, mxcsr),
            control = const offset_of!(Frames, control),
        );

        // SAFETY: Both test entries match the SysV pointer ABI and never
        // unwind. The raw stack gate matches the production declaration.
        unsafe extern "C" {
            fn finch_test_x64_turn(arg: *mut c_void) -> !;
            fn finch_test_x64_callback(arg: *mut c_void) -> i32;
            fn finch_call_on_stack(top: *mut u8, thunk: NativeThunkFn, arg: *mut c_void) -> i32;
        }

        fn floating_point_controls() -> (u32, u16) {
            let mut mxcsr = 0u32;
            let mut control = 0u16;
            // SAFETY: Each instruction writes the matching local's exact
            // width. Neither changes the floating-point environment.
            unsafe {
                core::arch::asm!(
                    "stmxcsr [{mxcsr}]",
                    "fnstcw [{control}]",
                    mxcsr = in(reg) &raw mut mxcsr,
                    control = in(reg) &raw mut control,
                    options(nostack, preserves_flags),
                );
            }
            // Ignore accrued SSE exception status bits. Only the controls
            // are callee-saved under the SysV ABI.
            (mxcsr & !0x3f, control)
        }

        #[test]
        fn sysv_saved_registers_and_control_words_survive_a_round_trip() {
            let stack = GuardedStack::allocate_default().unwrap();
            let frames = UnsafeCell::new(Frames::default());
            let state = frames.get();
            let caller_controls = floating_point_controls();
            // SAFETY: Only this thread runs either context. Both stacks,
            // contexts and the argument stay live across both handoffs.
            unsafe {
                (*state).child =
                    CpuContext::init_for_task(&stack, finch_test_x64_turn, state.cast());
                context_switch(&raw mut (*state).caller, &raw const (*state).child);
                assert_eq!(floating_point_controls(), caller_controls);
                assert_eq!(((*state).mxcsr, (*state).control), (0x1f80, 0x037f));
                assert_eq!((*state).entry_sp + 8, stack.initial_sp().addr());
                // Trampoline return slot, 24 local bytes, switch return slot.
                assert_eq!(
                    (*state).child.rsp as usize + 8 + 24 + 8,
                    stack.initial_sp().addr()
                );
                assert_eq!((*state).child.rsp & 15, 8);
                context_switch(&raw mut (*state).caller, &raw const (*state).child);
                assert_eq!(floating_point_controls(), caller_controls);
                assert_eq!((*state).restored, [101, 102, 103, 104, 105, 106]);
                assert_eq!((*state).mxcsr, 0x3f80);
                assert_eq!((*state).control, 0x077f);
            }
        }

        #[test]
        fn native_gate_aligns_every_incoming_stack_and_returns_the_signed_reply() {
            let stack = GuardedStack::allocate_native_call_stack().unwrap();
            for offset in 0..STACK_ALIGNMENT_BYTES {
                let top = stack.initial_sp().wrapping_sub(offset);
                let mut arg = Callback {
                    entry_sp: 0,
                    reply: i32::MIN + offset as i32,
                };
                // SAFETY: Each top is inside the same unused guarded stack,
                // with room for alignment, the return slot and red zone. The
                // callback uses the live argument only during this call.
                let result = unsafe {
                    finch_call_on_stack(top, finch_test_x64_callback, (&raw mut arg).cast())
                };
                assert_eq!(arg.entry_sp + 8, top.addr() & !(STACK_ALIGNMENT_BYTES - 1));
                assert!(stack.contains_sp(arg.entry_sp - 128));
                assert_eq!(result, arg.reply);
            }
        }

        #[test]
        fn native_callback_runs_on_distinct_storage_and_returns_to_caller() {
            unsafe extern "C" fn mark(arg: *mut c_void) -> i32 {
                let local = 42i32;
                // SAFETY: The test caller supplies a writable location for the address.
                unsafe { arg.cast::<usize>().write((&raw const local).addr()) };
                local
            }
            let stack = GuardedStack::allocate_native_call_stack().unwrap();
            let mut address = 0usize;
            // SAFETY: The stack is unused, and the local outlives the callback.
            let value = unsafe { call_on_native_stack(&stack, mark, (&raw mut address).cast()) };
            assert_eq!(value, 42);
            assert!(stack.contains_sp(address));
            assert!(!stack.contains_sp((&raw const address).addr()));
        }
    }
}
