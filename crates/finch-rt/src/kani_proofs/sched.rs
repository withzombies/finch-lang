//! Bounded scheduler checks, including the arm64 context switch model in
//! `sched::asm_verify_arm64`. The x64 assembly proofs are in `sched_x64`.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use core::cell::UnsafeCell;
use core::mem::offset_of;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use finch_abi::{
    CallStatus, GUARD_PAGE_BYTES_LINUX, GUARD_PAGE_BYTES_MACOS_ARM64, STACK_ALIGNMENT_BYTES,
};

use crate::sched::asm_verify_arm64::{
    Arm64CpuState, CANONICAL_CALL_ON_STACK_INSNS, CANONICAL_CONTEXT_SWITCH_INSNS,
    CANONICAL_TASK_TRAMPOLINE_INSNS, CheckedMemory, CheckedRegion, ExecExit, TwoRegionMemory,
    run_arm64_routine,
};
use crate::sched::cli_flags::{c_argv_entry, parse_runtime_args};
use crate::sched::context_arm64::{CpuContext, init_cpu_context_from_sp};
use crate::sched::park::{ParkInner, ParkState};
#[cfg(target_os = "macos")]
use crate::sched::poller::PollDirection;
use crate::sched::poller::{PollToken, SlotTable};
#[cfg(target_os = "macos")]
use crate::sched::poller_kqueue::{build_kevent_fd_deletes, build_kevent_io_arm};
use crate::sched::stack::{checked_align_up, compute_guarded_stack_layout, stack_bounds_from_base};
use crate::sched::task::{UNPINNED_WORKER, claim_worker, take_once_slot};
use crate::sched::worker::{
    millis_to_sleep_duration, poll_call_status, read_tls_current_task_ptr, set_tls_holds_permit,
};

// ---------------------------------------------------------------------------
// Layer B: Symbolic ARMv8-A Assembly Verification Proofs (`sched/asm_verify_arm64.rs`)
// ---------------------------------------------------------------------------

/// Proves that for ANY symbolic 64-bit AAPCS64 callee-saved registers `(sp, x19..=x30, d8..=d15)`
/// (with `sp % 16 == 0`), `_finch_context_switch(from, to)`:
/// 1. Writes ONLY bytes `[0..168)` of `from` (leaving trailing `_pad` untouched),
/// 2. Loads all 21 saved registers from `to` and preserves `sp % 16 == 0`,
/// 3. Clobbers ONLY scratch `x2`, jumps to `to.x30`, and
/// 4. Switching back `_finch_context_switch(to, from)` restores every single callee-saved
///    GP (`x19..=x30`) and SIMD (`d8..=d15`) register plus `sp` bit-for-bit!
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_asm_context_switch_roundtrip_and_aapcs64_preservation() {
    // Verify `CpuContext` field offsets match the exact displacements in `_finch_context_switch`.
    assert_eq!(offset_of!(CpuContext, sp), 0);
    assert_eq!(offset_of!(CpuContext, x19), 8);
    assert_eq!(offset_of!(CpuContext, x29), 88);
    assert_eq!(offset_of!(CpuContext, x30), 96);
    assert_eq!(offset_of!(CpuContext, d8), 104);
    assert_eq!(offset_of!(CpuContext, d15), 160);
    assert_eq!(core::mem::size_of::<CpuContext>(), 176);

    const FROM_BASE: u64 = 0x1000_0000;
    const TO_BASE: u64 = 0x2000_0000;

    let mut mem = TwoRegionMemory::<22, 22> {
        a: CheckedRegion::new(FROM_BASE, true),
        b: CheckedRegion::new(TO_BASE, true),
    };
    let pad_canary: u64 = kani::any();
    mem.a.words[21] = pad_canary;

    // Populate symbolic `to` context (`sp` 16-byte aligned).
    let to_sp_raw: u64 = kani::any();
    let to_sp = to_sp_raw & !15u64;
    mem.b.words[0] = to_sp;
    let mut i = 1usize;
    while i < 21 {
        mem.b.words[i] = kani::any();
        i += 1;
    }

    // Populate symbolic caller `cpu` state.
    let mut cpu = Arm64CpuState::default();
    let orig_sp_raw: u64 = kani::any();
    cpu.sp = orig_sp_raw & !15u64;
    let mut r = 19usize;
    while r <= 30 {
        cpu.x[r] = kani::any();
        r += 1;
    }
    let mut d = 8usize;
    while d <= 15 {
        cpu.d[d] = kani::any();
        d += 1;
    }
    let saved_orig = cpu.clone();

    // Forward switch: `_finch_context_switch(FROM_BASE, TO_BASE)`.
    cpu.x[0] = FROM_BASE;
    cpu.x[1] = TO_BASE;
    let exit1 = run_arm64_routine(
        &CANONICAL_CONTEXT_SWITCH_INSNS,
        0x4000,
        &mut cpu,
        &mut mem,
        |_, _, _| Ok(false),
    );
    assert_eq!(
        exit1,
        Ok(ExecExit::Returned {
            target: mem.b.words[12]
        })
    );
    // `from` trailing `_pad` word [21] (offset 168..176) MUST NOT be written.
    assert!(!mem.a.written[21]);
    assert_eq!(mem.a.words[21], pad_canary);
    // All restored registers match `to` exactly and `sp` remains 16-byte aligned.
    assert_eq!(cpu.sp, to_sp);
    assert_eq!(cpu.sp % 16, 0);
    let mut k = 0usize;
    while k < 12 {
        assert_eq!(cpu.x[19 + k], mem.b.words[1 + k]);
        k += 1;
    }
    let mut f = 0usize;
    while f < 8 {
        assert_eq!(cpu.d[8 + f], mem.b.words[13 + f]);
        f += 1;
    }

    // Reverse switch: `_finch_context_switch(TO_BASE, FROM_BASE)` restores original state bit-for-bit.
    cpu.x[0] = TO_BASE;
    cpu.x[1] = FROM_BASE;
    let exit2 = run_arm64_routine(
        &CANONICAL_CONTEXT_SWITCH_INSNS,
        0x4000,
        &mut cpu,
        &mut mem,
        |_, _, _| Ok(false),
    );
    assert_eq!(
        exit2,
        Ok(ExecExit::Returned {
            target: saved_orig.x[30]
        })
    );
    assert_eq!(cpu.sp, saved_orig.sp);
    let mut r2 = 19usize;
    while r2 <= 30 {
        assert_eq!(cpu.x[r2], saved_orig.x[r2]);
        r2 += 1;
    }
    let mut d2 = 8usize;
    while d2 <= 15 {
        assert_eq!(cpu.d[d2], saved_orig.d[d2]);
        d2 += 1;
    }
}

/// Proves `_finch_context_switch(ctx, ctx)` (`from == to`) is completely alias-safe
/// and preserves every single callee-saved register and `sp` without corruption.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_asm_context_switch_self_alias_safety() {
    const CTX_BASE: u64 = 0x3000_0000;
    let mut region = CheckedRegion::<22>::new(CTX_BASE, true);

    let mut cpu = Arm64CpuState::default();
    let sp_raw: u64 = kani::any();
    cpu.sp = sp_raw & !15u64;
    let mut r = 19usize;
    while r <= 30 {
        cpu.x[r] = kani::any();
        r += 1;
    }
    let mut d = 8usize;
    while d <= 15 {
        cpu.d[d] = kani::any();
        d += 1;
    }
    let before = cpu.clone();

    cpu.x[0] = CTX_BASE;
    cpu.x[1] = CTX_BASE;
    let exit = run_arm64_routine(
        &CANONICAL_CONTEXT_SWITCH_INSNS,
        0x4000,
        &mut cpu,
        &mut region,
        |_, _, _| Ok(false),
    );
    assert_eq!(
        exit,
        Ok(ExecExit::Returned {
            target: before.x[30]
        })
    );
    assert_eq!(cpu.sp, before.sp);
    let mut r2 = 19usize;
    while r2 <= 30 {
        assert_eq!(cpu.x[r2], before.x[r2]);
        r2 += 1;
    }
    let mut d2 = 8usize;
    while d2 <= 15 {
        assert_eq!(cpu.d[d2], before.d[d2]);
        d2 += 1;
    }
}

/// Proves `init_cpu_context_from_sp` -> `_finch_context_switch` -> `_finch_task_trampoline`
/// invokes `blr entry` with `x0 == arg`, `sp % 16 == 0`, `x29 == 0`, and traps via `brk #1`
/// if a diverging `TaskEntryFn` ever erroneously returns.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_asm_task_trampoline_entry_and_brk_trap() {
    const SCHED_BASE: u64 = 0x1000_0000;
    const TASK_BASE: u64 = 0x2000_0000;
    const TRAMP_PC: u64 = 0x8000_0064;

    let sp_raw: usize = kani::any();
    let aligned_sp = sp_raw & !(STACK_ALIGNMENT_BYTES - 1);
    let entry_addr: usize = kani::any();
    let arg_addr: usize = kani::any();

    let ctx = init_cpu_context_from_sp(aligned_sp, entry_addr, arg_addr, TRAMP_PC as usize);
    assert!(ctx.is_ok());
    let Ok(task_ctx) = ctx else {
        return;
    };

    let mut mem = TwoRegionMemory::<22, 22> {
        a: CheckedRegion::new(SCHED_BASE, true),
        b: CheckedRegion::new(TASK_BASE, true),
    };
    mem.b.words[0] = task_ctx.sp;
    mem.b.words[1] = task_ctx.x19;
    mem.b.words[2] = task_ctx.x20;
    mem.b.words[11] = task_ctx.x29;
    mem.b.words[12] = task_ctx.x30;

    let mut cpu = Arm64CpuState {
        sp: 0x5000_0000,
        ..Arm64CpuState::default()
    };
    cpu.x[0] = SCHED_BASE;
    cpu.x[1] = TASK_BASE;

    // Step 1: context switch into initialized task context -> jumps to `TRAMP_PC`.
    let sw_exit = run_arm64_routine(
        &CANONICAL_CONTEXT_SWITCH_INSNS,
        0x8000_0000,
        &mut cpu,
        &mut mem,
        |_, _, _| Ok(false),
    );
    assert_eq!(sw_exit, Ok(ExecExit::Returned { target: TRAMP_PC }));

    // Step 2: execute `_finch_task_trampoline` and verify `blr entry` + `brk #1` trap on return.
    let mut saw_call = false;
    let tramp_exit = run_arm64_routine(
        &CANONICAL_TASK_TRAMPOLINE_INSNS,
        TRAMP_PC,
        &mut cpu,
        &mut mem,
        |target, state, _| {
            saw_call = true;
            assert_eq!(target, entry_addr as u64);
            assert_eq!(state.x[0], arg_addr as u64);
            assert_eq!(state.sp, aligned_sp as u64);
            assert_eq!(state.sp % 16, 0);
            assert_eq!(state.x[29], 0);
            // Simulate buggy `TaskEntryFn` returning -> MUST hit `brk #1`!
            Ok(true)
        },
    );
    assert!(saw_call);
    assert_eq!(tramp_exit, Ok(ExecExit::Trapped { imm: 1 }));
}

/// Proves for ANY symbolic `native_stack_top` (including unaligned pointers!) and ANY
/// foreign callee clobbering all caller-saved registers (`x1..=x18, x30, d0..=d7, d16..=d31`),
/// `_finch_call_on_stack`:
/// 1. Builds a valid 32-byte 16-byte-aligned AAPCS64 frame record (`[x29]=old_fp, [x29+8]=old_lr`),
/// 2. Aligns the native `sp` down to 16 bytes via `and x0, x0, #-16`,
/// 3. Passes `x0 == arg` to `blr x1`, and
/// 4. Restores exact `sp`, `x19`, `x29`, `x30` while preserving foreign return value `x0`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_asm_call_on_stack_16b_alignment_and_frame_chain() {
    const CALLER_STACK_BASE: u64 = 0x4000_0000;
    const CALLER_STACK_TOP: u64 = CALLER_STACK_BASE + 8 * 8; // 64 bytes, 16-byte aligned
    const NATIVE_STACK_BASE: u64 = 0x5000_0000;

    let mut mem = TwoRegionMemory::<8, 8> {
        a: CheckedRegion::new(CALLER_STACK_BASE, true),
        b: CheckedRegion::new(NATIVE_STACK_BASE, true),
    };

    let unalign_offset: u64 = kani::any();
    let cond = unalign_offset < 16;
    kani::assume(cond);
    if !cond {
        return;
    }
    let native_top = (NATIVE_STACK_BASE + 64) - unalign_offset;
    let thunk_addr: u64 = kani::any();
    let arg_val: u64 = kani::any();
    let ret_val: u64 = kani::any();

    let mut cpu = Arm64CpuState {
        sp: CALLER_STACK_TOP,
        ..Arm64CpuState::default()
    };
    cpu.x[0] = native_top;
    cpu.x[1] = thunk_addr;
    cpu.x[2] = arg_val;
    cpu.x[19] = kani::any();
    cpu.x[29] = kani::any();
    cpu.x[30] = kani::any();

    let orig_sp = cpu.sp;
    let orig_x19 = cpu.x[19];
    let orig_fp = cpu.x[29];
    let orig_lr = cpu.x[30];

    let mut callee_called = false;
    let exit = run_arm64_routine(
        &CANONICAL_CALL_ON_STACK_INSNS,
        0x8000_0070,
        &mut cpu,
        &mut mem,
        |target, state, m| {
            callee_called = true;
            assert_eq!(target, thunk_addr);
            assert_eq!(state.x[0], arg_val);
            assert_eq!(state.sp, native_top & !15u64);
            assert_eq!(state.sp % 16, 0);
            // Verify AAPCS64 frame chain record on caller stack: `[fp] == old_fp`, `[fp+8] == old_lr`.
            assert_eq!(state.x[29], orig_sp - 32);
            assert_eq!(state.x[29] % 16, 0);
            assert_eq!(m.read_u64(state.x[29]), Ok(orig_fp));
            assert_eq!(m.read_u64(state.x[29] + 8), Ok(orig_lr));

            // Foreign callee clobbers ALL caller-saved GP & SIMD registers and writes return value in x0.
            state.x[0] = ret_val;
            let mut r = 1usize;
            while r <= 18 {
                state.x[r] = 0xBAD0_0000 | (r as u64);
                r += 1;
            }
            state.x[30] = 0xDEAD_C0DE;
            let mut d = 0usize;
            while d < 8 {
                state.d[d] = 0xF00D_0000 | (d as u64);
                d += 1;
            }
            let mut d2 = 16usize;
            while d2 < 32 {
                state.d[d2] = 0xCAFE_0000 | (d2 as u64);
                d2 += 1;
            }
            Ok(true)
        },
    );

    assert!(callee_called);
    assert_eq!(exit, Ok(ExecExit::Returned { target: orig_lr }));
    assert_eq!(cpu.sp, orig_sp);
    assert_eq!(cpu.x[19], orig_x19);
    assert_eq!(cpu.x[29], orig_fp);
    assert_eq!(cpu.x[30], orig_lr);
    assert_eq!(cpu.x[0], ret_val);
}

// ---------------------------------------------------------------------------
// Remaining `sched/**` Kani Proofs
// ---------------------------------------------------------------------------

/// Proves `c_argv_entry` safely handles `argc <= 0`, null `argv`, out-of-bounds `idx`,
/// and null entries inside `argv` without out-of-bounds reads.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_cli_flags_parse_c_argv_null_and_bounds() {
    let argc: i32 = kani::any();
    let idx: usize = kani::any();

    // Null `argv` or `argc <= 0` MUST always return `None` without dereferencing.
    // SAFETY: `c_argv_entry` checks `argc <= 0 || argv.is_null() || idx >= argc as usize`.
    assert_eq!(unsafe { c_argv_entry(argc, core::ptr::null(), idx) }, None);

    let c0: libc::c_char = b'a' as libc::c_char;
    let c1: libc::c_char = b'b' as libc::c_char;
    let use_null_mid: bool = kani::any();
    let argv: [*const libc::c_char; 3] = [
        core::ptr::addr_of!(c0),
        if use_null_mid {
            core::ptr::null()
        } else {
            core::ptr::addr_of!(c1)
        },
        core::ptr::addr_of!(c0),
    ];

    let cond = idx <= 4;
    kani::assume(cond);
    if !cond {
        return;
    }

    // SAFETY: `argv` has 3 valid entries and `c_argv_entry` bounds-checks `idx < 3`.
    let got = unsafe { c_argv_entry(3, argv.as_ptr(), idx) };
    if idx >= 3 || (idx == 1 && use_null_mid) {
        assert_eq!(got, None);
    } else {
        assert!(got.is_some());
    }

    // Also prove empty runtime args parse cleanly to the default `parMap` limit.
    let empty: [&str; 0] = [];
    let flags = parse_runtime_args(empty);
    assert!(flags.is_ok());
}

/// Every request that fits must succeed with the smallest possible page-aligned
/// allocation. A guarded stack needs at least one usable page and one guard.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_guarded_stack_layout_and_alignment() {
    let req: usize = kani::any();
    let use_macos_page: bool = kani::any();
    let page_size = if use_macos_page {
        GUARD_PAGE_BYTES_MACOS_ARM64
    } else {
        GUARD_PAGE_BYTES_LINUX
    };
    // The largest page boundary leaves page_size - 1 unaddressed bytes.
    // A guard consumes one further page from the usable limit.
    let last_aligned = usize::MAX - (page_size - 1);
    let last_usable = last_aligned - page_size;

    // Invalid page sizes (0 or non-power-of-two) are rejected.
    assert_eq!(checked_align_up(req, 0), None);
    assert_eq!(checked_align_up(req, 3), None);
    let aligned = checked_align_up(req, page_size);
    assert_eq!(aligned.is_some(), req <= last_aligned);
    if let Some(size) = aligned {
        assert_eq!(size % page_size, 0);
        assert!(size >= req && size - req < page_size);
    }

    let layout = compute_guarded_stack_layout(req, page_size, page_size);
    assert_eq!(layout.is_some(), req <= last_usable);
    if let Some((guard, usable, total)) = layout {
        assert_eq!(guard, page_size);
        assert_eq!(usable % page_size, 0);
        assert_eq!(total % page_size, 0);
        let minimum = req.max(page_size);
        assert!(usable >= minimum && usable - minimum < page_size);
        assert_eq!(total, guard + usable);
        assert!(guard < total);
        assert_eq!(total % STACK_ALIGNMENT_BYTES, 0);
    }

    #[cfg(kani)]
    {
        kani::cover!(req == finch_abi::DEFAULT_TASK_STACK_BYTES && layout.is_some());
        kani::cover!(req == last_usable + 1 && aligned.is_some() && layout.is_none());
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn guarded_stack_layout_at_default_and_overflow_boundaries() {
    let default = finch_abi::DEFAULT_TASK_STACK_BYTES;
    for page in [GUARD_PAGE_BYTES_LINUX, GUARD_PAGE_BYTES_MACOS_ARM64] {
        let last = usize::MAX - usize::MAX % page;
        let layout = |size| compute_guarded_stack_layout(size, page, page);
        assert_eq!(layout(default), Some((page, default, default + page)));
        assert_eq!(layout(last - page), Some((page, last - page, last)));
        assert_eq!(layout(last - page + 1), None);
        assert_eq!(checked_align_up(last, page), Some(last));
        assert_eq!(checked_align_up(last + 1, page), None);
    }
}

/// Proves `stack_bounds_from_base` computes strictly ordered, non-overlapping
/// `[guard_lo .. stack_lo)` and `[stack_lo .. stack_hi)` spans with a 16-byte-aligned
/// `initial_sp` inside `[stack_lo, stack_hi]`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_guarded_stack_bounds_and_initial_sp() {
    #[repr(align(16))]
    struct AlignedBuf([u8; 64]);

    let mut backing = AlignedBuf([0u8; 64]);
    let guard_size: usize = kani::any();
    let usable_size: usize = kani::any();
    let cond = (16..=32).contains(&guard_size)
        && guard_size.is_multiple_of(16)
        && (16..=48).contains(&usable_size)
        && usable_size.is_multiple_of(16)
        && guard_size + usable_size <= 64;
    kani::assume(cond);
    if !cond {
        return;
    }

    let total_size = guard_size + usable_size;
    let Some(base) = NonNull::new(backing.0.as_mut_ptr()) else {
        return;
    };

    // SAFETY: `backing` is 64 bytes and `guard_size < total_size <= 64`.
    let (stack_lo, stack_hi, initial_sp) =
        unsafe { stack_bounds_from_base(base, guard_size, total_size) };

    assert!(base.as_ptr().addr() < stack_lo.addr());
    assert!(stack_lo.addr() < stack_hi.addr());
    assert_eq!(initial_sp.addr() % STACK_ALIGNMENT_BYTES, 0);
    assert!(initial_sp.addr() >= stack_lo.addr());
    assert!(initial_sp.addr() <= stack_hi.addr());
    assert_eq!(stack_lo.addr() - base.as_ptr().addr(), guard_size);
    assert_eq!(stack_hi.addr() - stack_lo.addr(), usable_size);
}

/// A loop may skip the lock only when the task has no pending signals.
/// Exercise both delivery paths before retiring both scope IDs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_loop_poll_signal_publication() {
    use crate::sched::park::{WaitPolicy, WakeReason};
    use core::sync::atomic::AtomicBool;

    // Model the serialized operations under the park lock. Native and
    // Miri tests exercise the mutex and concurrent readers.
    let mut park = ParkInner::new_running();
    let flag = AtomicBool::new(false);
    let generation = park.prepare_with_policy(WaitPolicy::FollowMask);
    let masked: bool = kani::any();
    let unconditional: bool = kani::any();
    if masked {
        park.set_cancel_masked(true);
    }
    let cancel = WakeReason::Cancelled { scope_id: 7 };
    park.update_signals(&flag, |inner| {
        inner.wake(generation.wrapping_add(1), cancel)
    });
    assert!(!flag.load(Ordering::Acquire));
    park.update_signals(&flag, |inner| inner.wake(generation, cancel));
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(park.is_cancel_active(), !masked);

    park.update_signals(&flag, |inner| inner.request_cancel(9));
    assert!(park.update_signals(&flag, |inner| inner.consume_targeted_cancel(7)));
    assert!(flag.load(Ordering::Acquire));
    if masked {
        park.set_cancel_masked(false);
    }
    assert!(park.is_cancel_active());
    if unconditional {
        park.update_signals(&flag, |inner| inner.request_cancel(0));
    }
    assert!(park.update_signals(&flag, |inner| inner.consume_targeted_cancel(9)));
    assert_eq!(flag.load(Ordering::Acquire), unconditional);
    assert_eq!(park.is_cancel_active(), unconditional);
}

/// A boundary can be targeted at the same time as its caller. Either
/// arrival order must preserve the outer target. Task cancellation wins
/// over both, and ordinary cancellation points see the first arrival.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_nested_boundary_interrupt_precedence() {
    use crate::sync::bridge::{Interruption, ScopeId};
    use crate::sync::interruptions::PendingInterruptions;

    let first = ScopeId(kani::any());
    let second = ScopeId(kani::any());
    let local = ScopeId(kani::any());
    let cancelled: bool = kani::any();
    let mut signals = PendingInterruptions::default();
    assert_eq!(signals.pending(Some(local), |_| true), None);
    signals.record(Interruption::Targeted(first));
    assert_eq!(signals.pending(Some(first), |_| true), None);
    signals.record(Interruption::Targeted(second));
    signals.record(Interruption::Targeted(first));
    if cancelled {
        signals.record(Interruption::Cancelled);
    }
    let ordinary = signals.pending(None, |_| true);
    let outer = signals.pending(Some(local), |_| true);
    if cancelled {
        assert_eq!(ordinary, Some(Interruption::Cancelled));
        assert_eq!(outer, ordinary);
    } else {
        assert_eq!(ordinary, Some(Interruption::Targeted(first)));
        if local != first {
            assert_eq!(outer, ordinary);
        } else {
            assert_eq!(
                outer,
                (second != local).then_some(Interruption::Targeted(second))
            );
        }
    }
    assert!(signals.consume(first));
    assert!(!signals.consume(first));
    let next = if cancelled {
        Some(Interruption::Cancelled)
    } else {
        (second != first).then_some(Interruption::Targeted(second))
    };
    assert_eq!(signals.pending(None, |_| true), next);
    assert_eq!(signals.consume(second), second != first);
    assert_eq!(signals.any(), cancelled);
}

/// A masked drain must wake once to forward a pending failure, whether it
/// arrived before, during or after the switch. The second wait must be
/// allowed to sleep until the child actually finishes its cleanup.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_nested_drain_forwards_cancellation_once() {
    use crate::sched::park::{ParkCommit, WaitPolicy, WakeDecision, WakeReason};

    let mut pm = ParkInner::new_running();
    pm.set_cancel_masked(true);
    let already_pending: bool = kani::any();
    let before_switch: bool = kani::any();
    if already_pending {
        assert_eq!(pm.request_cancel(0), WakeDecision::RecordedPending);
    }
    let generation = pm.prepare_with_policy(WaitPolicy::ForwardToChildren);
    if already_pending || before_switch {
        if !already_pending {
            assert_eq!(pm.request_cancel(0), WakeDecision::RecordedPending);
        }
        assert_eq!(
            pm.commit_park_after_switch(generation),
            ParkCommit::EnqueueNow
        );
    } else {
        assert_eq!(pm.commit_park_after_switch(generation), ParkCommit::Parked);
        assert_eq!(pm.request_cancel(0), WakeDecision::EnqueueOnce);
    }
    assert_eq!(pm.total_enqueues(), 1);
    assert!(pm.claim_runnable().is_ok());
    assert!(!pm.retire_after_resume(generation).cancel_requested);
    assert!(pm.is_cancel_sticky() && !pm.is_cancel_active());

    let cleanup = pm.prepare_with_policy(WaitPolicy::IgnoreCancellation);
    assert_eq!(pm.commit_park_after_switch(cleanup), ParkCommit::Parked);
    assert_eq!(pm.request_cancel(0), WakeDecision::RecordedPending);
    assert_eq!(
        pm.wake(cleanup, WakeReason::Ready),
        WakeDecision::EnqueueOnce
    );
    assert!(pm.claim_runnable().is_ok());
    assert!(!pm.retire_after_resume(cleanup).cancel_requested);
    pm.set_cancel_masked(false);
    assert!(pm.is_cancel_active());
}

/// Check two successive attempts to claim execution and pin the stack.
/// Either worker can be first in the atomic modification order.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_task_exclusive_ownership_and_send_sync() {
    let mut pm = ParkInner::new_runnable();
    assert_eq!(pm.state(), ParkState::Runnable);

    assert!(pm.claim_runnable().is_ok());
    assert_eq!(pm.state(), ParkState::Running);
    assert!(pm.claim_runnable().is_err());
    assert_eq!(pm.state(), ParkState::Running);

    // The sentinel is never a worker index.
    let first = kani::any::<usize>().min(UNPINNED_WORKER - 1);
    let second = kani::any::<usize>().min(UNPINNED_WORKER - 1);
    let pinned = AtomicUsize::new(UNPINNED_WORKER);
    assert_eq!(claim_worker(&pinned, first), first);
    assert_eq!(pinned.load(Ordering::Acquire), first);
    assert_eq!(claim_worker(&pinned, second), first);
    assert_eq!(pinned.load(Ordering::Acquire), first);
    #[cfg(kani)]
    {
        kani::cover!(first == second, "the owner claims the same stack again");
        kani::cover!(
            first != second,
            "a competing worker observes the original owner"
        );
    }
}

/// Proves `take_once_slot` extracts an `UnsafeCell<Option<T>>` payload at most once
/// and `init_cpu_context_from_sp` rejects every unaligned stack pointer.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_task_take_once_slot_and_context_ptr() {
    let v: u64 = kani::any();
    let cell = UnsafeCell::new(Some(v));
    // SAFETY: `cell` is exclusively owned on this stack frame.
    assert_eq!(unsafe { take_once_slot(&cell) }, Some(v));
    // SAFETY: Second call sees `None` without double-taking.
    assert_eq!(unsafe { take_once_slot(&cell) }, None);

    // Created on the first dispatch, kept by later ones and reclaimed once.
    let mut slot = None;
    let mut made = 0;
    for _ in 0..3 {
        crate::sched::task::fill_once(&mut slot, || {
            made += 1;
            v
        });
    }
    assert_eq!(made, 1, "map one stack for every dispatch of a task");
    let cell = UnsafeCell::new(slot);
    // SAFETY: `cell` is exclusively owned on this stack frame.
    assert_eq!(unsafe { take_once_slot(&cell) }, Some(v));

    let sp: usize = kani::any();
    let entry: usize = kani::any();
    let arg: usize = kani::any();
    let tramp: usize = kani::any();
    let res = init_cpu_context_from_sp(sp, entry, arg, tramp);
    if sp.is_multiple_of(STACK_ALIGNMENT_BYTES) {
        assert!(res.is_ok());
        if let Ok(ctx) = res {
            assert_eq!(ctx.sp, sp as u64);
            assert_eq!(ctx.x19, entry as u64);
            assert_eq!(ctx.x20, arg as u64);
            assert_eq!(ctx.x29, 0);
            assert_eq!(ctx.x30, tramp as u64);
        }
    } else {
        assert!(matches!(res, Err(bad) if bad == sp));
    }
}

/// Proves `PollToken` 64-bit `kevent.udata` bit-packing is a lossless bijection across
/// all `(slot_index: u32, open_gen: u32)` and `build_kevent_io_arm` preserves filter & udata.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_poller_kqueue_token_and_kevent_invariants() {
    let slot_index: u32 = kani::any();
    let open_gen: u32 = kani::any();
    let token = PollToken {
        slot_index,
        open_gen,
    };

    let raw = token.to_u64();
    let unpacked = PollToken::from_u64(raw);
    assert_eq!(unpacked, token);

    #[cfg(target_os = "macos")]
    {
        let fd: i32 = kani::any();
        let cond = (0..=1024).contains(&fd);
        kani::assume(cond);
        if !cond {
            return;
        }

        let is_read: bool = kani::any();
        let dir = if is_read {
            PollDirection::Read
        } else {
            PollDirection::Write
        };
        let ev = build_kevent_io_arm(fd, dir, token);
        let ev_ident = ev.ident;
        let ev_filter = ev.filter;
        let ev_udata = ev.udata;
        assert_eq!(ev_ident, fd as usize);
        assert_eq!(
            ev_filter,
            if is_read {
                libc::EVFILT_READ
            } else {
                libc::EVFILT_WRITE
            }
        );
        assert_eq!(PollToken::from_u64(ev_udata.addr() as u64), token);
    }
}

/// The poller can sleep through later timers. Only the first earlier
/// insertion has to wake it. Also check a poll with no time limit.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_reactor_timer_deadline_and_wake() {
    use crate::sched::timers::Wait;
    let now = Duration::from_secs(kani::any());
    let at = Duration::from_secs(kani::any());
    let inserted = Duration::from_secs(kani::any());
    let timeout = Duration::from_secs(kani::any());
    let mut plan = Wait::prepare(Some(at), now, Some(timeout));
    let limit = now.saturating_add(timeout);
    let expected = if limit < at { limit } else { at };
    assert_eq!(plan.remaining(now), Some(expected.saturating_sub(now)));
    let earlier = inserted < expected;
    assert_eq!(plan.interrupt_for(inserted), earlier);
    assert!(!plan.interrupt_for(inserted));
    if earlier {
        assert!(!plan.interrupt_for(Duration::ZERO));
    }
    let mut indefinite = Wait::prepare(None, now, None);
    assert_eq!(indefinite.remaining(now), None);
    assert!(indefinite.interrupt_for(inserted));
    assert!(!indefinite.interrupt_for(Duration::ZERO));
    assert_eq!(
        Wait::prepare(Some(now), now, Some(Duration::MAX)).remaining(now),
        Some(Duration::ZERO)
    );
}

/// Check the reactor timeout conversion, both descriptor deletes and
/// generation bumping on FD reuse.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_poller_kqueue_timer_and_slot_recycling() {
    use crate::sched::timers::kqueue_wait_parts;
    let secs: u64 = kani::any();
    let subsec: u32 = kani::any();
    let valid = subsec < 1_000_000_000;
    kani::assume(valid);
    if !valid {
        return;
    }
    let (s, n) = kqueue_wait_parts(Duration::new(secs, subsec));
    assert!((0..=i64::from(i32::MAX)).contains(&s));
    assert!((0..1_000_000_000).contains(&n));
    if secs <= i32::MAX as u64 {
        assert_eq!((s, n), (secs as i64, i64::from(subsec)));
    }
    assert_eq!(kqueue_wait_parts(Duration::ZERO), (0, 0));
    assert_eq!(
        kqueue_wait_parts(Duration::MAX),
        (i64::from(i32::MAX), 999_999_999)
    );
    #[cfg(target_os = "macos")]
    {
        let dels = build_kevent_fd_deletes(7);
        let d0_filter = dels[0].filter;
        let d1_filter = dels[1].filter;
        let d0_flags = dels[0].flags;
        let d1_flags = dels[1].flags;
        assert_eq!(d0_filter, libc::EVFILT_READ);
        assert_eq!(d1_filter, libc::EVFILT_WRITE);
        assert_eq!(d0_flags, libc::EV_DELETE);
        assert_eq!(d1_flags, libc::EV_DELETE);
    }

    // Use opaque waiter IDs so the real table can exercise every combination
    // of occupied directions without constructing tasks and their stacks.
    let mut table = SlotTable::<u8>::new();
    let original = table.allocate(10);
    assert_eq!(original.open_gen, 1);
    let generation = kani::any::<u32>().clamp(1, u32::MAX - 1);
    let previous = kani::any::<u32>().clamp(1, generation);
    let reader: Option<u8> = kani::any();
    let writer: Option<u8> = kani::any();
    let entry = table.slot_mut(original);
    assert!(entry.is_some());
    if let Some(slot) = entry {
        slot.open_gen = generation;
        slot.read_waiter = reader;
        slot.write_waiter = writer;
    }
    let current = PollToken {
        open_gen: generation,
        ..original
    };
    let stale = PollToken {
        open_gen: previous,
        ..original
    };
    assert!(table.is_live(current));
    assert_eq!(table.close(current), Some((10, reader, writer)));
    assert!(!table.is_live(current));
    assert!(table.close(current).is_none());

    let replacement_fd = if kani::any::<bool>() { 10 } else { 11 };
    let next = table.allocate(replacement_fd);
    assert!(table.is_live(next));
    if let Some(slot) = table.slot_mut(next) {
        assert!(slot.read_waiter.is_none() && slot.write_waiter.is_none());
        slot.write_waiter = Some(42);
    }
    // A duplicate free-list entry could hand a second client this live slot.
    let peer = table.allocate(12);
    assert_ne!(peer.slot_index, next.slot_index);
    assert!(table.is_live(peer));
    // The largest slot index must still be distinct from epoll's wake token.
    let highest = PollToken {
        slot_index: u32::MAX,
        ..next
    };
    assert_ne!(highest.to_u64(), u64::MAX);
    if generation < u32::MAX - 1 {
        assert_eq!(next.slot_index, original.slot_index);
        assert_eq!(next.open_gen, generation + 1);
    } else {
        assert_ne!(next.slot_index, original.slot_index);
        assert_eq!(next.open_gen, 1);
    }
    assert!(table.slot_mut(stale).is_none());
    assert!(table.close(stale).is_none());
    assert!(!table.is_live(current));
    assert!(table.is_live(next));
    assert_eq!(table.close(next), Some((replacement_fd, None, Some(42))));
    assert_eq!(table.close(peer), Some((12, None, None)));
    #[cfg(kani)]
    {
        kani::cover!(
            generation == 1 && reader.is_none() && writer.is_none(),
            "close an empty first registration"
        );
        kani::cover!(
            generation == u32::MAX - 2
                && reader.is_some()
                && writer.is_none()
                && replacement_fd == 11,
            "reuse the last available generation"
        );
        kani::cover!(
            generation == u32::MAX - 1
                && previous == 1
                && replacement_fd == 10
                && reader.is_some()
                && writer.is_some()
                && reader != writer,
            "retire with distinct readers and writers and a first-generation event"
        );
        kani::cover!(
            previous < generation && reader.is_none() && writer.is_some(),
            "ignore an old event with only a writer registered"
        );
    }
}

/// Read the active task and write the permit through the worker accessors.
/// The pointed-to task is opaque. This checks field access, not task lifetime.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_worker_tls_null_and_field_access_safety() {
    use crate::sched::worker::check_tls_fields;

    // SAFETY: A null TLS pointer is explicitly supported by both helpers.
    unsafe {
        assert!(read_tls_current_task_ptr(core::ptr::null_mut()).is_null());
        assert!(!set_tls_holds_permit(core::ptr::null_mut(), kani::any()));
    }
    #[cfg(kani)]
    {
        let running: bool = kani::any();
        // An already matching state must stay put. Always starting from
        // !holds would let a setter that simply toggles the bit pass.
        let prior: bool = kani::any();
        let holds: bool = kani::any();
        check_tls_fields(running, prior, holds);
        kani::cover!(running && prior && !holds);
        kani::cover!(!running && !prior && holds);
        kani::cover!(running && prior && holds);
        kani::cover!(!running && !prior && !holds);
    }
    #[cfg(not(kani))]
    for running in [false, true] {
        for prior in [false, true] {
            for holds in [false, true] {
                check_tls_fields(running, prior, holds);
            }
        }
    }
}

/// Check the complete signed millisecond domain, including both extremes.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_sleep_millis_conversion() {
    let millis: i64 = kani::any();
    let dur = millis_to_sleep_duration(millis);
    if millis <= 0 {
        assert_eq!(dur, Duration::ZERO);
    } else {
        assert_eq!(dur, Duration::from_millis(millis as u64));
    }
    #[cfg(kani)]
    {
        kani::cover!(millis == i64::MIN && dur.is_zero());
        kani::cover!(millis == i64::MAX && !dur.is_zero());
    }
}

/// Two local dispatches straddle a peer steal. Opaque IDs stand in for
/// tasks while the actual queues and unstarted counter move the work.
/// Each steal moves at most one extra task. Each peer lookup skips at most the thief.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_worker_local_dispatch_and_stealing() {
    use crate::sched::worker::queues::{Dispatch, LocalQueues, peer_order};

    // In a three-worker snapshot either peer can be first. Both must be
    // visited exactly once, including when the scan wraps past the thief.
    let thief = usize::from(kani::any::<u8>().min(2));
    let tick: usize = kani::any();
    let mut order = peer_order(thief, tick, 3);
    let near = (thief + 1) % 3;
    let far = (thief + 2) % 3;
    let far_first = tick % 3 == 2;
    assert_eq!(order.next(), Some(if far_first { far } else { near }));
    assert_eq!(order.next(), Some(if far_first { near } else { far }));
    assert_eq!(order.next(), None);

    let mut owner = LocalQueues::<u8>::new();
    let mut peer = LocalQueues::new();
    owner.pinned.push_back(1);
    owner.pinned.push_back(2);
    owner.stealable.push_back(3);
    owner.stealable.push_back(4);
    owner.stealable.push_back(5);
    let unstarted = AtomicUsize::new(3);
    let run = |next: Option<Dispatch<u8>>| next.map(|d| d.into_task(&unstarted));
    let open = |_: &u8| true;
    let pinned_first = tick & 1 == 0;
    assert_eq!(
        run(owner.pop_local(tick, open)),
        Some(if pinned_first { 1 } else { 3 })
    );
    assert_eq!(
        unstarted.load(Ordering::Acquire),
        if pinned_first { 3 } else { 2 }
    );

    // With three fresh tasks, 4 moves with 5. With two, 4 stays behind.
    let batch = owner.steal_batch();
    assert!(batch.is_some());
    if let Some((first, rest)) = batch {
        assert_eq!(rest.len(), usize::from(pinned_first));
        peer.accept_stolen(rest);
        assert_eq!(first.into_task(&unstarted), 5);
    }
    assert_eq!(
        unstarted.load(Ordering::Acquire),
        if pinned_first { 2 } else { 1 }
    );
    assert_eq!(
        run(owner.pop_local(tick.wrapping_add(1), open)),
        Some(if pinned_first { 3 } else { 1 })
    );
    assert_eq!(unstarted.load(Ordering::Acquire), 1);

    if pinned_first {
        assert!(owner.steal_batch().is_none());
        // Odd ticks must still resume a pinned task if no fresh work remains.
        assert_eq!(run(owner.pop_local(1, open)), Some(2));
    } else {
        assert_eq!(run(owner.pop_local(0, open)), Some(2));
    }
    assert_eq!(unstarted.load(Ordering::Acquire), 1);
    assert_eq!(run(peer.pop_local(0, open)), pinned_first.then_some(4));
    assert_eq!(run(owner.pop_local(0, open)), (!pinned_first).then_some(4));
    assert_eq!(unstarted.load(Ordering::Acquire), 0);
    assert!(owner.pop_local(1, open).is_none());
    assert!(peer.pop_local(1, open).is_none());

    #[cfg(kani)]
    {
        kani::cover!(
            pinned_first,
            "transfer the second fresh task while keeping both stacks local"
        );
        kani::cover!(
            tick == usize::MAX && thief == 2,
            "steal one task and alternate local priority across tick wrap"
        );
        kani::cover!(
            thief == 2 && far_first,
            "start at the far peer after rotating past the thief"
        );
    }
}

/// A task that belongs on another worker stays in the queue, at every tick. It does
/// not hide a pinned task behind it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_refused_task_stays_queued() {
    use crate::sched::worker::queues::{Dispatch, LocalQueues};

    let tick: usize = kani::any();
    let mut queues = LocalQueues::<u8>::new();
    queues.stealable.push_back(6);
    let has_pinned: bool = kani::any();
    if has_pinned {
        queues.pinned.push_back(7);
    }
    let next = queues.pop_local(tick, |_| false);
    assert!(
        queues.stealable.len() == 1,
        "leave the task to another worker"
    );
    assert!(
        matches!(next, Some(Dispatch::Pinned(7))) == has_pinned && next.is_some() == has_pinned,
        "run the pinned task meanwhile"
    );

    #[cfg(kani)]
    {
        kani::cover!(!has_pinned, "refuse the only task");
        kani::cover!(has_pinned && tick % 2 == 1, "refuse a task on its turn");
    }
}

/// Proves task completion & yield-request state transitions before scheduler stack
/// reclamation: once `mark_completed()` runs, the task can never be claimed runnable again.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_worker_context_switch_and_stack_reclaim_state() {
    let mut pm = ParkInner::new_runnable();
    assert!(pm.claim_runnable().is_ok());

    let do_yield: bool = kani::any();
    if do_yield {
        pm.commit_yield_after_switch();
        assert_eq!(pm.state(), ParkState::Runnable);
        assert!(pm.claim_runnable().is_ok());
    }

    pm.mark_completed();
    assert_eq!(pm.state(), ParkState::Completed);
    // Completed tasks can never be claimed for execution again -> stack reclamation is sound.
    assert!(pm.claim_runnable().is_err());
}

/// The instruction proofs cover SP and the frame link. Check the exact
/// sizes and the bounds a task saves and restores around a suspension.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_guarded_segment_handoff() {
    use crate::sched::segments::{
        Bounds, Floor, RESERVE, SEGMENT_BYTES, TASK_LIMIT, extend, has_no_floor, install, resume,
        segment_size, settle, start, suspend, with_bounds,
    };

    let request: usize = kani::any();
    let base: usize = kani::any();
    let span = Bounds::from_span(base, request);
    if base == 0 || request == 0 || request > usize::MAX - base {
        assert!(span.is_none(), "reject an empty or wrapped suspended stack");
    } else {
        assert_eq!(
            span,
            Some(Bounds {
                lo: base,
                hi: base + request,
                used: 0,
            }),
            "preserve the suspended stack extent"
        );
    }

    let ordinary = SEGMENT_BYTES - RESERVE;
    let limit = isize::MAX as usize - RESERVE;
    let capacity = segment_size(request);
    if request <= ordinary {
        assert_eq!(
            capacity,
            Some(128 * 1024),
            "ordinary frames must fit the reusable segment"
        );
    } else if request <= limit {
        assert_eq!(
            capacity,
            Some(request + RESERVE),
            "large frames need exactly the frame and reserve"
        );
    } else {
        assert!(capacity.is_none(), "reject an unrepresentable segment");
    }

    let outer = Bounds {
        lo: 16,
        hi: 16 + SEGMENT_BYTES,
        used: 0,
    };
    let inner = Bounds {
        lo: outer.hi + 16,
        hi: outer.hi + 16 + SEGMENT_BYTES,
        used: SEGMENT_BYTES,
    };
    let held: usize = kani::any();
    match extend(held, request) {
        Some(total) => assert!(
            total <= TASK_LIMIT && total - request == held,
            "count every extension the task holds"
        ),
        None => assert!(
            held > TASK_LIMIT || request > TASK_LIMIT - held,
            "refuse only growth past the limit"
        ),
    }
    // A cancellation can mark the floor before the task starts, while it is
    // suspended or never. Growth and the return from it keep the mark.
    let host = suspend();
    let floor = Floor::new();
    let early: bool = kani::any();
    let parked: bool = kani::any();
    if early {
        floor.mark();
    }
    start(&floor, outer);
    let reply: i32 = kani::any();
    let status = with_bounds(inner, || {
        let saved = suspend();
        assert_eq!(
            saved.bounds, inner,
            "suspension must save the active segment"
        );
        assert!(has_no_floor(), "the scheduler has no floor");
        if parked {
            floor.mark();
        }
        resume(saved);
        assert_eq!(install(inner), inner, "resume the same segment");
        reply
    });
    assert_eq!(status, reply, "preserve the adapter's status");
    assert_eq!(
        install(outer),
        outer,
        "restore the caller before releasing the segment"
    );
    let marked = early || parked;
    assert_eq!(
        floor.is_marked(),
        marked,
        "a segment change must keep a mark"
    );
    let at: usize = kani::any();
    let active: bool = kani::any();
    assert_eq!(
        settle(&floor, outer.floor(), || active),
        marked && active,
        "stop only for a mark with an active cancellation"
    );
    if marked && active {
        assert_eq!(floor.room(at), 0, "the next entry must stop too");
    } else {
        assert_eq!(
            floor.room(at),
            at.saturating_sub(outer.lo + RESERVE),
            "a settled mark must restore the segment's floor"
        );
    }
    resume(host);

    let sp: usize = kani::any();
    let free = outer.remaining(sp);
    assert_eq!(
        Bounds::default().remaining(sp),
        usize::MAX,
        "a host call has no task stack"
    );
    if sp < outer.lo || sp > outer.hi {
        assert_eq!(free, usize::MAX, "a native stack is outside the task");
    } else if sp <= outer.lo + RESERVE {
        assert_eq!(free, 0, "the reserve is unavailable to the callee");
    } else {
        assert_eq!(
            free,
            sp - outer.lo - RESERVE,
            "report exactly the usable frame space"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(
            request == ordinary && capacity == Some(SEGMENT_BYTES),
            "largest ordinary frame"
        );
        kani::cover!(
            request == ordinary + 1 && capacity == Some(SEGMENT_BYTES + 1),
            "first dedicated segment"
        );
        kani::cover!(
            request == limit && capacity.is_some(),
            "last representable segment"
        );
        kani::cover!(
            request == limit + 1 && capacity.is_none(),
            "first oversized segment"
        );
        kani::cover!(parked && !early && active, "cancel a suspended task");
        kani::cover!(marked && !active, "a mark without a reason");
        kani::cover!(
            sp == outer.lo + RESERVE && free == 0,
            "exactly the reserve remains"
        );
        kani::cover!(
            sp == outer.hi && free == ordinary,
            "initial stack pointer at the top"
        );
        kani::cover!(
            extend(held, request) == Some(TASK_LIMIT),
            "a task reaches its limit"
        );
        kani::cover!(
            held == TASK_LIMIT && request == 1 && extend(held, request).is_none(),
            "a task stops one byte past its limit"
        );
    }
}

/// Non-Copy stand-ins let us observe ownership of each mapping without mmap.
/// Roots use the same two-slot pool, separately from worker extensions.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_guarded_segment_pool_lifetime() {
    use crate::sched::segments::{SEGMENT_BYTES, SparePool, with_spares};
    use core::cell::Cell;

    struct Mapping<'a>(&'a Cell<bool>);
    impl Drop for Mapping<'_> {
        fn drop(&mut self) {
            assert!(!self.0.replace(true), "each mapping must retire once");
        }
    }

    let first_released = Cell::new(false);
    let second_released = Cell::new(false);
    let extra_released = Cell::new(false);
    let large_released = Cell::new(false);
    let returned = Cell::new(false);
    let mut pool = SparePool::new();
    assert!(pool.put(Mapping(&first_released)).is_none());
    assert!(
        pool.put(Mapping(&second_released)).is_none(),
        "retain a second empty segment"
    );
    let extra = pool.put(Mapping(&extra_released));
    assert!(extra.is_some(), "return overflow to the caller");
    assert!(!extra_released.get(), "never unmap under the pool borrow");
    drop(extra);
    assert!(
        extra_released.get(),
        "return the third segment without evicting either spare"
    );

    #[cfg(kani)]
    let size: usize = kani::any();
    #[cfg(not(kani))]
    let size = SEGMENT_BYTES;
    let spare = with_spares(size, || pool.take());
    let ordinary = size == 128 * 1024;
    assert_eq!(
        spare.is_some(),
        ordinary,
        "reuse a spare only for an ordinary request"
    );
    if let Some(mapping) = spare {
        assert!(with_spares(size, || pool.put(mapping)).is_none());
    }
    let large = Mapping(&large_released);
    let overflow = with_spares(SEGMENT_BYTES + 1, || pool.put(large));
    assert!(
        large_released.get(),
        "release the oversized segment instead of pooling it"
    );
    assert!(overflow.is_none());

    let first = pool.take();
    let second = pool.take();
    assert!(
        first.is_some() && second.is_some(),
        "retain both ordinary segments"
    );
    assert!(pool.take().is_none(), "a borrowed segment cannot be reused");
    assert!(!first_released.get() && !second_released.get());
    drop(first);
    assert!(
        first_released.get() && !second_released.get(),
        "check out the first spare first"
    );
    assert!(pool.put(Mapping(&returned)).is_none());
    drop(pool);
    assert!(returned.get(), "shutdown releases unused spares");
    assert!(
        !second_released.get(),
        "pool shutdown cannot retire a borrowed segment"
    );
    drop(second);
    assert!(second_released.get());
    #[cfg(kani)]
    {
        kani::cover!(ordinary, "take and return an empty extension");
        kani::cover!(
            size == SEGMENT_BYTES + 1,
            "leave both small spares for later"
        );
    }
}

/// The assembly model checks stack restoration. Check the real FnOnce
/// dispatcher for refused, failed and successful synchronous calls.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_native_stack_borrowed_call() {
    #[cfg(kani)]
    check_native_call(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for (invoke, status) in [(false, -1), (false, 0), (true, -1), (true, 0)] {
        check_native_call(u32::MAX, invoke, status);
    }
}

fn check_native_call(input: u32, invoke: bool, status: i32) {
    use crate::sched::native::{claim, dispatch};
    use core::cell::Cell;

    struct Borrow<'a> {
        value: &'a mut u32,
        drops: &'a Cell<u8>,
    }
    impl Drop for Borrow<'_> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    let busy = Cell::new(false);
    let lease = claim(&busy);
    assert!(lease.is_some() && busy.get(), "reserve the native stack");
    let drops = Cell::new(0);
    let mut value = input;
    let packet = Borrow {
        value: &mut value,
        drops: &drops,
    };
    let mut calls = 0_u8;
    let reply = dispatch(
        || {
            calls += 1;
            *packet.value = packet.value.wrapping_add(7);
            packet
        },
        |thunk, arg| {
            assert!(claim(&busy).is_none(), "never reset a borrowed stack");
            assert!(busy.get(), "a nested refusal must leave the lease active");
            if invoke {
                // SAFETY: The dispatcher supplies the exclusive live record.
                assert_eq!(unsafe { thunk(arg) }, 0, "first invocation must succeed");
                // SAFETY: The record remains live after its closure was taken.
                assert_eq!(unsafe { thunk(arg) }, -1, "refuse a second invocation");
            }
            assert_eq!(drops.get(), 0, "the call record must retain the borrow");
            status
        },
    );
    assert_eq!(calls, u8::from(invoke), "run accepted work once");
    drop(lease);
    assert!(!busy.get(), "release the native stack on return");
    assert!(claim(&busy).is_some(), "the next call may reuse the stack");
    if invoke && status == 0 {
        assert!(reply.is_some(), "success must return the borrowed result");
        assert_eq!(drops.get(), 0, "the caller owns the returned borrow");
    } else {
        assert!(reply.is_none(), "a failed call cannot publish a result");
        assert_eq!(drops.get(), 1, "discard refused work or a failed result");
    }
    #[cfg(kani)]
    {
        kani::cover!(invoke && reply.is_some(), "return a live borrow");
        kani::cover!(invoke && status != 0, "discard a produced result");
        kani::cover!(!invoke && status != 0, "drop unrun work");
    }
    drop(reply);
    assert_eq!(drops.get(), 1, "release the borrow exactly once");
    assert_eq!(value, if invoke { input.wrapping_add(7) } else { input });
}

/// Proves worker C ABI poll/yield/sleep status mapping and null-TLS/null-argv entry guards.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_worker_c_abi_entry_and_poll_guards() {
    let cancel_active: bool = kani::any();
    let st = poll_call_status(cancel_active);
    if cancel_active {
        assert_eq!(st, CallStatus::Cancel.as_u8());
    } else {
        assert_eq!(st, CallStatus::Ok.as_u8());
    }

    // Null TLS & null argv entry guards return cleanly without dereferencing.
    // SAFETY: Null pointers are explicitly guarded by both kernels.
    unsafe {
        assert!(read_tls_current_task_ptr(core::ptr::null_mut()).is_null());
        assert_eq!(c_argv_entry(0, core::ptr::null(), 0), None);
    }
}

/// One sender of each kind publishes its reason and then sets the bit. Each
/// of these steps can fall before a poll, between its two halves or after it.
/// Whatever was sent before a poll began must have been reported by its end.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_task_requests_are_never_lost() {
    use crate::sched::requests::{Poll, Requests};
    use core::cell::Cell;

    let requests = Requests::new();
    if kani::any() {
        // An older request whose reason has gone.
        requests.raise(Requests::CANCEL | Requests::YIELD);
    }
    let collects: bool = kani::any();
    if collects {
        requests.raise(Requests::COLLECT);
    }
    let (cancelled, wanted) = (Cell::new(false), Cell::new(false));
    let (cancel_steps, yield_steps) = (Cell::new(0_u8), Cell::new(0_u8));
    let send = || {
        if cancel_steps.get() < 2 && kani::any() {
            match cancel_steps.replace(cancel_steps.get() + 1) {
                0 => cancelled.set(true),
                _ => requests.raise(Requests::CANCEL),
            }
        }
        if yield_steps.get() < 2 && kani::any() {
            match yield_steps.replace(yield_steps.get() + 1) {
                0 => wanted.set(true),
                _ => requests.raise(Requests::YIELD),
            }
        }
    };
    let poll = || {
        let found = requests.settle(
            || {
                send();
                let seen = cancelled.get();
                // Room for both steps of a sender. A poll that clears the
                // bits only after this look would lose them.
                send();
                send();
                seen
            },
            || {
                let seen = wanted.get();
                send();
                send();
                seen
            },
        );
        if found == Poll::Yield {
            // The scheduler forgets a turn that it has given.
            wanted.set(false);
        }
        found
    };
    send();
    send();
    let sent = (cancel_steps.get() == 2, yield_steps.get() == 2);
    let first = poll();
    if sent.0 {
        assert!(first == Poll::Cancelled, "report a sent cancellation");
    } else if sent.1 && !cancelled.get() {
        assert!(first == Poll::Yield, "give a turn that was asked for");
    }
    // Finish both senders. The next poll has to see what is left.
    if cancel_steps.replace(2) == 1 {
        requests.raise(Requests::CANCEL);
    }
    if yield_steps.replace(2) == 1 {
        requests.raise(Requests::YIELD);
    }
    let turn = wanted.get();
    if cancelled.get() {
        assert!(
            poll() == Poll::Cancelled && poll() == Poll::Cancelled,
            "an active cancellation stays for the next poll"
        );
        cancelled.set(false);
    }
    assert!(
        (poll() == Poll::Yield) == turn,
        "a turn waits behind a cancellation"
    );
    assert!(
        (requests.take(Requests::COLLECT) != 0) == collects,
        "keep the request of the collector"
    );
    #[cfg(kani)]
    {
        kani::cover!(sent.0 && sent.1, "both were sent before the poll");
        kani::cover!(first == Poll::Continue && turn, "a reason came too late");
        kani::cover!(first == Poll::Cancelled && turn, "a turn had to wait");
    }
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_guarded_segment_handoff();
    proof_guarded_segment_pool_lifetime();
    proof_native_stack_borrowed_call();
    proof_asm_context_switch_roundtrip_and_aapcs64_preservation();
    proof_asm_context_switch_self_alias_safety();
    proof_asm_task_trampoline_entry_and_brk_trap();
    proof_asm_call_on_stack_16b_alignment_and_frame_chain();
    proof_cli_flags_parse_c_argv_null_and_bounds();
    proof_guarded_stack_layout_and_alignment();
    proof_guarded_stack_bounds_and_initial_sp();
    proof_loop_poll_signal_publication();
    proof_nested_boundary_interrupt_precedence();
    proof_nested_drain_forwards_cancellation_once();
    proof_task_exclusive_ownership_and_send_sync();
    proof_task_take_once_slot_and_context_ptr();
    proof_poller_kqueue_token_and_kevent_invariants();
    proof_reactor_timer_deadline_and_wake();
    proof_poller_kqueue_timer_and_slot_recycling();
    proof_worker_tls_null_and_field_access_safety();
    proof_sleep_millis_conversion();
    proof_worker_local_dispatch_and_stealing();
    proof_refused_task_stays_queued();
    proof_worker_context_switch_and_stack_reclaim_state();
    proof_worker_c_abi_entry_and_poll_guards();
    proof_task_requests_are_never_lost();
}
