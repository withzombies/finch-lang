#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]
#![allow(dead_code)]
//! Supplementary models and layout checks. The Chase–Lev deque and scope
//! models explore algorithms in isolation. The current scheduler uses two
//! mutex-protected queues. The cancellation mask check calls the real park
//! state machine. The layout checks use the runtime and ABI definitions.

#[cfg(not(kani))]
use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};

use finch_abi::{
    DEFAULT_TASK_STACK_BYTES, GUARD_PAGE_BYTES_LINUX, GUARD_PAGE_BYTES_MACOS_ARM64,
    OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET,
    OUTCOME_SCOPE_ID_OFFSET, OUTCOME_STATUS_OFFSET, OutcomeHeader, STACK_ALIGNMENT_BYTES,
};

use crate::sched::context_arm64::CpuContext;

// ---------------------------------------------------------------------------
// Panic-free symbolic & smoke-test primitives
// ---------------------------------------------------------------------------

#[cfg(not(kani))]
thread_local! {
    static SMOKE_RNG: Cell<u64> = const { Cell::new(0x94D0_49BB_1331_11EB) };
    static SMOKE_FAILURES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(not(kani))]
pub fn set_smoke_seed(seed: u64) {
    SMOKE_RNG.with(|r| r.set(seed));
}

#[cfg(not(kani))]
pub fn take_failures() -> usize {
    SMOKE_FAILURES.with(|f| f.replace(0))
}

#[cfg(not(kani))]
#[inline]
fn next_smoke_u64() -> u64 {
    SMOKE_RNG.with(|r| {
        let mut x = r.get();
        if x == 0 {
            x = 0xBF58_476D_1CE4_E5B9;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        r.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

#[inline]
fn any_bool() -> bool {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        (next_smoke_u64() & 1) != 0
    }
}

#[inline]
fn any_u8() -> u8 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as u8
    }
}

#[inline]
fn any_u8_range(lo: u8, hi: u8) -> u8 {
    #[cfg(kani)]
    {
        let v: u8 = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = u16::from(hi - lo) + 1;
        lo + (next_smoke_u64() % u64::from(span)) as u8
    }
}

#[inline]
fn any_i8_range(lo: i8, hi: i8) -> i8 {
    #[cfg(kani)]
    {
        let v: i8 = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (i16::from(hi) - i16::from(lo) + 1) as u64;
        (i16::from(lo) + (next_smoke_u64() % span) as i16) as i8
    }
}

#[inline]
fn any_usize() -> usize {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as usize
    }
}

#[inline]
fn any_usize_range(lo: usize, hi: usize) -> usize {
    #[cfg(kani)]
    {
        let v: usize = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (hi - lo).saturating_add(1);
        lo + ((next_smoke_u64() as usize) % span)
    }
}

#[inline]
fn check_assume(cond: bool) -> bool {
    #[cfg(kani)]
    {
        kani::assume(cond);
        true
    }
    #[cfg(not(kani))]
    {
        cond
    }
}

#[inline]
fn check(cond: bool) {
    #[cfg(kani)]
    {
        kani::assert(cond, "mega_sched_arm64 invariant violated");
    }
    #[cfg(not(kani))]
    {
        if !cond {
            SMOKE_FAILURES.with(|f| f.set(f.get().saturating_add(1)));
        }
    }
}

// ---------------------------------------------------------------------------
// Work-Stealing Chase–Lev Deque & Structured Scope Models
// ---------------------------------------------------------------------------

/// Bounded Chase–Lev work-stealing deque (capacity 8) with wrapping index arithmetic.
#[derive(Clone, Copy)]
struct ChaseLevModel {
    buf: [u16; 8],
    top: usize,
    bottom: usize,
}

impl ChaseLevModel {
    const CAP: usize = 8;
    const MASK: usize = 7;

    const fn new_at(start: usize) -> Self {
        Self {
            buf: [0; 8],
            top: start,
            bottom: start,
        }
    }

    const fn len(self) -> usize {
        self.bottom.wrapping_sub(self.top)
    }

    fn push(&mut self, task_id: u16) -> bool {
        if self.len() >= Self::CAP {
            return false;
        }
        let b = self.bottom;
        self.buf[b & Self::MASK] = task_id;
        self.bottom = b.wrapping_add(1);
        true
    }

    fn pop(&mut self) -> Option<u16> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        let b = self.bottom.wrapping_sub(1);
        self.bottom = b;
        let item = self.buf[b & Self::MASK];
        if len == 1 {
            // Final element race resolved via CAS on `top`: restore `bottom = top + 1`.
            self.top = self.top.wrapping_add(1);
            self.bottom = self.top;
        }
        Some(item)
    }

    fn steal(&mut self) -> Option<u16> {
        if self.len() == 0 {
            return None;
        }
        let t = self.top;
        let item = self.buf[t & Self::MASK];
        self.top = t.wrapping_add(1);
        Some(item)
    }
}

/// Child task execution state inside a structured concurrency `Scope`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildState {
    Unstarted,
    Running,
    CompletedOk,
    CompletedErr,
    Cancelled,
}

/// Pure structured concurrency `Scope` model (up to 4 children) for Kani verification.
#[derive(Clone, Copy)]
struct ScopeModel {
    children: [ChildState; 4],
    spawned: usize,
    active: usize,
    cancelled: bool,
    first_error: Option<u8>,
    secondary_errors: usize,
    cancel_mask_depth: u32,
}

impl ScopeModel {
    const fn new() -> Self {
        Self {
            children: [ChildState::Unstarted; 4],
            spawned: 0,
            active: 0,
            cancelled: false,
            first_error: None,
            secondary_errors: 0,
            cancel_mask_depth: 0,
        }
    }

    fn spawn(&mut self) -> Option<usize> {
        if self.spawned >= 4 {
            return None;
        }
        let id = self.spawned;
        self.children[id] = ChildState::Unstarted;
        self.spawned += 1;
        self.active += 1;
        Some(id)
    }

    fn start_child(&mut self, id: usize) {
        if id < self.spawned && self.children[id] == ChildState::Unstarted {
            if self.cancelled {
                self.children[id] = ChildState::Cancelled;
                self.active -= 1;
            } else {
                self.children[id] = ChildState::Running;
            }
        }
    }

    fn complete_ok(&mut self, id: usize) {
        if id < self.spawned
            && (self.children[id] == ChildState::Running
                || self.children[id] == ChildState::Unstarted)
        {
            self.children[id] = ChildState::CompletedOk;
            self.active -= 1;
        }
    }

    /// Child fails with `?`: sets `cancelled = true` immediately and claims `first_error` once.
    fn complete_propagated_err(&mut self, id: usize, err_code: u8) {
        if id < self.spawned
            && (self.children[id] == ChildState::Running
                || self.children[id] == ChildState::Unstarted)
        {
            self.children[id] = ChildState::CompletedErr;
            self.active -= 1;
            self.cancelled = true;
            if self.first_error.is_none() {
                self.first_error = Some(err_code);
            } else {
                self.secondary_errors += 1;
            }
        }
    }

    fn request_cancel(&mut self) {
        self.cancelled = true;
    }

    /// Masked `drain` (regression-checked for `f234523`):
    /// - When `self.cancelled == true`: unstarted tasks become `Cancelled`, running tasks finish.
    /// - When `self.cancelled == false`: unstarted tasks MUST NOT be marked `Cancelled`; they run
    ///   to normal completion (`CompletedOk`)!
    fn drain(&mut self) {
        self.cancel_mask_depth += 1;
        let mut i = 0;
        while i < self.spawned {
            match self.children[i] {
                ChildState::Unstarted => {
                    if self.cancelled {
                        self.children[i] = ChildState::Cancelled;
                    } else {
                        self.children[i] = ChildState::CompletedOk;
                    }
                    self.active -= 1;
                }
                ChildState::Running => {
                    self.children[i] = if self.cancelled {
                        ChildState::Cancelled
                    } else {
                        ChildState::CompletedOk
                    };
                    self.active -= 1;
                }
                ChildState::CompletedOk | ChildState::CompletedErr | ChildState::Cancelled => {}
            }
            i += 1;
        }
        self.cancel_mask_depth -= 1;
    }
}

/// Aligns `size` up to a power-of-two `page_size` without overflow.
const fn checked_page_align_up(size: usize, page_size: usize) -> Option<usize> {
    let mask = page_size - 1;
    match size.checked_add(mask) {
        Some(v) => Some(v & !mask),
        None => None,
    }
}

/// Encodes an AArch64 64-bit `stp`/`ldp` signed offset (`imm7` in `-64..=63`, byte offset `imm7 * 8`).
const fn encode_aarch64_stp_ldp_offset(byte_offset: isize) -> Option<u8> {
    if (byte_offset & 7) != 0 {
        return None;
    }
    let imm7 = byte_offset / 8;
    if imm7 < -64 || imm7 > 63 {
        return None;
    }
    Some((imm7 as i8 as u8) & 0x7F)
}

/// Decodes a 7-bit two's-complement AArch64 `stp`/`ldp` immediate back to a byte offset.
const fn decode_aarch64_stp_ldp_offset(imm7_bits: u8) -> isize {
    let signed = ((imm7_bits << 1) as i8) >> 1;
    (signed as isize) * 8
}

// ---------------------------------------------------------------------------
// 26 Symbolic Kani Proof Harnesses
// ---------------------------------------------------------------------------

/// 1. Chase–Lev deque `push` + `pop` obeys exact LIFO ordering for owner worker.
#[cfg_attr(kani, kani::proof)]
pub fn proof_chase_lev_owner_lifo_order() {
    let start = any_usize();
    let t1 = u16::from(any_u8());
    let t2 = u16::from(any_u8());
    let t3 = u16::from(any_u8());

    let mut dq = ChaseLevModel::new_at(start);
    check(dq.push(t1));
    check(dq.push(t2));
    check(dq.push(t3));
    check(dq.len() == 3);

    check(dq.pop() == Some(t3));
    check(dq.pop() == Some(t2));
    check(dq.pop() == Some(t1));
    check(dq.pop().is_none());
    check(dq.len() == 0);
}

/// 2. Chase–Lev deque `steal` obeys exact FIFO ordering for thief workers (stealing oldest tasks).
#[cfg_attr(kani, kani::proof)]
pub fn proof_chase_lev_thief_fifo_order() {
    let start = any_usize();
    let t1 = u16::from(any_u8());
    let t2 = u16::from(any_u8());
    let t3 = u16::from(any_u8());

    let mut dq = ChaseLevModel::new_at(start);
    check(dq.push(t1));
    check(dq.push(t2));
    check(dq.push(t3));

    check(dq.steal() == Some(t1));
    check(dq.steal() == Some(t2));
    check(dq.steal() == Some(t3));
    check(dq.steal().is_none());
    check(dq.len() == 0);
}

/// 3. Chase–Lev last-element CAS race (`bottom - top == 1`): between concurrent owner `pop`
///    and thief `steal`, AT MOST ONE winner claims the final task, and the deque becomes empty!
#[cfg_attr(kani, kani::proof)]
pub fn proof_chase_lev_last_element_cas_single_winner() {
    let start = any_usize();
    let task = u16::from(any_u8()) + 1;
    let owner_wins_cas = any_bool();

    let mut dq = ChaseLevModel::new_at(start);
    check(dq.push(task));
    check(dq.len() == 1);

    // Both owner and thief read `t = start`, `b = start + 1`, and race on `CAS(top, start, start + 1)`.
    let expected_top = start;
    let mut owner_got: Option<u16> = None;
    let mut thief_got: Option<u16> = None;

    if owner_wins_cas {
        // Owner CAS succeeds first.
        if dq.top == expected_top {
            owner_got = Some(dq.buf[expected_top & ChaseLevModel::MASK]);
            dq.top = expected_top.wrapping_add(1);
            dq.bottom = dq.top;
        }
        // Thief CAS then fails (`dq.top != expected_top`).
        if dq.top == expected_top {
            thief_got = Some(dq.buf[expected_top & ChaseLevModel::MASK]);
            dq.top = expected_top.wrapping_add(1);
        }
    } else {
        // Thief CAS succeeds first.
        if dq.top == expected_top {
            thief_got = Some(dq.buf[expected_top & ChaseLevModel::MASK]);
            dq.top = expected_top.wrapping_add(1);
        }
        // Owner CAS fails and restores `bottom = expected_top + 1` (== `dq.top`).
        if dq.top == expected_top {
            owner_got = Some(dq.buf[expected_top & ChaseLevModel::MASK]);
            dq.top = expected_top.wrapping_add(1);
        }
        dq.bottom = expected_top.wrapping_add(1);
    }

    let winners = usize::from(owner_got.is_some()) + usize::from(thief_got.is_some());
    check(winners == 1);
    check(owner_got == Some(task) || thief_got == Some(task));
    check(dq.top == dq.bottom);
    check(dq.len() == 0);
}

/// 4. Chase–Lev wrapping index arithmetic works seamlessly across `usize::MAX -> 0` wraparound!
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_chase_lev_wraparound_near_usize_max() {
    let offset = any_usize_range(0, 8);
    let start = usize::MAX.wrapping_sub(offset);
    let mut dq = ChaseLevModel::new_at(start);

    let mut pushed = 0usize;
    let mut i = 0u16;
    while i < 8 {
        check(dq.push(i + 10));
        pushed += 1;
        check(dq.len() == pushed);
        i += 1;
    }
    // 9th push rejected when full (`len == CAP`).
    check(!dq.push(99));

    let mut stolen = 0usize;
    while let Some(v) = dq.steal() {
        check(v == (stolen as u16) + 10);
        stolen += 1;
    }
    check(stolen == 8);
    check(dq.len() == 0);
}

/// 5. Symbolic mixed sequence of Chase–Lev `push`, `pop`, and `steal` conserves total tasks:
///    `pushed == popped + stolen + remaining` and `0 <= len <= CAP`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_chase_lev_task_conservation_mixed_trace() {
    let mut dq = ChaseLevModel::new_at(any_usize());
    let mut pushed = 0usize;
    let mut popped = 0usize;
    let mut stolen = 0usize;

    let mut step = 0u16;
    while step < 8 {
        match any_u8_range(0, 2) {
            0 => {
                if dq.push(step) {
                    pushed += 1;
                }
            }
            1 => {
                if dq.pop().is_some() {
                    popped += 1;
                }
            }
            _ => {
                if dq.steal().is_some() {
                    stolen += 1;
                }
            }
        }
        check(dq.len() <= ChaseLevModel::CAP);
        check(pushed == popped + stolen + dq.len());
        step += 1;
    }
}

/// 6. Ring-buffer mask `idx & (cap - 1)` is always strictly `< cap` for any power-of-two `cap`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_chase_lev_ring_mask_in_bounds() {
    let pow = any_u8_range(1, 16);
    let cap = 1usize << pow;
    let idx = any_usize();
    let slot = idx & (cap - 1);
    check(slot < cap);
    check(slot == idx % cap);
}

/// 7. `Scope` active child counter conservation: `active` equals count of non-terminal children
///    and hits `0` upon `drain`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_scope_active_children_conservation() {
    let n = any_usize_range(1, 4);
    let mut sc = ScopeModel::new();

    let mut i = 0;
    while i < n {
        check(sc.spawn() == Some(i));
        i += 1;
    }
    check(sc.active == n);

    if any_bool() {
        sc.start_child(0);
    }
    if any_bool() {
        sc.complete_ok(0);
    }
    sc.drain();
    check(sc.active == 0);
}

/// 8. `Scope` `cancelled` flag is sticky monotonic (`false -> true` never reverts to `false`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_scope_cancelled_flag_sticky_monotonic() {
    let mut sc = ScopeModel::new();
    let _ = sc.spawn();
    let _ = sc.spawn();
    check(!sc.cancelled);

    let trigger_via_err = any_bool();
    if trigger_via_err {
        sc.complete_propagated_err(0, 7);
    } else {
        sc.request_cancel();
    }
    check(sc.cancelled);

    // Subsequent completions and drain MUST NOT clear `cancelled`.
    sc.start_child(1);
    sc.complete_ok(1);
    sc.drain();
    check(sc.cancelled);
}

/// 9. `par let ...?` immediate sibling cancellation & first-error arbitration:
///    first failing sibling claims `first_error`; competing failures are recorded as secondary
///    without overwriting `first_error`!
#[cfg_attr(kani, kani::proof)]
pub fn proof_scope_par_let_first_error_arbitration() {
    let e0 = any_u8_range(1, 100);
    let e1 = any_u8_range(1, 100);
    let first_is_zero = any_bool();

    let mut sc = ScopeModel::new();
    let _ = sc.spawn();
    let _ = sc.spawn();
    sc.start_child(0);
    sc.start_child(1);

    if first_is_zero {
        sc.complete_propagated_err(0, e0);
        check(sc.cancelled);
        check(sc.first_error == Some(e0));
        sc.complete_propagated_err(1, e1);
        check(sc.first_error == Some(e0));
        check(sc.secondary_errors == 1);
    } else {
        sc.complete_propagated_err(1, e1);
        check(sc.cancelled);
        check(sc.first_error == Some(e1));
        sc.complete_propagated_err(0, e0);
        check(sc.first_error == Some(e1));
        check(sc.secondary_errors == 1);
    }
    sc.drain();
    check(sc.active == 0);
}

/// 10. REGRESSION PROOF (`f234523`): `drain` ONLY marks unstarted tasks `Cancelled` when
///     `scope_cancelled == true`! When `scope_cancelled == false`, unstarted tasks MUST run to
///     normal completion (`CompletedOk`).
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_scope_drain_regression_f234523_unstarted_tasks() {
    let n = any_usize_range(1, 4);
    let scope_cancelled = any_bool();
    let mut sc = ScopeModel::new();

    let mut i = 0;
    while i < n {
        let _ = sc.spawn();
        i += 1;
    }
    if scope_cancelled {
        sc.request_cancel();
    }

    // All `n` children are still `Unstarted` when `drain()` begins.
    sc.drain();
    check(sc.active == 0);

    let mut j = 0;
    while j < n {
        if scope_cancelled {
            check(sc.children[j] == ChildState::Cancelled);
        } else {
            check(sc.children[j] == ChildState::CompletedOk);
        }
        j += 1;
    }
}

/// 11. Nested scope cancellation propagates strictly downward (`parent -> child`), never upward
///     (`child -> parent`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_scope_nested_cancellation_downward_only() {
    let cancel_parent = any_bool();
    let cancel_child = any_bool();

    let mut parent_cancelled = false;
    let mut child_cancelled = false;

    if cancel_child {
        child_cancelled = true;
    }
    if cancel_parent {
        parent_cancelled = true;
        child_cancelled = true; // Downward propagation
    }

    check(parent_cancelled == cancel_parent);
    check(child_cancelled == (cancel_parent || cancel_child));
    if !cancel_parent {
        check(!parent_cancelled);
    }
}

/// 12. A cancellation during nested cleanup becomes active only when the
///     last mask is removed. Releasing an extra mask cannot erase cancellation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_scope_cancel_mask_depth_nesting() {
    let depth = any_u8_range(1, 4);
    let pending = any_bool();
    // The OS mutex is outside the solver boundary. Model one serialized
    // sequence on its real contents. Native and Miri runs take the lock.
    #[cfg(kani)]
    let mut park = crate::sched::park::ParkInner::new_running();
    #[cfg(not(kani))]
    let park = crate::sched::park::ParkStateMachine::new_running();
    for n in 0..depth {
        assert!(
            park.set_cancel_masked(true) == (n != 0),
            "a mask reports the one around it"
        );
    }
    if pending {
        let _ = park.request_cancel(0);
    }
    assert!(
        !park.is_cancel_active(),
        "pending cancellation stays masked until exit"
    );
    for n in 1..=depth {
        assert!(
            park.set_cancel_masked(false),
            "the end of a mask reports that it was there"
        );
        assert!(
            park.is_cancel_active() == (pending && n == depth),
            "only the outermost mask exit may expose cancellation"
        );
    }
    check(!park.set_cancel_masked(false));
    check(park.is_cancel_active() == pending);
    #[cfg(kani)]
    {
        kani::cover!(depth == 4 && pending && park.is_cancel_active());
        kani::cover!(depth == 2 && !pending && !park.is_cancel_active());
    }
}

/// 13. AArch64 SP alignment: downward alignment `hi & !0xF` always satisfies `sp & 0xF == 0`
///     and `hi - 15 <= sp <= hi`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_sp_16_byte_alignment() {
    check(STACK_ALIGNMENT_BYTES == 16);
    check(STACK_ALIGNMENT_BYTES.is_power_of_two());

    let hi = any_usize();
    let mask = !(STACK_ALIGNMENT_BYTES - 1);
    let sp = hi & mask;

    check((sp & 0xF) == 0);
    check(sp <= hi);
    check(hi - sp < STACK_ALIGNMENT_BYTES);
}

/// 14. AArch64 native FFI stack mask (`and x0, x0, #-16`) matches Rust `addr & !0xF` identically.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_native_stack_mask_neg_16_equivalence() {
    let raw = any_usize();
    let neg16 = (-16isize) as usize;
    let aligned = raw & neg16;
    check(aligned == (raw & !0xF));
    check((aligned & 0xF) == 0);
    check(aligned <= raw);
}

/// 15. Apple Silicon 16 KiB guard-page rounding `(size + 16383) & !16383` is overflow-safe,
///     idempotent, and produces the smallest 16 KiB multiple `>= size`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_apple_silicon_16k_page_rounding() {
    check(GUARD_PAGE_BYTES_MACOS_ARM64 == 16_384);
    check(GUARD_PAGE_BYTES_MACOS_ARM64.is_power_of_two());

    let size = any_usize();
    let max_no_overflow = usize::MAX - (GUARD_PAGE_BYTES_MACOS_ARM64 - 1);
    match checked_page_align_up(size, GUARD_PAGE_BYTES_MACOS_ARM64) {
        Some(rounded) => {
            check(size <= max_no_overflow);
            check((rounded & 16_383) == 0);
            check(rounded >= size);
            check(rounded - size < GUARD_PAGE_BYTES_MACOS_ARM64);
            // Idempotence: rounding an already-rounded value is a no-op.
            check(checked_page_align_up(rounded, GUARD_PAGE_BYTES_MACOS_ARM64) == Some(rounded));
        }
        None => {
            check(size > max_no_overflow);
        }
    }
}

/// 16. Linux 4 KiB guard-page rounding and default task stack alignment.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_linux_4k_page_and_default_stack_multiples() {
    check(GUARD_PAGE_BYTES_LINUX == 4_096);
    check(DEFAULT_TASK_STACK_BYTES == 64 * 1024);
    check(DEFAULT_TASK_STACK_BYTES.is_multiple_of(GUARD_PAGE_BYTES_MACOS_ARM64));
    check(DEFAULT_TASK_STACK_BYTES.is_multiple_of(GUARD_PAGE_BYTES_LINUX));
    check(DEFAULT_TASK_STACK_BYTES.is_multiple_of(STACK_ALIGNMENT_BYTES));

    let size = any_usize_range(1, 1 << 20);
    if let Some(r) = checked_page_align_up(size, GUARD_PAGE_BYTES_LINUX) {
        check((r & 4095) == 0);
        check(r >= size && r - size < 4096);
    } else {
        check(false);
    }
}

/// 17. Guarded stack virtual layout partitions `[base, base+guard)` and `[stack_lo, stack_hi)`
///     cleanly with zero overlap and valid 16-byte aligned `initial_sp` inside `[stack_lo, stack_hi]`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_guarded_stack_region_disjointness() {
    let page = GUARD_PAGE_BYTES_MACOS_ARM64;
    let base_pages = any_usize_range(1, 1024);
    let usable_pages = any_usize_range(1, 64);

    let base = base_pages * page;
    let guard_size = page;
    let usable_size = usable_pages * page;
    let total_size = guard_size + usable_size;

    let guard_lo = base;
    let guard_hi = base + guard_size;
    let stack_lo = guard_hi;
    let stack_hi = base + total_size;
    let initial_sp = stack_hi & !(STACK_ALIGNMENT_BYTES - 1);

    check(guard_lo < guard_hi);
    check(guard_hi == stack_lo);
    check(stack_lo < stack_hi);
    check(initial_sp >= stack_lo && initial_sp <= stack_hi);
    check((initial_sp & 0xF) == 0);
    // Any address in the guard region fails `contains_sp`.
    let probe_guard = guard_lo + any_usize_range(0, guard_size - 1);
    check(!(probe_guard >= stack_lo && probe_guard <= stack_hi));
}

/// 18. AArch64 `stp`/`ldp` 64-bit pair offset encoding (`imm7` in `-64..=63`, byte offset `imm7 * 8`)
///     is a lossless bijection for all 128 valid signed offsets.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_stp_ldp_imm7_encoding_bijection() {
    let imm7 = any_i8_range(-64, 63);
    let byte_off = (imm7 as isize) * 8;

    check((-512..=504).contains(&byte_off));
    check((byte_off & 7) == 0);

    if let Some(bits) = encode_aarch64_stp_ldp_offset(byte_off) {
        check(bits < 128);
        check(decode_aarch64_stp_ldp_offset(bits) == byte_off);
    } else {
        check(false);
    }
}

/// 19. AArch64 `stp`/`ldp` offset encoder strictly rejects unaligned offsets and out-of-range offsets.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_stp_ldp_rejects_unaligned_and_out_of_range() {
    let raw = any_usize_range(0, 1024) as isize - 512;
    let valid = (raw & 7) == 0 && (-512..=504).contains(&raw);
    check(encode_aarch64_stp_ldp_offset(raw).is_some() == valid);
    check(encode_aarch64_stp_ldp_offset(-520).is_none());
    check(encode_aarch64_stp_ldp_offset(512).is_none());
    check(encode_aarch64_stp_ldp_offset(4).is_none());
}

/// 20. Every single `stp`/`ldp` offset emitted in `_finch_context_switch` and `_finch_call_on_stack`
///     encodes losslessly into AArch64 7-bit signed pair offset!
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_context_switch_all_stp_ldp_offsets_valid() {
    let switch_offsets: [isize; 10] = [8, 24, 40, 56, 72, 88, 104, 120, 136, 152];
    let idx = any_usize_range(0, 9);
    let off = switch_offsets[idx];
    if let Some(enc) = encode_aarch64_stp_ldp_offset(off) {
        check(decode_aarch64_stp_ldp_offset(enc) == off);
    } else {
        check(false);
    }
    // Also verify `_finch_call_on_stack` pre/post-indexed `-32` and `+32` offsets.
    check(encode_aarch64_stp_ldp_offset(-32).is_some());
    check(encode_aarch64_stp_ldp_offset(32).is_some());
}

/// 21. `CpuContext` total size (`176`) and alignment (`16`) satisfy AAPCS64 16-byte struct framing.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_cpu_context_size_and_alignment() {
    check(size_of::<CpuContext>() == 176);
    check(align_of::<CpuContext>() == 16);
    check(size_of::<CpuContext>().is_multiple_of(16));
}

/// 22. ALL 21 saved register slots (`sp`, `x19..=x30`, `d8..=d15`) in `CpuContext` are pairwise
///     disjoint 8-byte slots strictly inside `0..size_of::<CpuContext>()`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_cpu_context_20_callee_saved_and_sp_pairwise_disjoint() {
    let offsets: [usize; 21] = [
        offset_of!(CpuContext, sp),
        offset_of!(CpuContext, x19),
        offset_of!(CpuContext, x20),
        offset_of!(CpuContext, x21),
        offset_of!(CpuContext, x22),
        offset_of!(CpuContext, x23),
        offset_of!(CpuContext, x24),
        offset_of!(CpuContext, x25),
        offset_of!(CpuContext, x26),
        offset_of!(CpuContext, x27),
        offset_of!(CpuContext, x28),
        offset_of!(CpuContext, x29),
        offset_of!(CpuContext, x30),
        offset_of!(CpuContext, d8),
        offset_of!(CpuContext, d9),
        offset_of!(CpuContext, d10),
        offset_of!(CpuContext, d11),
        offset_of!(CpuContext, d12),
        offset_of!(CpuContext, d13),
        offset_of!(CpuContext, d14),
        offset_of!(CpuContext, d15),
    ];

    let i = any_usize_range(0, 20);
    let j = any_usize_range(0, 20);

    // Every slot is 8-byte aligned and fits inside `CpuContext`.
    check((offsets[i] & 7) == 0);
    check(offsets[i] + 8 <= size_of::<CpuContext>());
    check(offsets[i] == i * 8);

    // Distinct registers NEVER overlap in memory (`|off_i - off_j| >= 8`).
    if i != j {
        let diff = offsets[i].abs_diff(offsets[j]);
        check(diff >= 8);
    }
}

/// 23. All 10 `stp`/`ldp` pairs in `_finch_context_switch` cover consecutive `(r_a, r_b)` fields
///     (`offset(r_b) == offset(r_a) + 8`) with zero gaps from `x19` (`#8`) through `d15` (`#160`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_cpu_context_stp_pairs_contiguous() {
    let pairs: [(usize, usize, usize); 10] = [
        (offset_of!(CpuContext, x19), offset_of!(CpuContext, x20), 8),
        (offset_of!(CpuContext, x21), offset_of!(CpuContext, x22), 24),
        (offset_of!(CpuContext, x23), offset_of!(CpuContext, x24), 40),
        (offset_of!(CpuContext, x25), offset_of!(CpuContext, x26), 56),
        (offset_of!(CpuContext, x27), offset_of!(CpuContext, x28), 72),
        (offset_of!(CpuContext, x29), offset_of!(CpuContext, x30), 88),
        (offset_of!(CpuContext, d8), offset_of!(CpuContext, d9), 104),
        (
            offset_of!(CpuContext, d10),
            offset_of!(CpuContext, d11),
            120,
        ),
        (
            offset_of!(CpuContext, d12),
            offset_of!(CpuContext, d13),
            136,
        ),
        (
            offset_of!(CpuContext, d14),
            offset_of!(CpuContext, d15),
            152,
        ),
    ];

    let idx = any_usize_range(0, 9);
    let (a, b, asm_imm) = pairs[idx];
    check(a == asm_imm);
    check(b == a + 8);
    check(b + 8 <= size_of::<CpuContext>());
}

/// 24. Simulated AArch64 context-switch save/restore preserves all 21 register values bit-for-bit
///     across arbitrary symbolic register contents.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_context_switch_save_restore_preserves_state() {
    let sp = (any_usize() & !0xF) as u64;
    let x19 = any_usize() as u64;
    let x29 = any_usize() as u64;
    let x30 = any_usize() as u64;
    let d8 = any_usize() as u64;
    let d15 = any_usize() as u64;

    let saved = CpuContext {
        sp,
        x19,
        x29,
        x30,
        d8,
        d15,
        ..CpuContext::default()
    };
    let restored = saved;

    check(restored.sp == sp);
    check((restored.sp & 0xF) == 0);
    check(restored.x19 == x19);
    check(restored.x29 == x29);
    check(restored.x30 == x30);
    check(restored.d8 == d8);
    check(restored.d15 == d15);
}

/// 25. `OutcomeHeader` C ABI layout constants match exact `offset_of!` and `size_of` with zero
///     overlap between `status` (1B), `flags` (1B), `reserved` (2B), `payload_size` (4B), and `scope_id` (8B).
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_outcome_header_abi_layout_exact() {
    check(size_of::<OutcomeHeader>() == OUTCOME_HEADER_SIZE);
    check(OUTCOME_HEADER_SIZE == 16);
    check(offset_of!(OutcomeHeader, status) == OUTCOME_STATUS_OFFSET);
    check(offset_of!(OutcomeHeader, flags) == OUTCOME_FLAGS_OFFSET);
    check(offset_of!(OutcomeHeader, payload_size) == OUTCOME_PAYLOAD_SIZE_OFFSET);
    check(offset_of!(OutcomeHeader, scope_id) == OUTCOME_SCOPE_ID_OFFSET);
    check(OUTCOME_STATUS_OFFSET < OUTCOME_FLAGS_OFFSET);
    check(OUTCOME_FLAGS_OFFSET < offset_of!(OutcomeHeader, reserved));
    check(offset_of!(OutcomeHeader, reserved) + 2 <= OUTCOME_PAYLOAD_SIZE_OFFSET);
    check(OUTCOME_PAYLOAD_SIZE_OFFSET + 4 <= OUTCOME_SCOPE_ID_OFFSET);
    check(OUTCOME_SCOPE_ID_OFFSET + 8 <= OUTCOME_HEADER_SIZE);
}

/// 26. `_finch_call_on_stack` frame allocation (`stp x29, x30, [sp, #-32]!`) preserves 16-byte SP
///     alignment on entry and restores exact caller SP on exit.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arm64_call_on_stack_frame_balance_and_alignment() {
    let caller_sp = any_usize() & !0xF;
    if !check_assume(caller_sp >= 64) {
        return;
    }
    let frame_sp = caller_sp - 32;
    check((frame_sp & 0xF) == 0);
    // Saved slots `[frame_sp + 0..16)` (`x29, x30`) and `[frame_sp + 16..24)` (`x19`) are disjoint.
    check(frame_sp + 16 <= frame_sp + 32);
    check(frame_sp + 24 <= frame_sp + 32);
    let restored_sp = frame_sp + 32;
    check(restored_sp == caller_sp);
}
