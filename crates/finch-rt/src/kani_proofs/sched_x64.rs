//! System V x64 context and stack proofs. The executable byte slices come
//! from `sched::asm_verify_x64`. The ELF check ties those slices to the
//! assembled functions, including their lengths and resume addresses.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use core::mem::offset_of;

use crate::sched::asm_memory::{CheckedRegion, TwoRegionMemory};
use crate::sched::asm_verify_x64::{
    Cpu, Exit, R12, R13, RAX, RBP, RBX, RDI, RDX, RSI, RSP, Routine,
};
use crate::sched::context_x64::{CpuContext as X64, initial_context};

const FROM: u64 = 0x1000;
const TO: u64 = 0x2000;
const SWITCH: u64 = 0x3000;
const TRAMPOLINE: u64 = 0x4000;
const NATIVE: u64 = 0x5000;
const RESUME: u64 = SWITCH + 84;
const SAVED: [usize; 7] = [RSP, RBX, RBP, R12, R13, 14, 15];

/// Check the production initializer for every stack alignment, entry address
/// and argument. The native register-clobber test covers the assembly switch.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_x64_context_layout_and_bootstrap() {
    assert_eq!(core::mem::size_of::<X64>(), 80);
    assert_eq!(core::mem::align_of::<X64>(), 16);
    assert_eq!(offset_of!(X64, rsp), 0);
    assert_eq!(offset_of!(X64, rbx), 8);
    assert_eq!(offset_of!(X64, rbp), 16);
    assert_eq!(offset_of!(X64, r12), 24);
    assert_eq!(offset_of!(X64, r13), 32);
    assert_eq!(offset_of!(X64, r14), 40);
    assert_eq!(offset_of!(X64, r15), 48);
    assert_eq!(offset_of!(X64, rip), 56);
    assert_eq!(offset_of!(X64, mxcsr), 64);
    assert_eq!(offset_of!(X64, control), 68);
    let sp: usize = kani::any();
    let entry: usize = kani::any();
    let arg: usize = kani::any();
    let trampoline: usize = kani::any();
    match initial_context(sp, entry, arg, trampoline) {
        Err(bad) => {
            assert_eq!(sp, bad);
            assert_ne!(sp & 15, 0);
        }
        Ok(cpu) => {
            assert_eq!(sp & 15, 0);
            assert_eq!(cpu.rsp, sp as u64);
            assert_eq!(cpu.rip, trampoline as u64);
            assert_eq!(cpu.r12, entry as u64);
            assert_eq!(cpu.r13, arg as u64);
            assert_eq!(cpu.rbx | cpu.rbp | cpu.r14 | cpu.r15, 0);
            assert_eq!(cpu.control, 0x037f);
            assert_eq!(cpu.mxcsr, 0x1f80);
        }
    }
}
/// RSP at a System V call boundary includes the pushed return address.
/// Distinct concrete defaults also exercise the smoke run under Miri.
fn arbitrary_caller() -> Cpu {
    let mut cpu = Cpu::default();
    for i in 0..16 {
        cpu.gp[i] = kani::any::<u64>() ^ (i as u64 + 1);
    }
    cpu.gp[RSP] = (cpu.gp[RSP] & 0x0000_7fff_ffff_fff0) | 8;
    // Exclude reserved MXCSR bits and DAZ (optional on older processors).
    cpu.mxcsr = (kani::any::<u32>() & 0xffbf) ^ 0x1f80;
    cpu.control = kani::any::<u16>() ^ 0x037f;
    cpu.exceptions = kani::any::<u8>() ^ 0x3f;
    cpu
}

fn saved_state(cpu: &Cpu, rip: u64, padding: u16, last_word: u64) -> [u64; 10] {
    [
        cpu.gp[RSP],
        cpu.gp[RBX],
        cpu.gp[RBP],
        cpu.gp[R12],
        cpu.gp[R13],
        cpu.gp[14],
        cpu.gp[15],
        rip,
        u64::from(cpu.mxcsr) | (u64::from(cpu.control) << 32) | (u64::from(padding) << 48),
        last_word,
    ]
}

fn assert_saved_registers(cpu: &Cpu, expected: &Cpu) {
    for r in SAVED {
        assert_eq!(cpu.gp[r], expected.gp[r]);
    }
    assert_eq!(cpu.mxcsr, expected.mxcsr);
    assert_eq!(cpu.control, expected.control);
    assert_eq!(cpu.exceptions, 0);
}

/// Switch A -> B -> A. Only the save area of the outgoing context may
/// change. The incoming context and the task's stack are read-only.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_x64_context_switch_roundtrip() {
    let mut mem = TwoRegionMemory::<10, 10> {
        a: CheckedRegion::new(FROM, true),
        b: CheckedRegion::new(TO, false),
    };
    let a = arbitrary_caller();
    let b = arbitrary_caller();
    let target: u64 = kani::any();
    let padding: u16 = kani::any();
    let canary: u64 = kani::any();
    mem.a.words[8] = u64::from(padding) << 48;
    mem.a.words[9] = canary;
    mem.b.words = saved_state(&b, target, 0xfeed, 0xcafe);

    let mut cpu = a;
    cpu.gp[RDI] = FROM;
    cpu.gp[RSI] = TO;
    assert_eq!(
        cpu.run(Routine::Switch, SWITCH, 0, &mut mem),
        Ok(Exit::Jump(target))
    );
    assert_saved_registers(&cpu, &b);
    assert_eq!(mem.a.words, saved_state(&a, RESUME, padding, canary));
    assert_eq!(
        mem.a.written,
        [true, true, true, true, true, true, true, true, true, false]
    );

    mem.a.writable = false;
    mem.b.writable = true;
    cpu.gp[RDI] = TO;
    cpu.gp[RSI] = FROM;
    assert_eq!(
        cpu.run(Routine::Switch, SWITCH, 0, &mut mem),
        Ok(Exit::Jump(RESUME))
    );
    assert_saved_registers(&cpu, &a);
    assert_eq!(mem.b.words, saved_state(&b, RESUME, 0xfeed, 0xcafe));

    // The saved RIP lands on endbr64; ret consumes exactly the original word.
    let mut stack = CheckedRegion::<1>::new(a.gp[RSP], false);
    let return_pc: u64 = kani::any();
    stack.words[0] = return_pc;
    assert_eq!(
        cpu.run(
            Routine::Switch,
            SWITCH,
            (RESUME - SWITCH) as usize,
            &mut stack
        ),
        Ok(Exit::Return(return_pc))
    );
    assert_eq!(cpu.gp[RSP], a.gp[RSP] + 8);
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_x64_context_switch_self_alias() {
    let mut mem = CheckedRegion::<10>::new(FROM, true);
    let original = arbitrary_caller();
    let mut cpu = original;
    cpu.gp[RDI] = FROM;
    cpu.gp[RSI] = FROM;
    assert_eq!(
        cpu.run(Routine::Switch, SWITCH, 0, &mut mem),
        Ok(Exit::Jump(RESUME))
    );
    assert_saved_registers(&cpu, &original);
    assert_eq!(mem.words, saved_state(&original, RESUME, 0, 0));
}

/// Follow the production task initializer all the way through the first
/// switch and the trampoline call. A returning entry must hit `ud2`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_x64_task_entry_and_return_trap() {
    let entry: usize = kani::any();
    let arg: usize = kani::any();
    const TOP: u64 = 0x8000;
    let context = initial_context(TOP as usize, entry, arg, TRAMPOLINE as usize);
    assert!(context.is_ok());
    let ctx = context.unwrap_or_default();
    let mut mem = TwoRegionMemory::<10, 10> {
        a: CheckedRegion::new(FROM, true),
        b: CheckedRegion::new(TO, false),
    };
    mem.b.words = [
        ctx.rsp,
        ctx.rbx,
        ctx.rbp,
        ctx.r12,
        ctx.r13,
        ctx.r14,
        ctx.r15,
        ctx.rip,
        u64::from(ctx.mxcsr) | (u64::from(ctx.control) << 32),
        0,
    ];
    let mut cpu = arbitrary_caller();
    cpu.gp[RDI] = FROM;
    cpu.gp[RSI] = TO;
    assert_eq!(
        cpu.run(Routine::Switch, SWITCH, 0, &mut mem),
        Ok(Exit::Jump(TRAMPOLINE))
    );
    assert_eq!(cpu.gp[RSP], TOP);
    assert_eq!(cpu.mxcsr, 0x1f80);
    assert_eq!(cpu.control, 0x037f);
    let mut stack = CheckedRegion::<1>::new(TOP - 8, true);
    assert_eq!(
        cpu.run(Routine::Trampoline, TRAMPOLINE, 0, &mut stack),
        Ok(Exit::Call(entry as u64))
    );
    assert_eq!(cpu.gp[RSP], TOP - 8);
    assert_eq!(cpu.gp[RDI], arg as u64);
    assert_eq!(cpu.pop(&stack), Ok(TRAMPOLINE + 10));
    assert_eq!(
        cpu.run(Routine::Trampoline, TRAMPOLINE, 10, &mut stack),
        Ok(Exit::Trap)
    );
}

/// Any low four bits of the incoming stack top are rounded down before
/// calling the thunk. Retain the saved frame, not a caller-saved register,
/// across an arbitrary C-ABI reply.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_x64_call_on_stack_frame_and_reply() {
    const FRAME: u64 = 0x8000;
    const TOP: u64 = 0x9000;
    let mut mem = TwoRegionMemory::<2, 1> {
        a: CheckedRegion::new(FRAME, true),
        b: CheckedRegion::new(TOP - 8, true),
    };
    let pc: u64 = kani::any();
    mem.a.words[1] = pc;
    let mut cpu = arbitrary_caller();
    cpu.gp[RSP] = FRAME + 8;
    cpu.gp[RDI] = TOP + (kani::any::<u64>() & 15);
    let caller = cpu;
    assert_eq!(
        cpu.run(Routine::Native, NATIVE, 0, &mut mem),
        Ok(Exit::Call(caller.gp[RSI]))
    );
    assert_eq!(cpu.gp[RDI], caller.gp[RDX]);
    assert_eq!(cpu.gp[RSP], TOP - 8);
    assert_eq!(cpu.gp[RBP], FRAME);
    assert_eq!(mem.a.words, [caller.gp[RBP], pc]);
    assert_eq!(mem.a.written, [true, false]);
    assert_eq!(cpu.pop(&mem), Ok(NATIVE + 16));

    for r in [RAX, 1, RDX, RSI, RDI, 8, 9, 10, 11] {
        cpu.gp[r] = kani::any();
    }
    let reply = cpu.gp[RAX];
    assert_eq!(
        cpu.run(Routine::Native, NATIVE, 16, &mut mem),
        Ok(Exit::Return(pc))
    );
    assert_eq!(cpu.gp[RSP], FRAME + 16);
    assert_eq!(cpu.gp[RAX], reply);
    for r in [RBX, RBP, R12, R13, 14, 15] {
        assert_eq!(cpu.gp[r], caller.gp[r]);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_x64_context_layout_and_bootstrap();
    proof_x64_context_switch_roundtrip();
    proof_x64_context_switch_self_alias();
    proof_x64_task_entry_and_return_trap();
    proof_x64_call_on_stack_frame_and_reply();
}
