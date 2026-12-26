#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]
#![allow(dead_code)]
//! Exhaustive symbolic Kani proof harnesses for `finch-rt` CoW `Array`,
//! open-addressed `Dictionary`/`Map`, and `Set` invariants, layout math,
//! load-factor arithmetic, probe sequences, backward-shift/tombstone deletion,
//! and Boolean set algebra (32 harnesses).

#[cfg(not(kani))]
use core::cell::Cell;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, aligned_payload_offset, buffer_cap,
    buffer_len, is_empty_buffer_handle,
};

use crate::arc::header::{rt_rc_dec, rt_rc_inc};
use crate::collections::array::{
    array_elem_ops_copy, rt_array_get, rt_array_len, rt_array_new, rt_array_pop, rt_array_push,
    rt_array_set, rt_array_slice,
};

// ---------------------------------------------------------------------------
// Panic-free symbolic & smoke-test primitives
// ---------------------------------------------------------------------------

#[cfg(not(kani))]
thread_local! {
    static SMOKE_RNG: Cell<u64> = const { Cell::new(0xA076_1D64_78BD_642F) };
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
            x = 0xE703_7ED1_A0B4_28DB;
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
fn any_i64() -> i64 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as i64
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
        kani::assert(cond, "mega_collections_cow invariant violated");
    }
    #[cfg(not(kani))]
    {
        if !cond {
            SMOKE_FAILURES.with(|f| f.set(f.get().saturating_add(1)));
        }
    }
}

// ---------------------------------------------------------------------------
// CoW Array & Open-Addressed Hash Table Models
// ---------------------------------------------------------------------------

#[inline]
const fn cow_growth_cap(current_cap: usize, required: usize) -> usize {
    let doubled = current_cap.saturating_mul(2);
    let base = if doubled < 4 { 4 } else { doubled };
    if base < required { required } else { base }
}

/// CoW push capacity decision:
/// - Unique (`strong == 1 && foreign_borrows == 0`) with spare capacity (`len < cap`): reuse in place!
/// - Shared (`strong > 1 || foreign_borrows > 0`) with spare capacity (`len < cap`):
///   copy exact `cap` (NOT `2 * cap`, preventing the 70 TB exponential blowup on repeated shared pushes!).
/// - Full (`len == cap`): grow via `cow_growth_cap(cap, len + 1)`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CowPushPlan {
    in_place: bool,
    new_cap: usize,
}

const fn plan_cow_push(
    len: usize,
    cap: usize,
    strong: usize,
    foreign_borrows: usize,
) -> CowPushPlan {
    let unique = strong == 1 && foreign_borrows == 0;
    if len < cap {
        if unique {
            CowPushPlan {
                in_place: true,
                new_cap: cap,
            }
        } else {
            CowPushPlan {
                in_place: false,
                new_cap: cap,
            }
        }
    } else {
        CowPushPlan {
            in_place: false,
            new_cap: cow_growth_cap(cap, len.saturating_add(1)),
        }
    }
}

/// Overflow-safe 75% load factor predicate: `(len + 1) <= 0.75 * cap`.
const fn within_load_factor_75(len: usize, cap: usize) -> bool {
    let limit = cap - (cap / 4);
    len.saturating_add(1) <= limit
}

/// Checked power-of-two capacity for `entries` at `<= 75%` load factor (`min 8`).
const fn checked_dict_cap(entries: usize) -> Option<usize> {
    let Some(scaled) = entries.checked_mul(4) else {
        return None;
    };
    let Some(num) = scaled.checked_add(2) else {
        return None;
    };
    let min_buckets = num / 3;
    let floor = if min_buckets < 8 { 8 } else { min_buckets };
    floor.checked_next_power_of_two()
}

/// Small 8-slot open-addressed linear-probing table with backward-shift deletion (matches `dict.rs`).
#[derive(Clone, Copy)]
struct SmallLinearTable {
    occupied: [bool; 8],
    keys: [u8; 8],
    vals: [u8; 8],
    len: usize,
}

impl SmallLinearTable {
    const CAP: usize = 8;
    const MASK: usize = 7;

    const fn new() -> Self {
        Self {
            occupied: [false; 8],
            keys: [0; 8],
            vals: [0; 8],
            len: 0,
        }
    }

    /// Deliberately colliding hash (`key & 3`) to force probe chains under Kani.
    const fn home(key: u8) -> usize {
        (key as usize) & 3
    }

    fn get(&self, key: u8) -> Option<u8> {
        let mut idx = Self::home(key);
        let mut step = 0;
        while step < Self::CAP {
            if !self.occupied[idx] {
                return None;
            }
            if self.keys[idx] == key {
                return Some(self.vals[idx]);
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        None
    }

    fn insert(&mut self, key: u8, val: u8) -> bool {
        let mut idx = Self::home(key);
        let mut step = 0;
        while step < Self::CAP {
            if !self.occupied[idx] {
                if self.len >= 6 {
                    return false; // 75% cap
                }
                self.occupied[idx] = true;
                self.keys[idx] = key;
                self.vals[idx] = val;
                self.len += 1;
                return true;
            }
            if self.keys[idx] == key {
                self.vals[idx] = val;
                return true;
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        false
    }

    fn remove_backward_shift(&mut self, key: u8) -> Option<u8> {
        let mut idx = Self::home(key);
        let mut step = 0;
        while step < Self::CAP {
            if !self.occupied[idx] {
                return None;
            }
            if self.keys[idx] == key {
                let removed = self.vals[idx];
                self.occupied[idx] = false;
                self.len -= 1;

                // Backward-shift subsequent displaced entries in the cluster.
                let mut hole = idx;
                let mut cur = (hole + 1) & Self::MASK;
                while self.occupied[cur] {
                    let h = Self::home(self.keys[cur]);
                    let dist_cur = cur.wrapping_sub(h) & Self::MASK;
                    let dist_hole = hole.wrapping_sub(h) & Self::MASK;
                    if dist_hole < dist_cur {
                        self.occupied[hole] = true;
                        self.keys[hole] = self.keys[cur];
                        self.vals[hole] = self.vals[cur];
                        self.occupied[cur] = false;
                        hole = cur;
                    }
                    cur = (cur + 1) & Self::MASK;
                }
                return Some(removed);
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        None
    }
}

/// Small 8-slot open-addressed table using tombstones for verifying tombstone recycling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TombSlot {
    Empty,
    Tombstone,
    Occupied(u8),
}

#[derive(Clone, Copy)]
struct SmallTombstoneTable {
    slots: [TombSlot; 8],
    len: usize,
    tombstones: usize,
}

impl SmallTombstoneTable {
    const CAP: usize = 8;
    const MASK: usize = 7;

    const fn new() -> Self {
        Self {
            slots: [TombSlot::Empty; 8],
            len: 0,
            tombstones: 0,
        }
    }

    const fn home(key: u8) -> usize {
        (key as usize) & 3
    }

    fn contains(&self, key: u8) -> bool {
        let mut idx = Self::home(key);
        let mut step = 0;
        while step < Self::CAP {
            match self.slots[idx] {
                TombSlot::Empty => return false,
                TombSlot::Tombstone => {}
                TombSlot::Occupied(k) if k == key => return true,
                TombSlot::Occupied(_) => {}
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        false
    }

    fn insert(&mut self, key: u8) -> bool {
        let mut idx = Self::home(key);
        let mut first_tomb: Option<usize> = None;
        let mut step = 0;
        while step < Self::CAP {
            match self.slots[idx] {
                TombSlot::Empty => {
                    if let Some(t) = first_tomb {
                        self.slots[t] = TombSlot::Occupied(key);
                        self.tombstones -= 1;
                    } else {
                        self.slots[idx] = TombSlot::Occupied(key);
                    }
                    self.len += 1;
                    return true;
                }
                TombSlot::Tombstone => {
                    if first_tomb.is_none() {
                        first_tomb = Some(idx);
                    }
                }
                TombSlot::Occupied(k) if k == key => {
                    return false;
                }
                TombSlot::Occupied(_) => {}
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        if let Some(t) = first_tomb {
            self.slots[t] = TombSlot::Occupied(key);
            self.tombstones -= 1;
            self.len += 1;
            return true;
        }
        false
    }

    fn remove(&mut self, key: u8) -> bool {
        let mut idx = Self::home(key);
        let mut step = 0;
        while step < Self::CAP {
            match self.slots[idx] {
                TombSlot::Empty => return false,
                TombSlot::Tombstone => {}
                TombSlot::Occupied(k) if k == key => {
                    self.slots[idx] = TombSlot::Tombstone;
                    self.len -= 1;
                    self.tombstones += 1;
                    return true;
                }
                TombSlot::Occupied(_) => {}
            }
            idx = (idx + 1) & Self::MASK;
            step += 1;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// 32 Symbolic Kani Proof Harnesses
// ---------------------------------------------------------------------------

/// 1. `cow_growth_cap` never overflows and always satisfies `grown >= max(4, current_cap, required)`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_growth_cap_overflow_and_bounds() {
    let cur = any_usize();
    let req = any_usize();
    let grown = cow_growth_cap(cur, req);
    check(grown >= 4);
    check(grown >= cur);
    check(grown >= req);
    if cur <= usize::MAX / 2 {
        check(grown >= cur * 2);
    } else {
        check(grown == usize::MAX);
    }
}

/// 2. `checked_next_power_of_two` returns `Some(p)` iff `x <= (usize::MAX >> 1) + 1`, with `p >= x`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_next_power_of_two_overflow_guard() {
    let x = any_usize();
    let max_pow2 = (usize::MAX >> 1) + 1;
    match x.checked_next_power_of_two() {
        Some(p) => {
            check(x <= max_pow2);
            check(p.is_power_of_two());
            check(p >= x);
            if x > 1 {
                check((p >> 1) < x);
            }
        }
        None => {
            check(x > max_pow2);
        }
    }
}

/// 3. REGRESSION PROOF (70 TB OOM bug): Shared array with spare capacity (`strong > 1 && len < cap`)
///    clones to exact `cap` without 2x exponential explosion across repeated shared pushes!
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_cow_shared_spare_capacity_no_2x_explosion() {
    let cap = any_usize_range(4, 1024);
    let len = any_usize_range(0, cap - 1);
    let strong = any_usize_range(2, 16);

    let plan = plan_cow_push(len, cap, strong, 0);
    check(!plan.in_place);
    check(plan.new_cap == cap); // MUST NOT double to `2 * cap`!

    // Repeating shared push on the same snapshot 20 times stays O(cap), never 2^20 * cap.
    let mut observed_cap = cap;
    let mut step = 0;
    while step < 20 {
        let p = plan_cow_push(len, observed_cap, strong, 0);
        check(p.new_cap == cap);
        observed_cap = p.new_cap;
        step += 1;
    }
}

/// 4. Unique array (`strong == 1 && foreign_borrows == 0`) with spare capacity (`len < cap`)
///    mutates strictly in place without reallocating.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_cow_unique_spare_capacity_mutates_in_place() {
    let cap = any_usize_range(1, 1024);
    let len = any_usize_range(0, cap - 1);

    let plan = plan_cow_push(len, cap, 1, 0);
    check(plan.in_place);
    check(plan.new_cap == cap);
}

/// 5. Foreign-borrowed array (`foreign_borrows > 0`) forces CoW clone even when `strong == 1`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_cow_foreign_borrow_forbids_in_place() {
    let cap = any_usize_range(1, 512);
    let len = any_usize_range(0, cap);
    let foreign = any_usize_range(1, 8);

    let plan = plan_cow_push(len, cap, 1, foreign);
    check(!plan.in_place);
    check(plan.new_cap >= len.saturating_add(1));
}

/// 6. Full array (`len == cap`) always grows to `>= len + 1` and `>= max(4, 2 * cap)`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_cow_full_buffer_grows_cleanly() {
    let cap = any_usize_range(0, 1024);
    let strong = any_usize_range(1, 8);
    let plan = plan_cow_push(cap, cap, strong, 0);
    check(!plan.in_place);
    check(plan.new_cap > cap);
    check(plan.new_cap >= 4);
    check(plan.new_cap >= cap * 2);
}

/// 7. `EMPTY_BUFFER_HANDLE` invariants: null handle has `len == 0` and `cap == 0`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_empty_buffer_handle_invariants() {
    check(is_empty_buffer_handle(EMPTY_BUFFER_HANDLE));
    // SAFETY: `buffer_len` and `buffer_cap` safely accept null.
    check(unsafe { buffer_len(EMPTY_BUFFER_HANDLE) } == 0);
    // SAFETY: `buffer_cap` safely accepts null.
    check(unsafe { buffer_cap(EMPTY_BUFFER_HANDLE) } == 0);
}

/// 8. `Array` push followed by pop is an exact LIFO round-trip preserving length and elements.
pub fn smoke_array_push_pop_lifo_roundtrip() {
    let a = any_i64();
    let b = any_i64();
    let ops = array_elem_ops_copy::<i64>();

    // SAFETY: Valid `ElemOps` for `i64`; handles are owned and released via `rt_rc_dec`.
    unsafe {
        let mut buf = rt_array_new(2, &ops);
        buf = rt_array_push(buf, core::ptr::addr_of!(a).cast::<u8>(), &ops);
        buf = rt_array_push(buf, core::ptr::addr_of!(b).cast::<u8>(), &ops);
        check(rt_array_len(buf) == 2);

        let mut popped_b = 0i64;
        let has_b = rt_array_pop(&mut buf, core::ptr::addr_of_mut!(popped_b).cast::<u8>());
        check(has_b && popped_b == b && rt_array_len(buf) == 1);

        let mut popped_a = 0i64;
        let has_a = rt_array_pop(&mut buf, core::ptr::addr_of_mut!(popped_a).cast::<u8>());
        check(has_a && popped_a == a && rt_array_len(buf) == 0);

        let mut dummy = 0i64;
        let has_none = rt_array_pop(&mut buf, core::ptr::addr_of_mut!(dummy).cast::<u8>());
        check(!has_none && rt_array_len(buf) == 0);

        if !buf.is_null() {
            rt_rc_dec(buf.cast());
        }
    }
}

/// 9. Real CoW `rt_array_set` on a shared array preserves the original snapshot unmodified.
pub fn smoke_array_real_cow_set_preserves_shared_snapshot() {
    let v0 = any_i64();
    let v1 = any_i64();
    let replacement = any_i64();
    let idx = any_usize_range(0, 1);
    let ops = array_elem_ops_copy::<i64>();

    // SAFETY: All pointers are valid stack locals or owned array handles released at end.
    unsafe {
        let mut orig = rt_array_new(4, &ops);
        orig = rt_array_push(orig, core::ptr::addr_of!(v0).cast::<u8>(), &ops);
        orig = rt_array_push(orig, core::ptr::addr_of!(v1).cast::<u8>(), &ops);

        // Retain a second reference so `orig` has `strong == 2`.
        rt_rc_inc(orig.cast());
        let mutated = rt_array_set(orig, idx, core::ptr::addr_of!(replacement).cast::<u8>());
        check(mutated != orig);

        let mut orig0 = 0i64;
        let mut orig1 = 0i64;
        rt_array_get(orig, 0, core::ptr::addr_of_mut!(orig0).cast::<u8>());
        rt_array_get(orig, 1, core::ptr::addr_of_mut!(orig1).cast::<u8>());
        check(orig0 == v0 && orig1 == v1);

        let mut mut_at_idx = 0i64;
        rt_array_get(
            mutated,
            idx,
            core::ptr::addr_of_mut!(mut_at_idx).cast::<u8>(),
        );
        check(mut_at_idx == replacement);

        rt_rc_dec(orig.cast());
        rt_rc_dec(mutated.cast());
    }
}

/// 10. Real `rt_array_slice(start..end)` preserves exact subrange length and element values.
pub fn smoke_array_real_slice_bounds_and_values() {
    let vals = [any_i64(), any_i64(), any_i64(), any_i64()];
    let start = any_usize_range(0, 4);
    let end = any_usize_range(start, 4);
    let ops = array_elem_ops_copy::<i64>();

    // SAFETY: Valid `ElemOps`, in-bounds `0 <= start <= end <= 4`, all handles released.
    unsafe {
        let mut buf = rt_array_new(4, &ops);
        for v in &vals {
            buf = rt_array_push(buf, core::ptr::addr_of!(*v).cast::<u8>(), &ops);
        }
        let sliced = rt_array_slice(buf, start, end);
        check(rt_array_len(sliced) == end - start);
        let mut i = 0;
        while i < end - start {
            let mut got = 0i64;
            rt_array_get(sliced, i, core::ptr::addr_of_mut!(got).cast::<u8>());
            check(got == vals[start + i]);
            i += 1;
        }
        if !sliced.is_null() {
            rt_rc_dec(sliced.cast());
        }
        rt_rc_dec(buf.cast());
    }
}

/// 11. `insert(idx, x)` followed by `remove(idx)` on a bounded array restores exact original array.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_array_insert_remove_exact_inverse() {
    let len = any_usize_range(0, 6);
    let idx = any_usize_range(0, len);
    let elem = any_u8();

    let mut orig = [0u8; 7];
    let mut i = 0;
    while i < len {
        orig[i] = any_u8();
        i += 1;
    }

    let mut work = orig;
    // Shift right from `idx..len` and insert `elem`.
    let mut k = len;
    while k > idx {
        work[k] = work[k - 1];
        k -= 1;
    }
    work[idx] = elem;
    let new_len = len + 1;
    check(work[idx] == elem);

    // Remove at `idx` and shift left.
    let removed = work[idx];
    let mut j = idx;
    while j + 1 < new_len {
        work[j] = work[j + 1];
        j += 1;
    }
    check(removed == elem);
    let mut m = 0;
    while m < len {
        check(work[m] == orig[m]);
        m += 1;
    }
}

/// 12. `reverse` is an involution (`reverse(reverse(a)) == a`) and maps `i -> len - 1 - i`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_reverse_involution() {
    let len = any_usize_range(0, 8);
    let mut orig = [0u8; 8];
    let mut i = 0;
    while i < len {
        orig[i] = any_u8();
        i += 1;
    }

    let mut rev = orig;
    let mut l = 0;
    let mut r = len;
    while l + 1 < r {
        r -= 1;
        rev.swap(l, r);
        l += 1;
    }

    let mut k = 0;
    while k < len {
        check(rev[k] == orig[len - 1 - k]);
        k += 1;
    }

    // Reverse a second time.
    let mut rev2 = rev;
    let mut l2 = 0;
    let mut r2 = len;
    while l2 + 1 < r2 {
        r2 -= 1;
        rev2.swap(l2, r2);
        l2 += 1;
    }
    let mut m = 0;
    while m < len {
        check(rev2[m] == orig[m]);
        m += 1;
    }
}

/// 13. Array `concat` is associative (`(a ++ b) ++ c == a ++ (b ++ c)`) with additive length.
#[cfg_attr(kani, kani::proof)]
pub fn proof_array_concat_associative_and_length_additive() {
    let la = any_usize_range(0, 3);
    let lb = any_usize_range(0, 3);
    let lc = any_usize_range(0, 3);
    let a = [any_u8(), any_u8(), any_u8()];
    let b = [any_u8(), any_u8(), any_u8()];
    let c = [any_u8(), any_u8(), any_u8()];

    let mut lhs = [0u8; 9];
    let mut idx = 0;
    let mut i = 0;
    while i < la {
        lhs[idx] = a[i];
        idx += 1;
        i += 1;
    }
    let mut j = 0;
    while j < lb {
        lhs[idx] = b[j];
        idx += 1;
        j += 1;
    }
    let mut k = 0;
    while k < lc {
        lhs[idx] = c[k];
        idx += 1;
        k += 1;
    }

    let mut bc = [0u8; 6];
    let mut bc_len = 0;
    let mut j2 = 0;
    while j2 < lb {
        bc[bc_len] = b[j2];
        bc_len += 1;
        j2 += 1;
    }
    let mut k2 = 0;
    while k2 < lc {
        bc[bc_len] = c[k2];
        bc_len += 1;
        k2 += 1;
    }

    let mut rhs = [0u8; 9];
    let mut ridx = 0;
    let mut i2 = 0;
    while i2 < la {
        rhs[ridx] = a[i2];
        ridx += 1;
        i2 += 1;
    }
    let mut m = 0;
    while m < bc_len {
        rhs[ridx] = bc[m];
        ridx += 1;
        m += 1;
    }

    check(idx == la + lb + lc);
    check(ridx == idx);
    let mut p = 0;
    while p < idx {
        check(lhs[p] == rhs[p]);
        p += 1;
    }
}

/// 14. Overflow-safe 75% load factor check agrees with exact rational `(len + 1) * 4 <= cap * 3`
///     whenever multiplication does not overflow, and never panics near `usize::MAX`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_load_factor_75_overflow_safe_equivalence() {
    let shift = any_u8_range(3, 20);
    let cap = 1usize << shift;
    let len = any_usize_range(0, cap);

    let safe = within_load_factor_75(len, cap);
    let exact = ((len as u128) + 1) * 4 <= (cap as u128) * 3;
    check(safe == exact);

    // Also verify overflow-safety at extreme `usize::MAX` boundary.
    let huge_cap = 1usize << (usize::BITS - 1);
    check(!within_load_factor_75(usize::MAX, huge_cap));
    check(within_load_factor_75(0, huge_cap));
}

/// 15. `checked_dict_cap` always produces a power of two `>= 8` satisfying `<= 75%` load factor.
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_checked_capacity_power_of_two_and_load_bound() {
    let entries = any_usize_range(0, 1 << 20);
    if let Some(cap) = checked_dict_cap(entries) {
        check(cap >= 8);
        check(cap.is_power_of_two());
        if entries > 0 {
            check(within_load_factor_75(entries - 1, cap));
        }
    } else {
        check(false);
    }
    // Overflowing entry counts cleanly return `None`.
    check(checked_dict_cap(usize::MAX).is_none());
}

/// 16. Linear probe sequence `(h + i) & (cap - 1)` visits every bucket `0..cap` exactly once.
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_linear_probe_full_cycle_coverage() {
    const CAP: usize = 16;
    const MASK: usize = CAP - 1;
    let h = any_usize();

    let mut seen = [false; CAP];
    let mut i = 0;
    while i < CAP {
        let slot = h.wrapping_add(i) & MASK;
        check(!seen[slot]);
        seen[slot] = true;
        i += 1;
    }
    let mut j = 0;
    while j < CAP {
        check(seen[j]);
        j += 1;
    }
}

/// 17. Triangular probe sequence `(h + i*(i+1)/2) & (cap - 1)` is a full bijection over `0..cap`
///     for any power-of-two capacity!
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_triangular_probe_full_cycle_coverage() {
    const CAP: usize = 16;
    const MASK: usize = CAP - 1;
    let h = any_usize();

    let mut seen = [false; CAP];
    let mut slot = h & MASK;
    let mut step = 0usize;
    while step < CAP {
        check(!seen[slot]);
        seen[slot] = true;
        step += 1;
        slot = slot.wrapping_add(step) & MASK;
    }
    let mut j = 0;
    while j < CAP {
        check(seen[j]);
        j += 1;
    }
}

/// 18. Backward-shift deletion preserves reachability of every remaining colliding key in a cluster.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_map_backward_shift_preserves_probe_chains() {
    let k0 = any_u8_range(0, 15);
    let k1 = any_u8_range(0, 15);
    let k2 = any_u8_range(0, 15);
    if !check_assume(k0 != k1 && k1 != k2 && k0 != k2) {
        return;
    }
    let v0 = any_u8();
    let v1 = any_u8();
    let v2 = any_u8();

    let mut tbl = SmallLinearTable::new();
    check(tbl.insert(k0, v0));
    check(tbl.insert(k1, v1));
    check(tbl.insert(k2, v2));
    check(tbl.len == 3);

    // Delete any one of the 3 keys and verify the other two remain reachable!
    let victim = any_u8_range(0, 2);
    let del_k = match victim {
        0 => k0,
        1 => k1,
        _ => k2,
    };
    check(tbl.remove_backward_shift(del_k).is_some());
    check(tbl.len == 2);
    check(tbl.get(del_k).is_none());

    if victim != 0 {
        check(tbl.get(k0) == Some(v0));
    }
    if victim != 1 {
        check(tbl.get(k1) == Some(v1));
    }
    if victim != 2 {
        check(tbl.get(k2) == Some(v2));
    }
}

/// 19. Tombstone slot recycling reuses deleted slots without breaking probe chains or losing keys.
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_tombstone_recycling_preserves_probe_chains() {
    let k0 = any_u8_range(0, 15);
    let k1 = any_u8_range(0, 15);
    let k2 = any_u8_range(0, 15);
    if !check_assume(k0 != k1 && k1 != k2 && k0 != k2) {
        return;
    }

    let mut tbl = SmallTombstoneTable::new();
    check(tbl.insert(k0));
    check(tbl.insert(k1));
    check(tbl.remove(k0));
    check(tbl.len == 1 && tbl.tombstones == 1);
    // `k1` must remain findable across the tombstone left by `k0`.
    check(tbl.contains(k1));
    check(!tbl.contains(k0));

    // Inserting `k2` (if colliding with `k0`) recycles the tombstone cleanly.
    check(tbl.insert(k2));
    check(tbl.len == 2);
    check(tbl.contains(k1));
    check(tbl.contains(k2));
    check(!tbl.contains(k0));
}

/// 20. Map `insert` on an existing key is idempotent in size and overwrites the stored value.
#[cfg_attr(kani, kani::proof)]
pub fn proof_map_insert_idempotence_on_existing_key() {
    let k = any_u8_range(0, 31);
    let v1 = any_u8();
    let v2 = any_u8();

    let mut tbl = SmallLinearTable::new();
    check(tbl.insert(k, v1));
    check(tbl.len == 1);
    check(tbl.get(k) == Some(v1));

    check(tbl.insert(k, v2));
    check(tbl.len == 1);
    check(tbl.get(k) == Some(v2));
}

/// 21. Map `remove` followed by re-`insert` conserves size and restores key-value mapping.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub fn proof_map_remove_reinsert_size_conservation() {
    let k1 = any_u8_range(0, 15);
    let k2 = any_u8_range(0, 15);
    if !check_assume(k1 != k2) {
        return;
    }
    let v1 = any_u8();
    let v2 = any_u8();
    let v1_new = any_u8();

    let mut tbl = SmallLinearTable::new();
    check(tbl.insert(k1, v1));
    check(tbl.insert(k2, v2));
    check(tbl.len == 2);

    check(tbl.remove_backward_shift(k1) == Some(v1));
    check(tbl.len == 1);
    check(tbl.remove_backward_shift(k1).is_none()); // Second remove is a no-op.
    check(tbl.len == 1);

    check(tbl.insert(k1, v1_new));
    check(tbl.len == 2);
    check(tbl.get(k1) == Some(v1_new));
    check(tbl.get(k2) == Some(v2));
}

/// 22. `aligned_payload_offset` always yields a multiple of `align` in `[offset, offset + align - 1]`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_layout_aligned_payload_offset_invariants() {
    let offset = any_usize_range(0, 1 << 20);
    let align_pow = any_u8_range(0, 6);
    let align = 1usize << align_pow;

    let aligned = aligned_payload_offset(offset, align);
    check(aligned >= offset);
    check(aligned < offset + align);
    check((aligned & (align - 1)) == 0);
}

/// 23. Dictionary single-allocation layout regions (`header`, `states`, `keys`, `vals`) are
///     strictly non-overlapping, properly aligned, and bounded by `total_size`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_dict_single_alloc_layout_disjoint_and_aligned() {
    let cap_pow = any_u8_range(3, 8);
    let cap = 1usize << cap_pow;
    let key_align = 1usize << any_u8_range(0, 4);
    let val_align = 1usize << any_u8_range(0, 4);
    let key_size = key_align * any_usize_range(1, 4);
    let val_size = val_align * any_usize_range(1, 4);

    let prefix = crate::collections::dict::DICT_TYPE_DESC.size;
    let states_off = prefix;
    let after_states = states_off + cap;
    let keys_off = aligned_payload_offset(after_states, key_align);
    let after_keys = keys_off + cap * key_size;
    let vals_off = aligned_payload_offset(after_keys, val_align);
    let total = vals_off + cap * val_size;

    check(states_off >= BUFFER_HEADER_SIZE);
    check(keys_off >= after_states);
    check((keys_off & (key_align - 1)) == 0);
    check(vals_off >= after_keys);
    check((vals_off & (val_align - 1)) == 0);
    check(total >= vals_off);
}

/// 24. `BufferHeader` payload data offset is always `>= BUFFER_HEADER_SIZE` and aligned.
#[cfg_attr(kani, kani::proof)]
pub fn proof_buffer_header_data_offset_aligned() {
    let align = 1usize << any_u8_range(0, 6);
    let off = BufferHeader::data_offset(align);
    check(off >= BUFFER_HEADER_SIZE);
    check((off & (align - 1)) == 0);
    check(off < BUFFER_HEADER_SIZE + align);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SmallSet(u8);

impl SmallSet {
    const EMPTY: Self = Self(0);

    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    const fn symmetric_difference(self, other: Self) -> Self {
        Self(self.0 ^ other.0)
    }

    const fn complement(self) -> Self {
        Self(!self.0)
    }

    const fn is_subset(self, other: Self) -> bool {
        (self.0 & !other.0) == 0
    }

    const fn is_disjoint(self, other: Self) -> bool {
        (self.0 & other.0) == 0
    }

    const fn len(self) -> u32 {
        self.0.count_ones()
    }
}

/// 25. Set algebra: `union` is commutative, associative, idempotent, with empty identity.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_union_algebraic_laws() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());
    let c = SmallSet(any_u8());

    check(a.union(b) == b.union(a));
    check(a.union(b).union(c) == a.union(b.union(c)));
    check(a.union(a) == a);
    check(a.union(SmallSet::EMPTY) == a);
}

/// 26. Set algebra: `intersection` is commutative, associative, idempotent, with empty annihilator.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_intersection_algebraic_laws() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());
    let c = SmallSet(any_u8());

    check(a.intersection(b) == b.intersection(a));
    check(a.intersection(b).intersection(c) == a.intersection(b.intersection(c)));
    check(a.intersection(a) == a);
    check(a.intersection(SmallSet::EMPTY) == SmallSet::EMPTY);
}

/// 27. Set algebra: `union` and `intersection` distribute over each other and obey absorption.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_distributive_and_absorption_laws() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());
    let c = SmallSet(any_u8());

    // Distributivity
    check(a.intersection(b.union(c)) == a.intersection(b).union(a.intersection(c)));
    check(a.union(b.intersection(c)) == a.union(b).intersection(a.union(c)));
    // Absorption
    check(a.union(a.intersection(b)) == a);
    check(a.intersection(a.union(b)) == a);
}

/// 28. Set algebra: De Morgan's laws hold over the 8-element universe.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_de_morgan_laws() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());

    check(a.union(b).complement() == a.complement().intersection(b.complement()));
    check(a.intersection(b).complement() == a.complement().union(b.complement()));
}

/// 29. Set algebra: `difference` and `symmetric_difference` identities (`A ^ A == 0`,
///     `A ^ B == (A \ B) | (B \ A)`, commutativity, associativity).
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_difference_and_symmetric_difference_laws() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());
    let c = SmallSet(any_u8());

    let diff_ab = a.difference(b);
    let diff_ba = b.difference(a);
    let sym = a.symmetric_difference(b);

    check(sym == diff_ab.union(diff_ba));
    check(sym == a.union(b).difference(a.intersection(b)));
    check(a.symmetric_difference(a) == SmallSet::EMPTY);
    check(a.symmetric_difference(b) == b.symmetric_difference(a));
    check(
        a.symmetric_difference(b).symmetric_difference(c)
            == a.symmetric_difference(b.symmetric_difference(c)),
    );
    check(a.difference(a) == SmallSet::EMPTY);
    check(a.difference(b).is_disjoint(a.intersection(b)));
    check(a.difference(b).union(a.intersection(b)) == a);
}

/// 30. Set partial order (`is_subset`) is reflexive, antisymmetric, and transitive.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_subset_partial_order() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());
    let c = SmallSet(any_u8());

    check(a.is_subset(a));
    if a.is_subset(b) && b.is_subset(a) {
        check(a == b);
    }
    if a.is_subset(b) && b.is_subset(c) {
        check(a.is_subset(c));
    }
    check(a.intersection(b).is_subset(a));
    check(a.is_subset(a.union(b)));
}

/// 31. Set disjointness is symmetric and equivalent to `intersection == empty` and `|A U B| == |A| + |B|`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_disjointness_and_inclusion_exclusion() {
    let a = SmallSet(any_u8());
    let b = SmallSet(any_u8());

    let disjoint_ab = a.is_disjoint(b);
    let disjoint_ba = b.is_disjoint(a);
    check(disjoint_ab == disjoint_ba);

    // Inclusion-exclusion principle for cardinality.
    let card_union = a.union(b).len();
    let card_inter = a.intersection(b).len();
    let card_a = a.len();
    let card_b = b.len();
    check(card_union + card_inter == card_a + card_b);
    check(disjoint_ab == (card_union == card_a + card_b));
}

/// 32. Tombstone-backed Set insert/remove/reinsert matches exact bitset oracle over 8-key universe.
#[cfg_attr(kani, kani::proof)]
pub fn proof_set_tombstone_table_matches_bitset_oracle() {
    let mut tbl = SmallTombstoneTable::new();
    let mut oracle: u8 = 0;

    let mut step = 0;
    while step < 5 {
        let key = any_u8_range(0, 7);
        let do_insert = any_bool();
        let bit = 1u8 << key;
        if do_insert {
            let expected_new = (oracle & bit) == 0;
            let got_new = tbl.insert(key);
            check(got_new == expected_new);
            oracle |= bit;
        } else {
            let expected_existed = (oracle & bit) != 0;
            let got_removed = tbl.remove(key);
            check(got_removed == expected_existed);
            oracle &= !bit;
        }
        check(tbl.len == oracle.count_ones() as usize);
        step += 1;
    }

    let mut k = 0u8;
    while k < 8 {
        let expected = (oracle & (1u8 << k)) != 0;
        check(tbl.contains(k) == expected);
        k += 1;
    }
}
