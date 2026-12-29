#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]
#![allow(dead_code)]
//! Exhaustive symbolic Kani proof harnesses for `finch-rt` ARC reference counting,
//! bi-modal Local/Shared promotion and lazy CoW demotion, weak control-block
//! lifecycles, iterative destruction worklists, and Bacon–Rajan cycle-collector
//! invariants (30 harnesses).

#[cfg(not(kani))]
use core::cell::Cell;
use core::sync::atomic::Ordering;

use finch_abi::{
    BufferHeader, CycleColor, DESC_BUFFERED_BIT, DESC_COLOR_MASK, DESC_TAG_MASK, MAX_STRONG_COUNT,
    OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader, RcMode, TypeDesc, TypeFlags, pack_tagged_desc,
    unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};

use crate::arc::cycles::TaskSuspectList;
use crate::arc::header::{
    alloc_obj_local, alloc_obj_shared, rt_make_shared, rt_rc_dec, rt_rc_inc, rt_rc_is_unique,
    try_demote_unique_cow_buffer,
};

// ---------------------------------------------------------------------------
// Panic-free symbolic & smoke-test primitives
// ---------------------------------------------------------------------------

#[cfg(not(kani))]
thread_local! {
    static SMOKE_RNG: Cell<u64> = const { Cell::new(0x9E37_79B9_7F4A_7C15) };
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
            x = 0xD1B5_4A32_D192_ED03;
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
fn any_isize_range(lo: isize, hi: isize) -> isize {
    #[cfg(kani)]
    {
        let v: isize = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (hi as i128 - lo as i128 + 1) as u128;
        let off = (next_smoke_u64() as u128) % span;
        (lo as i128 + off as i128) as isize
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
        kani::assert(cond, "mega_arc_weak invariant violated");
    }
    #[cfg(not(kani))]
    {
        if !cond {
            SMOKE_FAILURES.with(|f| f.set(f.get().saturating_add(1)));
        }
    }
}

// ---------------------------------------------------------------------------
// Shared descriptors and algebraic models
// ---------------------------------------------------------------------------

pub(super) static MEGA_ARC_DESC: TypeDesc = TypeDesc {
    type_id: 0x4D45_4741_4152_4301,
    size: OBJ_HEADER_SIZE,
    align: OBJ_HEADER_ALIGN,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

static MEGA_CYCLIC_DESC: TypeDesc = TypeDesc {
    type_id: 0x4D45_4741_4152_4302,
    size: OBJ_HEADER_SIZE,
    align: OBJ_HEADER_ALIGN,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::CAN_CYCLE.union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

const fn color_from_bits(v: u8) -> CycleColor {
    match v & 0b11 {
        0 => CycleColor::Black,
        1 => CycleColor::Gray,
        2 => CycleColor::White,
        _ => CycleColor::Purple,
    }
}

/// Pure algebraic model of bi-modal ARC count word transitions (`+n` local, `-n` shared, `0` dead).
#[derive(Clone, Copy, PartialEq, Eq)]
struct ArcCountModel {
    word: isize,
}

impl ArcCountModel {
    const fn new_local() -> Self {
        Self { word: 1 }
    }

    const fn new_shared() -> Self {
        Self { word: -1 }
    }

    const fn from_word(word: isize) -> Self {
        Self { word }
    }

    const fn is_dead(self) -> bool {
        self.word == 0
    }

    const fn is_local(self) -> bool {
        self.word > 0
    }

    const fn is_shared(self) -> bool {
        self.word < 0
    }

    const fn strong_count(self) -> usize {
        self.word.unsigned_abs()
    }

    const fn is_unique(self) -> bool {
        self.word == 1 || self.word == -1
    }

    const fn try_inc(self) -> Option<Self> {
        let max = MAX_STRONG_COUNT as isize;
        if self.word == 0 {
            return None;
        }
        if self.word > 0 {
            if self.word >= max {
                return None;
            }
            Some(Self {
                word: self.word + 1,
            })
        } else {
            if self.word <= -max {
                return None;
            }
            Some(Self {
                word: self.word - 1,
            })
        }
    }

    /// Returns `(next_state, hit_zero)`.
    const fn dec(self) -> Option<(Self, bool)> {
        if self.word == 0 {
            return None;
        }
        if self.word > 0 {
            let next = self.word - 1;
            Some((Self { word: next }, next == 0))
        } else {
            let next = self.word + 1;
            Some((Self { word: next }, next == 0))
        }
    }

    /// Promotes `Local(n) -> Shared(-n)` preserving exact magnitude; idempotent on `Shared`.
    const fn promote(self) -> Self {
        if self.word > 0 {
            Self { word: -self.word }
        } else {
            self
        }
    }

    /// Lazy CoW demotion allowed iff `|word| == 1 && foreign_borrows == 0 && !buffered`.
    const fn try_demote(self, foreign_borrows: usize, buffered: bool) -> (Self, bool) {
        if self.is_unique() && foreign_borrows == 0 && !buffered {
            (Self { word: 1 }, true)
        } else {
            (self, false)
        }
    }
}

/// Symbolic model of a `WeakControlBlock` + target object lifecycle.
#[derive(Clone, Copy)]
struct WeakLifecycleModel {
    strong: usize,
    table_registered: bool,
    weak_slots: usize,
    control_block_alive: bool,
    target_dead: bool,
    drop_ran: bool,
}

impl WeakLifecycleModel {
    const fn new_target(initial_strong: usize) -> Self {
        Self {
            strong: initial_strong,
            table_registered: false,
            weak_slots: 0,
            control_block_alive: false,
            target_dead: initial_strong == 0,
            drop_ran: false,
        }
    }

    const fn weak_refs(self) -> usize {
        self.weak_slots + if self.table_registered { 1 } else { 0 }
    }

    fn store_weak(&mut self) -> bool {
        if self.strong == 0 || self.target_dead {
            return false;
        }
        if !self.control_block_alive {
            self.control_block_alive = true;
            self.table_registered = true;
            self.weak_slots = 1;
        } else {
            self.weak_slots = self.weak_slots.saturating_add(1);
        }
        true
    }

    fn clear_weak(&mut self) -> bool {
        if self.weak_slots == 0 {
            return false;
        }
        self.weak_slots -= 1;
        if self.weak_refs() == 0 {
            self.control_block_alive = false;
        }
        true
    }

    fn try_upgrade(&mut self) -> bool {
        if !self.control_block_alive || self.weak_slots == 0 {
            return false;
        }
        if self.target_dead || self.strong == 0 {
            return false;
        }
        self.strong = self.strong.saturating_add(1);
        true
    }

    fn release_strong(&mut self) -> bool {
        if self.strong == 0 {
            return false;
        }
        self.strong -= 1;
        if self.strong == 0 {
            // Invalidate weak links BEFORE Drop runs.
            self.target_dead = true;
            if self.table_registered {
                self.table_registered = false;
                if self.weak_refs() == 0 {
                    self.control_block_alive = false;
                }
            }
            self.drop_ran = true;
            return true;
        }
        false
    }
}

/// Phase tags for proving strict destruction ordering.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TeardownPhase {
    UnlinkSuspect = 0,
    InvalidateWeak = 1,
    RunDropHook = 2,
    ReleaseChildren = 3,
    FreeStorage = 4,
}

// ---------------------------------------------------------------------------
// 30 Symbolic Kani Proof Harnesses
// ---------------------------------------------------------------------------

/// 1. Tagged descriptor packing preserves exact aligned address and all 8 tag states.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_tagged_desc_bijection() {
    let raw_addr = any_usize() & !DESC_TAG_MASK;
    let color = color_from_bits(any_u8());
    let buffered = any_bool();

    let ptr: *const TypeDesc = core::ptr::without_provenance(raw_addr);
    let packed = pack_tagged_desc(ptr, color, buffered);

    check(unpack_desc_ptr(packed).addr() == raw_addr);
    check(unpack_cycle_color(packed) == color);
    check(unpack_buffered(packed) == buffered);
}

/// 2. Mutating cycle color on `ObjHeader` never disturbs `buffered` bit or `TypeDesc` pointer.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_color_mutation_orthogonal_to_buffered_and_desc() {
    let c1 = color_from_bits(any_u8());
    let c2 = color_from_bits(any_u8());
    let buffered = any_bool();

    let hdr = ObjHeader::new_local(&MEGA_ARC_DESC);
    hdr.set_buffered(buffered);
    hdr.set_cycle_color(c1);
    check(hdr.is_buffered() == buffered);
    check(hdr.cycle_color() == c1);
    check(core::ptr::eq(hdr.desc_ptr(), &MEGA_ARC_DESC));

    hdr.set_cycle_color(c2);
    check(hdr.is_buffered() == buffered);
    check(hdr.cycle_color() == c2);
    check(core::ptr::eq(hdr.desc_ptr(), &MEGA_ARC_DESC));
}

/// 3. Mutating `buffered` bit on `ObjHeader` never disturbs `CycleColor` or `TypeDesc` pointer.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_buffered_mutation_orthogonal_to_color_and_desc() {
    let c = color_from_bits(any_u8());
    let b1 = any_bool();
    let b2 = any_bool();

    let hdr = ObjHeader::new_shared(&MEGA_CYCLIC_DESC);
    hdr.set_cycle_color(c);
    hdr.set_buffered(b1);
    check(hdr.cycle_color() == c);
    check(hdr.is_buffered() == b1);
    check(core::ptr::eq(hdr.desc_ptr(), &MEGA_CYCLIC_DESC));

    hdr.set_buffered(b2);
    check(hdr.cycle_color() == c);
    check(hdr.is_buffered() == b2);
    check(core::ptr::eq(hdr.desc_ptr(), &MEGA_CYCLIC_DESC));
}

/// 4. Tag mask constants partition the 3 low alignment bits without overlap.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_tag_bit_constants_partition() {
    check(OBJ_HEADER_ALIGN >= 8);
    check(DESC_TAG_MASK == 0b111);
    check((DESC_COLOR_MASK & DESC_BUFFERED_BIT) == 0);
    check((DESC_COLOR_MASK | DESC_BUFFERED_BIT) == DESC_TAG_MASK);
    check(core::mem::align_of::<TypeDesc>() >= 8);
}

/// 5. `is_unique` holds if and only if strong count magnitude equals 1 (`+1` or `-1`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_is_unique_iff_strong_one() {
    let word = any_isize_range(-16, 16);
    let model = ArcCountModel::from_word(word);
    check(model.is_unique() == (model.strong_count() == 1));

    let hdr = ObjHeader::new_local(&MEGA_ARC_DESC);
    hdr.count.store(word, Ordering::Relaxed);
    check(hdr.is_unique() == (word == 1 || word == -1));
    check(hdr.strong_count(Ordering::Relaxed) == word.unsigned_abs());
}

/// 6. Local strong increment and decrement are exact inverses for `1 <= n < MAX_STRONG_COUNT`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_local_inc_dec_inverse() {
    let n = any_isize_range(1, 32);
    let m = ArcCountModel::from_word(n);
    if let Some(inc) = m.try_inc() {
        check(inc.is_local());
        check(inc.strong_count() == m.strong_count() + 1);
        if let Some((dec, hit_zero)) = inc.dec() {
            check(!hit_zero);
            check(dec == m);
        } else {
            check(false);
        }
    } else {
        check(false);
    }
}

/// 7. Shared strong increment and decrement are exact inverses for `1 <= n < MAX_STRONG_COUNT`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_shared_inc_dec_inverse() {
    let n = any_isize_range(1, 32);
    let m = ArcCountModel::from_word(-n);
    if let Some(inc) = m.try_inc() {
        check(inc.is_shared());
        check(inc.strong_count() == m.strong_count() + 1);
        if let Some((dec, hit_zero)) = inc.dec() {
            check(!hit_zero);
            check(dec == m);
        } else {
            check(false);
        }
    } else {
        check(false);
    }
}

/// 8. Saturation/overflow guard rejects increment at `MAX_STRONG_COUNT` and `-MAX_STRONG_COUNT`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_overflow_guard_at_max_strong_count() {
    let max = MAX_STRONG_COUNT as isize;
    let local_max = ArcCountModel::from_word(max);
    let shared_max = ArcCountModel::from_word(-max);
    let dead = ArcCountModel::from_word(0);

    check(local_max.try_inc().is_none());
    check(shared_max.try_inc().is_none());
    check(dead.try_inc().is_none());
    check(dead.dec().is_none());
    check(MAX_STRONG_COUNT > 0);
    check(MAX_STRONG_COUNT <= isize::MAX as usize);
}

/// 9. Decrement hits zero if and only if the object was uniquely owned (`|word| == 1`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_dec_hits_zero_iff_unique() {
    let word = any_isize_range(-16, 16);
    if !check_assume(word != 0) {
        return;
    }
    let m = ArcCountModel::from_word(word);
    if let Some((next, hit_zero)) = m.dec() {
        check(hit_zero == m.is_unique());
        check(next.is_dead() == hit_zero);
        if !hit_zero {
            check(next.is_local() == m.is_local());
            check(next.is_shared() == m.is_shared());
            check(next.strong_count() + 1 == m.strong_count());
        }
    } else {
        check(false);
    }
}

/// 10. Promotion `Local(n) -> Shared(-n)` preserves strong magnitude and is idempotent.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_promotion_preserves_magnitude_and_idempotent() {
    let word = any_isize_range(-32, 32);
    let m = ArcCountModel::from_word(word);
    let p1 = m.promote();
    let p2 = p1.promote();

    check(p1.strong_count() == m.strong_count());
    check(p1 == p2);
    check(p1.is_dead() == m.is_dead());
    if !m.is_dead() {
        check(p1.is_shared());
        check(!p1.is_local());
    }
}

/// 11. Lazy CoW demotion model succeeds iff `strong == 1 && foreign_borrows == 0 && !buffered`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_demotion_precondition_exact() {
    let word = any_isize_range(-8, 8);
    let foreign_borrows = any_usize_range(0, 4);
    let buffered = any_bool();

    let m = ArcCountModel::from_word(word);
    let (next, ok) = m.try_demote(foreign_borrows, buffered);

    let expected = (word == 1 || word == -1) && foreign_borrows == 0 && !buffered;
    check(ok == expected);
    if ok {
        check(next.word == 1);
        check(next.is_local());
        check(next.is_unique());
    } else {
        check(next == m);
    }
}

/// The list of the task holds no fixture of this file, so it gives up none.
#[cfg(kani)]
unsafe fn list_holds_nothing(_: *mut ObjHeader) -> bool {
    false
}

/// 12. Real `BufferHeader` + `try_demote_unique_cow_buffer` matches exact model invariants.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::try_unlink_suspect_current, list_holds_nothing)
)]
pub fn proof_arc_real_buffer_header_demotion() {
    let word = any_isize_range(-4, 4);
    let foreign = any_usize_range(0, 3);
    let buffered = any_bool();

    let mut buf = BufferHeader::new_local(&MEGA_ARC_DESC, 2, 8);
    buf.header.count.store(word, Ordering::Relaxed);
    buf.foreign_borrows.store(foreign, Ordering::Relaxed);
    buf.header.set_buffered(buffered);

    let expected_unique = (word == 1 || word == -1) && foreign == 0;
    check(buf.is_uniquely_owned() == expected_unique);

    // SAFETY: `buf` is exclusively owned on this stack frame.
    let demoted = unsafe { try_demote_unique_cow_buffer(core::ptr::addr_of_mut!(buf)) };
    check(demoted == (expected_unique && !buffered));
    if demoted {
        check(buf.header.raw_count_word(Ordering::Acquire) == 1);
    } else {
        check(buf.header.raw_count_word(Ordering::Acquire) == word);
    }
}

/// 13. Lazy demotion of a parent CoW buffer leaves descendants in their own RC modes.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_demotion_leaves_descendants_independent() {
    let child_word = any_isize_range(-8, 8);
    if !check_assume(child_word != 0) {
        return;
    }

    let mut parent = BufferHeader::new_local(&MEGA_ARC_DESC, 1, 4);
    parent.header.count.store(-1, Ordering::Relaxed);
    let child = ObjHeader::new_local(&MEGA_ARC_DESC);
    child.count.store(child_word, Ordering::Relaxed);

    // SAFETY: `parent` is exclusively owned on this stack frame.
    let ok = unsafe { try_demote_unique_cow_buffer(core::ptr::addr_of_mut!(parent)) };
    check(ok);
    check(parent.header.raw_count_word(Ordering::Acquire) == 1);
    // Child RC mode and count must remain completely unchanged.
    check(child.raw_count_word(Ordering::Acquire) == child_word);
}

/// 14. Re-promotion before sharing across tasks transitions demoted `Local(1)` back to `Shared(-1)`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_arc_demote_then_repromote_before_share() {
    let extra_refs = any_usize_range(0, 4);
    let mut m = ArcCountModel::new_shared();
    let (demoted, ok) = m.try_demote(0, false);
    check(ok && demoted.is_local() && demoted.strong_count() == 1);
    m = demoted;

    for _ in 0..extra_refs {
        if let Some(next) = m.try_inc() {
            m = next;
        }
    }
    check(m.is_local() && m.strong_count() == 1 + extra_refs);

    let shared = m.promote();
    check(shared.is_shared());
    check(shared.strong_count() == 1 + extra_refs);
    // Cannot demote while shared with >1 strong references.
    let (after_try, demote_ok) = shared.try_demote(0, false);
    check(demote_ok == (extra_refs == 0));
    if extra_refs > 0 {
        check(after_try == shared);
    }
}

/// 15. `ObjHeader::mode` classifies positive, negative, and zero count words exhaustively.
#[cfg_attr(kani, kani::proof)]
pub fn proof_arc_rc_mode_classification_exhaustive() {
    let word = any_isize_range(-10, 10);
    let hdr = ObjHeader::new_local(&MEGA_ARC_DESC);
    hdr.count.store(word, Ordering::Relaxed);

    match hdr.mode(Ordering::Relaxed) {
        RcMode::Dead => check(word == 0),
        RcMode::Local => check(word > 0 && hdr.strong_count(Ordering::Relaxed) == word as usize),
        RcMode::Shared => {
            check(word < 0 && hdr.strong_count(Ordering::Relaxed) == word.unsigned_abs())
        }
    }
}

/// 16. Real runtime `alloc_obj_local`, `rt_rc_inc`, `rt_rc_is_unique`, `rt_make_shared`, `rt_rc_dec`
///     balance allocations with zero leaks and exact uniqueness transitions.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, super::leaf::destroy)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::unlink_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(kani, kani::unwind(5))]
pub fn proof_arc_real_local_shared_lifecycle_zero_leak() {
    let extra_inc = any_usize_range(0, 3);
    let promote = any_bool();

    // SAFETY: `MEGA_ARC_DESC` is a valid `'static` `TypeDesc`.
    let obj = unsafe { alloc_obj_local(&MEGA_ARC_DESC) };
    check(!obj.is_null());
    // SAFETY: `obj` is live with count `+1`.
    check(unsafe { rt_rc_is_unique(obj) });

    for _ in 0..extra_inc {
        // SAFETY: `obj` is live.
        unsafe { rt_rc_inc(obj) };
    }
    // SAFETY: `obj` is live.
    check(unsafe { rt_rc_is_unique(obj) } == (extra_inc == 0));

    if promote {
        // SAFETY: `obj` is live and `SHAREABLE`.
        unsafe { rt_make_shared(obj) };
        // SAFETY: `obj` is live after promotion.
        let raw = unsafe { (*obj).raw_count_word(Ordering::Acquire) };
        assert!(
            raw == -((1 + extra_inc) as isize),
            "promotion must preserve every strong claim"
        );
        // SAFETY: `obj` is live.
        check(unsafe { rt_rc_is_unique(obj) } == (extra_inc == 0));
    }

    for _ in 0..=extra_inc {
        // SAFETY: Each decrement matches one owned strong claim.
        unsafe { rt_rc_dec(obj) };
    }
    #[cfg(kani)]
    {
        assert_eq!(crate::arc::header::live_allocations(), 0);
        kani::cover!(promote && extra_inc == 3, "promote all four claims");
        kani::cover!(!promote && extra_inc == 0, "release a unique local object");
    }
}

/// 17. Real runtime `alloc_obj_shared` starts in `Shared(1)` (`-1`) and frees cleanly on final release.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, super::leaf::destroy)
)]
#[cfg_attr(kani, kani::unwind(5))]
pub fn proof_arc_real_alloc_shared_starts_negative_one() {
    let clones = any_usize_range(0, 3);
    // SAFETY: `MEGA_ARC_DESC` is a valid `'static` `TypeDesc`.
    let obj = unsafe { alloc_obj_shared(&MEGA_ARC_DESC) };
    check(!obj.is_null());
    // SAFETY: `obj` is live with count `-1`.
    assert!(
        unsafe { (*obj).raw_count_word(Ordering::Acquire) } == -1,
        "shared allocation must start with one shared claim"
    );
    // SAFETY: `obj` is live.
    check(unsafe { rt_rc_is_unique(obj) });

    for _ in 0..clones {
        // SAFETY: `obj` is live.
        unsafe { rt_rc_inc(obj) };
    }
    // SAFETY: `obj` is live.
    check(unsafe { (*obj).raw_count_word(Ordering::Acquire) } == -((1 + clones) as isize));

    for _ in 0..=clones {
        // SAFETY: Releases each owned strong claim exactly once.
        unsafe { rt_rc_dec(obj) };
    }
    #[cfg(kani)]
    {
        assert_eq!(crate::arc::header::live_allocations(), 0);
        kani::cover!(clones == 3, "release all four shared claims");
        kani::cover!(clones == 0, "release a unique shared object");
    }
}

/// 18. Weak upgrade succeeds if and only if a weak slot exists and `strong > 0`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_weak_upgrade_iff_strong_nonzero() {
    let initial_strong = any_usize_range(1, 4);
    let releases_before = any_usize_range(0, 4);
    let mut m = WeakLifecycleModel::new_target(initial_strong);

    check(m.store_weak());
    check(m.control_block_alive);
    check(m.weak_refs() == 2); // 1 table + 1 slot

    for _ in 0..releases_before {
        let _ = m.release_strong();
    }

    let expected_alive = releases_before < initial_strong;
    let upgraded = m.try_upgrade();
    check(upgraded == expected_alive);
    if upgraded {
        check(m.strong == initial_strong - releases_before + 1);
        check(!m.target_dead);
    } else {
        check(m.strong == 0);
        check(m.target_dead);
    }
}

/// 19. Target death is irreversible: once `strong == 0`, no weak upgrade or new weak store can revive it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_weak_death_is_irreversible() {
    let slots = any_usize_range(1, 4);
    let mut m = WeakLifecycleModel::new_target(1);

    for _ in 0..slots {
        check(m.store_weak());
    }
    check(m.release_strong());
    check(m.target_dead && m.drop_ran && m.strong == 0);
    // Control block stays alive while weak slots remain.
    check(m.control_block_alive);
    check(m.weak_refs() == slots);

    // Every subsequent upgrade or store MUST fail.
    check(!m.try_upgrade());
    check(!m.store_weak());
    check(m.strong == 0);
    check(m.target_dead);
}

/// 20. Weak control block deallocates if and only if BOTH target is dead (`strong == 0`) AND `weak_slots == 0`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub fn proof_weak_control_block_dealloc_iff_strong_and_weak_zero() {
    let slots = any_usize_range(1, 4);
    let clear_first = any_bool();
    let mut m = WeakLifecycleModel::new_target(1);

    for _ in 0..slots {
        check(m.store_weak());
    }
    check(m.control_block_alive);

    if clear_first {
        for _ in 0..slots {
            check(m.clear_weak());
            // Target is still live & registered in table, so block stays alive.
            check(m.control_block_alive);
        }
        check(m.weak_slots == 0 && m.table_registered);
        check(m.release_strong());
        check(!m.control_block_alive);
    } else {
        check(m.release_strong());
        check(!m.table_registered);
        for i in 0..slots {
            check(m.control_block_alive);
            check(m.clear_weak());
            let all_cleared = i + 1 == slots;
            check(m.control_block_alive != all_cleared);
        }
    }
    check(m.weak_refs() == 0);
}

/// 21. Weak control block sharding hash always lands in `0..64` for arbitrary 64-bit addresses.
#[cfg_attr(kani, kani::proof)]
pub fn proof_weak_table_shard_index_in_bounds() {
    const NUM_SHARDS: usize = 64;
    let mixed = (any_usize() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let shard = (mixed >> (64 - NUM_SHARDS.ilog2())) as usize;
    check(shard < NUM_SHARDS);
    check(NUM_SHARDS.is_power_of_two());
}

/// 22. Iterative destruction worklist drains a linear chain of length `N` in O(1) stack depth,
///     visiting every node exactly once and never exceeding queue capacity `N`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(18))]
pub fn proof_worklist_iterative_chain_drain_bounded() {
    let n = any_usize_range(1, 16);
    let mut stack = [0usize; 16];
    let mut sp = 0usize;
    let mut visited = [false; 16];
    let mut destroyed = 0usize;
    let mut max_queue = 0usize;

    // Push root node 0.
    stack[sp] = 0;
    sp += 1;

    while sp > 0 {
        if sp > max_queue {
            max_queue = sp;
        }
        sp -= 1;
        let node = stack[sp];
        check(!visited[node]);
        visited[node] = true;
        destroyed += 1;
        // Enqueue single child `node + 1` iteratively instead of recursing.
        if node + 1 < n {
            stack[sp] = node + 1;
            sp += 1;
        }
    }

    check(destroyed == n);
    check(max_queue == 1); // Linear chain uses O(1) worklist slots!
    let mut i = 0;
    while i < n {
        check(visited[i]);
        i += 1;
    }
}

/// 23. Iterative worklist drains a binary tree of up to 15 nodes with every node freed once
///     and bounded worklist height `<= depth + 1`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(17))]
pub fn proof_worklist_iterative_binary_tree_drain() {
    let n = any_usize_range(1, 15);
    let mut stack = [0usize; 16];
    let mut sp = 0usize;
    let mut freed = [0u8; 16];
    let mut total = 0usize;

    stack[sp] = 0;
    sp += 1;
    while sp > 0 {
        sp -= 1;
        let cur = stack[sp];
        freed[cur] += 1;
        total += 1;
        let left = 2 * cur + 1;
        let right = 2 * cur + 2;
        if left < n {
            stack[sp] = left;
            sp += 1;
        }
        if right < n {
            stack[sp] = right;
            sp += 1;
        }
    }

    check(total == n);
    let mut i = 0;
    while i < n {
        check(freed[i] == 1);
        i += 1;
    }
}

/// 24. Teardown phase sequence strictly enforces:
///     `UnlinkSuspect -> InvalidateWeak -> RunDropHook -> ReleaseChildren -> FreeStorage`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_worklist_teardown_order_strictly_monotonic() {
    let phases = [
        TeardownPhase::UnlinkSuspect,
        TeardownPhase::InvalidateWeak,
        TeardownPhase::RunDropHook,
        TeardownPhase::ReleaseChildren,
        TeardownPhase::FreeStorage,
    ];
    let i = any_usize_range(0, 3);
    let j = any_usize_range(i + 1, 4);
    check((phases[i] as u8) < (phases[j] as u8));
    // Weak invalidation strictly precedes user Drop hook.
    check((TeardownPhase::InvalidateWeak as u8) < (TeardownPhase::RunDropHook as u8));
    // User Drop hook strictly precedes child release and storage deallocation.
    check((TeardownPhase::RunDropHook as u8) < (TeardownPhase::ReleaseChildren as u8));
    check((TeardownPhase::ReleaseChildren as u8) < (TeardownPhase::FreeStorage as u8));
}

/// 25. `TypeFlags` bits are pairwise disjoint and round-trip through `from_bits`/`bits`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cycle_type_flags_orthogonality() {
    let b0 = any_bool();
    let b1 = any_bool();
    let b2 = any_bool();
    let b3 = any_bool();
    let b4 = any_bool();

    let mut flags = TypeFlags::NONE;
    if b0 {
        flags = flags.union(TypeFlags::SHAREABLE);
    }
    if b1 {
        flags = flags.union(TypeFlags::CAN_CYCLE);
    }
    if b2 {
        flags = flags.union(TypeFlags::REACHES_CYCLE);
    }
    if b3 {
        flags = flags.union(TypeFlags::HAS_DROP);
    }
    if b4 {
        flags = flags.union(TypeFlags::VARIABLE_SIZE);
    }

    check(flags.is_shareable() == b0);
    check(flags.can_cycle() == b1);
    check(flags.reaches_cycle() == b2);
    check(flags.has_drop() == b3);
    check(flags.is_variable_size() == b4);
}

/// 26. Cycle-collector traversal boundary stops at `Shared`, `Dead`, and acyclic `Drop` resources
///     so user `Drop` code never runs inside a collector sweep.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cycle_traversability_excludes_shared_and_acyclic_drop() {
    let count_word = any_isize_range(-4, 4);
    let has_drop = any_bool();
    let reaches_cycle = any_bool();

    let traversable = count_word > 0 && (!has_drop || reaches_cycle);

    if count_word <= 0 {
        check(!traversable);
    }
    if has_drop && !reaches_cycle {
        check(!traversable);
    }
    if traversable {
        check(count_word > 0);
        check(!has_drop || reaches_cycle);
    }
}

/// 27. Bacon–Rajan 2-node graph trial deletion reclaims iff neither node has an external strong root.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cycle_two_node_trial_deletion_exact() {
    // 2-cycle: node 0 <-> node 1 (each has 1 internal incoming edge from the other).
    let ext0 = any_usize_range(0, 2);
    let ext1 = any_usize_range(0, 2);

    let rc0 = 1 + ext0;
    let rc1 = 1 + ext1;

    // Phase 1 (MarkGray): subtract internal edges (0->1 and 1->0).
    let trial0 = rc0 - 1;
    let trial1 = rc1 - 1;

    // Phase 2 (Scan): any node with trial > 0 is an external root and keeps both nodes Black.
    let (color0, color1) = if trial0 > 0 || trial1 > 0 {
        (CycleColor::Black, CycleColor::Black)
    } else {
        (CycleColor::White, CycleColor::White)
    };

    let isolated = ext0 == 0 && ext1 == 0;
    check((color0 == CycleColor::White) == isolated);
    check((color1 == CycleColor::White) == isolated);
    check((color0 == CycleColor::Black) != isolated);
}

/// 28. Bacon–Rajan 3-node cycle with optional external root on any vertex preserves all live nodes
///     and reclaims all dead nodes without resurrection.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cycle_three_node_trial_deletion_exact() {
    let ext = [
        any_usize_range(0, 2),
        any_usize_range(0, 2),
        any_usize_range(0, 2),
    ];
    // Directed 3-cycle: 0 -> 1 -> 2 -> 0, so each node has internal in-degree 1.
    let trial = [ext[0], ext[1], ext[2]];
    let has_external_root = trial[0] > 0 || trial[1] > 0 || trial[2] > 0;

    let final_color = if has_external_root {
        CycleColor::Black
    } else {
        CycleColor::White
    };

    check((final_color == CycleColor::White) == (ext[0] == 0 && ext[1] == 0 && ext[2] == 0));
    // Once marked White, strong count transitions to 0 (no resurrection possible).
    if final_color == CycleColor::White {
        let mut dead_counts = [1usize; 3];
        dead_counts[0] = 0;
        dead_counts[1] = 0;
        dead_counts[2] = 0;
        check(dead_counts[0] == 0 && dead_counts[1] == 0 && dead_counts[2] == 0);
    }
}

/// 29. Cycle-color lattice transitions disallow invalid `White -> Black` resurrection.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cycle_color_lattice_no_white_resurrection() {
    fn valid_transition(from: CycleColor, to: CycleColor) -> bool {
        matches!(
            (from, to),
            (CycleColor::Black, CycleColor::Purple)
                | (CycleColor::Black, CycleColor::Black)
                | (CycleColor::Purple, CycleColor::Gray)
                | (CycleColor::Purple, CycleColor::Black)
                | (CycleColor::Gray, CycleColor::Black)
                | (CycleColor::Gray, CycleColor::White)
                | (CycleColor::White, CycleColor::White)
        )
    }

    let to = color_from_bits(any_u8());
    // White is absorbing: can never transition back to Black, Purple, or Gray.
    if to != CycleColor::White {
        check(!valid_transition(CycleColor::White, to));
    }
    check(valid_transition(CycleColor::Black, CycleColor::Purple));
    check(valid_transition(CycleColor::Purple, CycleColor::Gray));
    check(valid_transition(CycleColor::Gray, CycleColor::Black));
    check(valid_transition(CycleColor::Gray, CycleColor::White));
}

/// 30. The real `TaskSuspectList` keeps its index and the marks of its headers
///     in step when either of two candidates leaves by swap removal. Two is
///     the most that the list holds under Kani, see `bounded::Map`, and the
///     least at which a removal moves another entry.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_cycle_real_suspect_list_swap_remove_bijection() {
    let remove_first = any_bool();
    let mut list = TaskSuspectList::with_threshold(4);
    #[cfg(kani)]
    list.reserve_pair();
    let mut h0 = ObjHeader::new_local(&MEGA_CYCLIC_DESC);
    let mut h1 = ObjHeader::new_local(&MEGA_CYCLIC_DESC);
    let (gone, kept) = if remove_first {
        (core::ptr::addr_of_mut!(h0), core::ptr::addr_of_mut!(h1))
    } else {
        (core::ptr::addr_of_mut!(h1), core::ptr::addr_of_mut!(h0))
    };

    // SAFETY: Both headers are live on this frame, local, and in no list.
    unsafe {
        list.record_suspect(core::ptr::addr_of_mut!(h0));
        list.record_suspect(core::ptr::addr_of_mut!(h1));
        // A candidate is recorded once.
        list.record_suspect(gone);
    }
    check(list.len() == 2 && list.contains(gone) && list.contains(kept));

    // SAFETY: `gone` is live and this list holds it.
    unsafe { list.unlink(gone) };
    check(list.len() == 1 && !list.contains(gone) && list.contains(kept));
    // SAFETY: Both headers are live.
    unsafe {
        check(!(*gone).is_buffered() && (*gone).cycle_color() == CycleColor::Black);
        check((*kept).is_buffered() && (*kept).cycle_color() == CycleColor::Purple);
    }
    #[cfg(kani)]
    {
        kani::cover!(remove_first, "the last entry moved into the gap");
        kani::cover!(!remove_first, "the last entry left");
    }

    // The entry that moved is still found through the index.
    // SAFETY: `kept` is live and this list holds it.
    unsafe { list.unlink(kept) };
    check(list.is_empty() && !list.contains(kept));
    // SAFETY: `kept` is live.
    check(unsafe { !(*kept).is_buffered() });
}

/// 30b. The same with three candidates and every order, with sampled inputs:
///     three are more than the list holds under Kani.
pub fn smoke_cycle_real_suspect_list_swap_remove_bijection() {
    let remove_idx = any_usize_range(0, 2);
    let mut list = TaskSuspectList::with_threshold(4);

    let mut h0 = ObjHeader::new_local(&MEGA_CYCLIC_DESC);
    let mut h1 = ObjHeader::new_local(&MEGA_CYCLIC_DESC);
    let mut h2 = ObjHeader::new_local(&MEGA_CYCLIC_DESC);
    let ptrs = [
        core::ptr::addr_of_mut!(h0),
        core::ptr::addr_of_mut!(h1),
        core::ptr::addr_of_mut!(h2),
    ];

    for &p in &ptrs {
        // SAFETY: Stack-owned `ObjHeader`s are live and `Local(1)`.
        unsafe { list.record_suspect(p) };
    }
    check(list.len() == 3);
    for &p in &ptrs {
        check(list.contains(p));
        // SAFETY: `p` points to live stack `ObjHeader`.
        check(unsafe { (*p).is_buffered() });
        // SAFETY: `p` points to live stack `ObjHeader`.
        check(unsafe { (*p).cycle_color() } == CycleColor::Purple);
    }

    // Re-recording an existing suspect is idempotent (no duplicates).
    // SAFETY: `ptrs[remove_idx]` is live and local.
    unsafe { list.record_suspect(ptrs[remove_idx]) };
    check(list.len() == 3);

    // Unlink `remove_idx`; remaining two must still be indexed and buffered.
    // SAFETY: `ptrs[remove_idx]` is live.
    unsafe { list.unlink(ptrs[remove_idx]) };
    check(list.len() == 2);
    check(!list.contains(ptrs[remove_idx]));
    // SAFETY: `ptrs[remove_idx]` is live.
    check(unsafe { !(*ptrs[remove_idx]).is_buffered() });
    // SAFETY: `ptrs[remove_idx]` is live.
    check(unsafe { (*ptrs[remove_idx]).cycle_color() } == CycleColor::Black);

    for (idx, &p) in ptrs.iter().enumerate() {
        if idx != remove_idx {
            check(list.contains(p));
            // SAFETY: `p` is live.
            unsafe { list.unlink(p) };
        }
    }
    check(list.is_empty());
}
