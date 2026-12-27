//! Bounded Kani proofs covering every `unsafe` site in the TBB-inspired runtime
//! engine: boxed-payload runtime handles (`arc/rt_handle.rs`), `tasks.Pool`
//! quotas (`scope/pool.rs`), streams (`stream/**`), parallel array kernels
//! (`collections/array_par.rs`), `tasks.parRace` (`scope/race.rs`), and the
//! `tasks.Cancellation` C ABI shims (`scope/cancellation.rs`).
//!
//! Every harness drives the real production `pub(crate)` kernels with
//! symbolic inputs. Scheduler-, thread-, and park-dependent paths are left to
//! the Miri unit tests; harnesses here stay single-task and non-parking.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use finch_abi::tbb::SiblingAdmission;
use finch_abi::{
    BufferHeader, CallStatus, OBJ_HEADER_SIZE, OUTCOME_HEADER_SIZE, ObjHeader, RtBinaryThunk,
    RtNullaryThunk, RtUnaryThunk, TypeDesc, TypeFlags,
};

use crate::arc::header::{alloc_obj_local, rt_rc_dec};
use crate::arc::rt_handle::{
    HANDLE_OBJ_SIZE, HandleDesc, OwnedHandle, borrow_from_slot, new_handle, new_owned_handle,
    read_payload_word, write_payload_word,
};
use crate::collections::array::array_elem_ops_copy;
use crate::collections::array::{ElemOps, rt_array_get, rt_array_len};
use crate::collections::array_par::{auto_grain, claim_chunk, helper_count, rt_array_par_map};
use crate::collections::elem::{Transfer, release, retain, transfer};
use crate::scope::cancellation::{
    rt_cancellation_cancel, rt_cancellation_is_cancelled, rt_cancellation_new,
    with_cancellation_code,
};
use crate::scope::pool::{
    pool_inner_of, rt_pool_limit, rt_pool_release_sibling, rt_pool_sibling_enter, settle_sibling,
    slot_claim_step,
};
use crate::scope::race::{race_claim, rt_tasks_par_race};
use crate::stream::demand::{needs_worker, worker_ceiling, worklist_demand};
use crate::stream::elem_box::{
    ElemBox, I64_OPS, elem_promote, fits_inline, ops_layout_ok, read_ops,
};
use crate::stream::lazy::{ArraySource, batch_full, range_step, rt_stream_from_array};
use crate::stream::merge_buf::{next_ready, rt_stream_merge_two};
use crate::stream::par_stage::{finish_reduce, stage_sizing};
use crate::stream::pipe::{ArrayBuilder, Pull, initial_batch_capacity};
use crate::stream::thunk::Closure;
use crate::stream::worklist::{
    DEDUP_SHARDS, admit_or_compare, rt_feeder_close, rt_feeder_push, rt_feeder_push_all,
    rt_stream_worklist, shard_of, worklist_finished,
};
use crate::stream::{
    Cursor, OpenCtx, Source, new_stream, open_cursor_handle, rt_stream_cursor_close,
    rt_stream_cursor_next, rt_stream_to_array, source_of, with_internal_scope,
};

// ---------------------------------------------------------------------------
// Shared fixtures
// ---------------------------------------------------------------------------

static PROBE_DROPS: AtomicUsize = AtomicUsize::new(0);
static ELEM_RETAINS: AtomicUsize = AtomicUsize::new(0);
static ELEM_RELEASES: AtomicUsize = AtomicUsize::new(0);
static ELEM_VISITS: AtomicUsize = AtomicUsize::new(0);
static CURSOR_CLOSES: AtomicUsize = AtomicUsize::new(0);

/// Boxed payload whose drop is counted (at-most-once destruction).
#[repr(transparent)]
struct Probe(u64);

impl Drop for Probe {
    fn drop(&mut self) {
        PROBE_DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

static TBB_PROBE_DESC: HandleDesc<Probe> = HandleDesc::new(0x4B41_4E49_7BB0_0001);
static TBB_SAME_ID: HandleDesc<u64> = HandleDesc::new(0x4B41_4E49_7BB0_0001);
static TBB_OTHER_DESC: HandleDesc<u64> = HandleDesc::new(0x4B41_4E49_7BB0_0002);

/// Plain ARC object used as a closure environment / promotable child.
static TBB_PLAIN_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_7BB0_0003,
    size: OBJ_HEADER_SIZE + 8,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

unsafe extern "C" fn count_retain(_elem: *const u8) {
    ELEM_RETAINS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn count_release(_elem: *mut u8) {
    ELEM_RELEASES.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn count_visit(_elem: *mut u8, _cb: finch_abi::VisitCallbackFn, _ctx: *mut u8) {
    ELEM_VISITS.fetch_add(1, Ordering::SeqCst);
}

/// 16-byte retainable element whose retain/release hooks are counted. The
/// size is deliberately not pointer-sized so `elem_promote` never treats the
/// bytes as an ARC handle.
const COUNTED16_OPS: ElemOps = ElemOps {
    elem_size: 16,
    elem_align: 8,
    retain: Some(count_retain),
    release: Some(count_release),
    visit_strong: None,
    ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
};

/// Counted 16-byte element with a strong-child visitor.
const VISITED16_OPS: ElemOps = ElemOps {
    elem_size: 16,
    elem_align: 8,
    retain: Some(count_retain),
    release: Some(count_release),
    visit_strong: Some(count_visit),
    ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
};

/// Pointer-sized retainable element (treated as one ARC handle by promotion).
unsafe extern "C" fn noop_retain(_elem: *const u8) {}
unsafe extern "C" fn noop_release(_elem: *mut u8) {}
const HANDLE_OPS: ElemOps = ElemOps {
    elem_size: 8,
    elem_align: 8,
    retain: Some(noop_retain),
    release: Some(noop_release),
    visit_strong: None,
    ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
};

/// Symbolic `usize` in `0..=max` (exact under Kani, clamped in smoke runs).
fn bounded(max: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v <= max);
    v.min(max)
}

fn retains() -> usize {
    ELEM_RETAINS.load(Ordering::SeqCst)
}

fn releases() -> usize {
    ELEM_RELEASES.load(Ordering::SeqCst)
}

/// Consumes the callee's claim on `env` (thunk calling convention).
unsafe fn consume_env(env: *mut u8) {
    if !env.is_null() {
        // SAFETY: The runtime retained `env` for this call; the callee owns it.
        unsafe { rt_rc_dec(env.cast::<ObjHeader>()) };
    }
}

unsafe fn write_i64_result(outcome: *mut u8, v: i64) {
    // SAFETY: `outcome` is a runtime outcome buffer with room for one `i64`.
    unsafe { core::ptr::write_unaligned(outcome.add(OUTCOME_HEADER_SIZE).cast::<i64>(), v) };
}

unsafe extern "C" fn thunk0_ok(outcome: *mut u8, env: *mut u8) -> u8 {
    // SAFETY: Thunk calling convention (env claim + outcome buffer).
    unsafe {
        consume_env(env);
        write_i64_result(outcome, 42);
    }
    CallStatus::Ok.as_u8()
}

unsafe extern "C" fn thunk0_cancel(_outcome: *mut u8, env: *mut u8) -> u8 {
    // SAFETY: Thunk calling convention (env claim).
    unsafe { consume_env(env) };
    CallStatus::Cancel.as_u8()
}

unsafe extern "C" fn thunk1_inc(outcome: *mut u8, env: *mut u8, arg: *mut u8) -> u8 {
    // SAFETY: `arg` holds an owned `i64`; thunk calling convention.
    unsafe {
        consume_env(env);
        let x = core::ptr::read_unaligned(arg.cast::<i64>());
        write_i64_result(outcome, x.wrapping_add(1));
    }
    CallStatus::Ok.as_u8()
}

unsafe extern "C" fn thunk1_consume_counted(outcome: *mut u8, env: *mut u8, arg: *mut u8) -> u8 {
    // SAFETY: `arg` holds an owned COUNTED16 value moved into the callee.
    unsafe {
        consume_env(env);
        count_release(arg);
        write_i64_result(outcome, 7);
    }
    CallStatus::Ok.as_u8()
}

unsafe extern "C" fn thunk2_sum(outcome: *mut u8, env: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    // SAFETY: `a`/`b` hold owned `i64` values; thunk calling convention.
    unsafe {
        consume_env(env);
        let x = core::ptr::read_unaligned(a.cast::<i64>());
        let y = core::ptr::read_unaligned(b.cast::<i64>());
        write_i64_result(outcome, x.wrapping_add(y));
    }
    CallStatus::Ok.as_u8()
}

fn new_env_object(present: bool) -> *mut u8 {
    if present {
        // SAFETY: `TBB_PLAIN_DESC` is a valid static descriptor.
        unsafe { alloc_obj_local(&TBB_PLAIN_DESC) }.cast::<u8>()
    } else {
        core::ptr::null_mut()
    }
}

fn env_count(env: *mut u8) -> usize {
    if env.is_null() {
        0
    } else {
        // SAFETY: Callers pass a live env object.
        unsafe { (*env.cast::<ObjHeader>()).strong_count(Ordering::Acquire) }
    }
}

fn free_env(env: *mut u8) {
    // SAFETY: Callers transfer their last claim on `env` (null is a no-op).
    unsafe { rt_rc_dec(env.cast::<ObjHeader>()) };
}

fn build_i64_array(vals: &[i64], cyclic: bool) -> *mut BufferHeader {
    let mut b = ArrayBuilder::new(I64_OPS, cyclic, 0);
    for v in vals {
        // SAFETY: Both sides use the i64 scalar operations.
        unsafe { b.push(ElemBox::scalar(*v)) };
    }
    b.finish()
}

fn array_i64_at(arr: *const BufferHeader, i: usize) -> i64 {
    let mut out = 0i64;
    // SAFETY: Callers pass a live `Array<Int>` with `i < len`.
    unsafe { rt_array_get(arr, i, (&raw mut out).cast::<u8>()) };
    out
}

// ---------------------------------------------------------------------------
// Kani stubs for the global-registry ARC paths
// ---------------------------------------------------------------------------
//
// Kani 0.68 (std `nightly-2026-08-21`) cannot compile a harness that
// statically reaches a lazily initialised `std` static (`std::sync::Once`
// behind `OnceLock` / `LazyLock` / `RandomState`): `kani-compiler` ICEs at
// `intrinsics.rs:243`. The ARC final-release, suspect-buffer, and promotion
// entry points reach such statics (TLS worklist, `HashSet` discovery,
// weak/var-free registries), so TBB harnesses swap exactly those three
// functions for their production TLS-free kernels:
//
// - `destroy_object_iterative` -> `destroy_object_hooks_and_free` (the
//   production `drop_hook -> destroy_fields -> dealloc` pipeline);
// - `record_suspect_current` -> no-op (cycle-collector buffering only);
// - `rt_make_shared` -> `flip_unbuffered_header_to_shared` on the root
//   (TBB harness objects have no strong children).
//
// Run with `-Z stubbing`. Miri smoke runs execute the real functions.

#[cfg(kani)]
unsafe fn kani_destroy_object_model(obj: *mut ObjHeader) {
    if !obj.is_null() {
        // SAFETY: Forwarded from `destroy_object_iterative`'s contract.
        unsafe { crate::arc::destroy::destroy_object_hooks_and_free(obj) };
    }
}

#[cfg(kani)]
unsafe fn kani_record_suspect_model(_obj: *mut ObjHeader) {}

#[cfg(kani)]
unsafe extern "C" fn kani_make_shared_model(root: *mut ObjHeader) {
    // SAFETY: Forwarded from `rt_make_shared`'s contract (live root).
    unsafe {
        if !root.is_null() && (*root).count.load(Ordering::Acquire) > 0 {
            crate::arc::header::flip_unbuffered_header_to_shared(root);
        }
    }
}

// ---------------------------------------------------------------------------
// arc/rt_handle.rs
// ---------------------------------------------------------------------------

/// A second initializer can finish between the first caller's load and
/// compare-exchange. Keep both reader pins until the loser is destroyed.
/// This selects the order of publication, without modeling CPU reordering.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_module_handle_publication() {
    #[cfg(kani)]
    check_publication(kani::any());
    #[cfg(not(kani))]
    for overtaken in [false, true] {
        check_publication(overtaken);
    }
}

fn check_publication(overtaken: bool) {
    use crate::arc::rt_handle::module_handle;
    use core::sync::atomic::AtomicPtr;

    let before = PROBE_DROPS.load(Ordering::SeqCst);
    let slot = AtomicPtr::new(core::ptr::null_mut());
    let mut other = core::ptr::null_mut();
    // SAFETY: Only module_handle accesses the dedicated slot. Each initializer
    // supplies a fresh shared Probe. We own every reader pin and simulate
    // process exit by consuming the slot after both readers have left.
    unsafe {
        let first = module_handle(&slot, || {
            let candidate = new_handle(&TBB_PROBE_DESC, Probe(0));
            if overtaken {
                other = module_handle(&slot, || new_handle(&TBB_PROBE_DESC, Probe(1)));
            }
            candidate
        });
        let winner = slot.load(Ordering::Acquire);
        assert!(!winner.is_null() && first == winner);
        assert!(if overtaken {
            other == winner
        } else {
            other.is_null()
        });
        assert!(
            PROBE_DROPS.load(Ordering::SeqCst) == before + usize::from(overtaken),
            "release the unpublished candidate before returning the winner"
        );
        assert!(
            (*winner).raw_count_word(Ordering::Acquire) == -2 - isize::from(overtaken),
            "each reader needs one pin in addition to the slot claim"
        );
        assert!(
            borrow_from_slot(&first.cast_const(), &TBB_PROBE_DESC)
                .is_some_and(|probe| probe.0 == u64::from(overtaken))
        );
        rt_rc_dec(first);
        rt_rc_dec(other);
        assert_eq!((*winner).raw_count_word(Ordering::Acquire), -1);
        rt_rc_dec(slot.into_inner());
    }
    assert!(
        PROBE_DROPS.load(Ordering::SeqCst) == before + 1 + usize::from(overtaken),
        "the published payload must outlive both reader pins"
    );
    #[cfg(kani)]
    {
        kani::cover!(overtaken, "the second initializer publishes first");
        kani::cover!(!overtaken, "the first initializer wins");
    }
}

/// Proves the handle payload word round-trips any pointer, `destroy_boxed`
/// drops the box exactly once (second call and null are no-ops), and a full
/// `new_handle` / `handle_ref` / `OwnedHandle` lifecycle conserves strong
/// counts, rejects foreign type IDs, and destroys the payload exactly once on
/// final release.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_rt_handle_payload_roundtrip() {
    let addr: usize = kani::any();
    let value: u64 = kani::any();
    let extra_clone: bool = kani::any();
    let transfer: bool = kani::any();

    // 1. Raw payload word round-trip.
    let mut word: *mut u64 = core::ptr::null_mut();
    let wp = (&raw mut word).cast::<u8>();
    let target = core::ptr::without_provenance_mut::<u64>(addr);
    // SAFETY: `wp` is the aligned, writable/readable stack word `word`.
    let back = unsafe {
        write_payload_word::<u64>(wp, target);
        read_payload_word::<u64>(wp)
    };
    assert_eq!(back.addr(), addr);

    // 2. Use the actual destruction hook installed on a fresh handle.
    let handle = new_owned_handle(&TBB_PROBE_DESC, Probe(value));
    let obj = handle.into_raw();
    assert!(!obj.is_null());
    // SAFETY: The handle transferred its live claim to us.
    let desc = unsafe { (*obj).desc() };
    assert_eq!(desc.size, HANDLE_OBJ_SIZE);
    assert_eq!(desc.payload_offset, OBJ_HEADER_SIZE);
    assert!(desc.flags.is_shareable());
    assert!(desc.destroy_fields.is_some(), "a handle needs a destructor");
    let Some(destroy) = desc.destroy_fields else {
        return;
    };
    let before = PROBE_DROPS.load(Ordering::SeqCst);
    let mut slot: *mut Probe = Box::into_raw(Box::new(Probe(value)));
    let sp = (&raw mut slot).cast::<u8>();
    destroy(sp);
    assert_eq!(PROBE_DROPS.load(Ordering::SeqCst), before + 1);
    // SAFETY: `sp` still points to the live stack word.
    assert!(unsafe { read_payload_word::<Probe>(sp) }.is_null());
    destroy(sp);
    destroy(core::ptr::null_mut());
    assert_eq!(PROBE_DROPS.load(Ordering::SeqCst), before + 1);

    // 3. Full ARC handle lifecycle.
    assert_eq!(
        HANDLE_OBJ_SIZE,
        OBJ_HEADER_SIZE + core::mem::size_of::<usize>()
    );
    let before = PROBE_DROPS.load(Ordering::SeqCst);
    // SAFETY: `obj` is a live handle we own (`+1`).
    unsafe {
        assert!((*obj).is_shared(Ordering::Acquire));
        assert!(
            (*obj).strong_count(Ordering::Acquire) == 1,
            "a fresh handle must transfer exactly its initial claim"
        );
        assert!(
            borrow_from_slot::<Probe>(&obj.cast_const(), &TBB_PROBE_DESC)
                .is_some_and(|p| p.0 == value)
        );
        assert!(borrow_from_slot(&obj.cast_const(), &TBB_OTHER_DESC).is_none());
        assert!(
            borrow_from_slot(&obj.cast_const(), &TBB_SAME_ID).is_none(),
            "a duplicate ID must not admit the wrong payload"
        );
        assert!(borrow_from_slot::<Probe>(&core::ptr::null(), &TBB_PROBE_DESC).is_none());
        assert!(OwnedHandle::retain(core::ptr::null_mut()).is_none());
    }
    // SAFETY: `obj` is live.
    let held = unsafe { OwnedHandle::retain(obj) };
    assert!(held.is_some());
    if let Some(held) = held {
        assert_eq!(held.as_ptr(), obj);
        assert!(held.payload(&TBB_PROBE_DESC).is_some_and(|p| p.0 == value));
        // SAFETY: `obj` is live while `held` exists.
        assert_eq!(unsafe { (*obj).strong_count(Ordering::Acquire) }, 2);
        let cloned = if extra_clone {
            Some(held.clone())
        } else {
            None
        };
        let expect = 2 + usize::from(extra_clone);
        // SAFETY: `obj` is live.
        assert_eq!(unsafe { (*obj).strong_count(Ordering::Acquire) }, expect);
        let raw = held.clone().into_raw();
        // SAFETY: `raw` is a fresh `+1` claim we release immediately.
        unsafe {
            assert_eq!((*obj).strong_count(Ordering::Acquire), expect + 1);
            rt_rc_dec(raw);
        }
        let held = if transfer {
            let raw = held.into_raw();
            // SAFETY: `raw` carries exactly the claim released by `into_raw`;
            // re-wrap it with a fresh claim and drop the transferred one.
            unsafe {
                let rewrapped = OwnedHandle::retain(raw);
                rt_rc_dec(raw);
                rewrapped
            }
        } else {
            Some(held)
        };
        // SAFETY: `obj` is live.
        assert_eq!(unsafe { (*obj).strong_count(Ordering::Acquire) }, expect);
        drop(cloned);
        drop(held);
    }
    // SAFETY: `obj` is live with exactly our original claim.
    unsafe {
        assert_eq!((*obj).strong_count(Ordering::Acquire), 1);
        assert_eq!(PROBE_DROPS.load(Ordering::SeqCst), before);
        rt_rc_dec(obj);
    }
    assert_eq!(PROBE_DROPS.load(Ordering::SeqCst), before + 1);
    #[cfg(kani)]
    {
        kani::cover!(transfer && extra_clone, "transfer while a clone survives");
        kani::cover!(transfer && !extra_clone, "transfer the only guard");
        kani::cover!(!transfer && extra_clone, "two guards released by Drop");
        kani::cover!(!transfer && !extra_clone, "one guard released by Drop");
    }
}

// ---------------------------------------------------------------------------
// stream/elem_box.rs
// ---------------------------------------------------------------------------

/// Proves that a transfer copies exactly the bytes of its elements, retain/release hooks
/// run exactly once per claim (conservation across `from_borrowed`,
/// `clone_value`, `copy_into`, `move_into`, `from_owned`, `forget_value`),
/// promotion visits each live value once and promotes pointer-sized handles,
/// and the inline/heap layout predicates are consistent.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(17))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_elem_box_kernels() {
    // 1. Byte copy: exactly `n` bytes, the rest untouched.
    let src: [u8; 8] = kani::any();
    let mut dst: [u8; 8] = kani::any();
    let orig = dst;
    let n = bounded(8);
    let bytes = array_elem_ops_copy::<u8>();
    // SAFETY: Both stack arrays hold 8 bytes and `n <= 8`; they are disjoint.
    unsafe { transfer(&bytes, src.as_ptr(), dst.as_mut_ptr(), n, Transfer::Copy) };
    for (i, ((d, s), o)) in dst.iter().zip(src.iter()).zip(orig.iter()).enumerate() {
        if i < n {
            assert_eq!(d, s);
        } else {
            assert_eq!(d, o);
        }
    }

    // 2. Hook kernels: `None` hooks are no-ops, `Some` hooks run once.
    let (r0, l0) = (retains(), releases());
    let mut scratch = [0u8; 16];
    // SAFETY: Scalar ops have no hooks; counted hooks ignore the pointer.
    unsafe {
        retain(&I64_OPS, scratch.as_ptr());
        release(&I64_OPS, scratch.as_mut_ptr());
        elem_promote(scratch.as_mut_ptr(), &I64_OPS);
        retain(&COUNTED16_OPS, scratch.as_ptr());
        release(&COUNTED16_OPS, scratch.as_mut_ptr());
        // Retainable, non-pointer-sized, no visitor: promotion is a no-op.
        elem_promote(scratch.as_mut_ptr(), &COUNTED16_OPS);
    }
    assert_eq!(retains(), r0 + 1);
    assert_eq!(releases(), l0 + 1);

    // 3. ElemBox claim conservation.
    let v: [u8; 16] = kani::any();
    let mv: bool = kani::any();
    let forget: bool = kani::any();
    let (r0, l0) = (retains(), releases());
    // SAFETY: `v` holds 16 initialized bytes.
    let b1 = unsafe { ElemBox::from_borrowed(v.as_ptr(), COUNTED16_OPS) };
    assert!(b1.is_live());
    let b2 = b1.clone_value();
    assert!(b2.is_live());
    assert_eq!(retains(), r0 + 2);
    let mut out = [0u8; 16];
    if mv {
        // SAFETY: `out` is writable for 16 bytes; the claim moves into `out`.
        unsafe { b2.move_into(out.as_mut_ptr()) };
        assert_eq!(out, v);
        assert_eq!(releases(), l0);
        // SAFETY: `out` now owns the moved claim; release it once.
        unsafe { release(&COUNTED16_OPS, out.as_mut_ptr()) };
    } else {
        // SAFETY: `out` is writable; `copy_into` retains for the copy.
        unsafe { b2.copy_into(out.as_mut_ptr()) };
        assert_eq!(out, v);
        assert_eq!(retains(), r0 + 3);
        // SAFETY: The copy in `out` owns one claim; release it once.
        unsafe { release(&COUNTED16_OPS, out.as_mut_ptr()) };
        drop(b2);
    }
    drop(b1);
    let r_now = retains() - r0;
    let l_now = releases() - l0;
    assert_eq!(r_now, l_now);

    // `from_owned` adopts without retaining; drop releases once unless the
    // claim was forgotten (moved into a consuming callee).
    let (r0, l0) = (retains(), releases());
    // SAFETY: `v` is an owned 16-byte value we never release ourselves.
    let mut owned = unsafe { ElemBox::from_owned(v.as_ptr(), COUNTED16_OPS) };
    if forget {
        owned.forget_value();
        assert!(!owned.is_live());
    }
    drop(owned);
    assert_eq!(retains(), r0);
    assert_eq!(releases(), l0 + usize::from(!forget));

    // 4. Scalar round trips (inline storage) and size-checked reads.
    let x: i64 = kani::any();
    let b = ElemBox::scalar(x);
    let flag: bool = kani::any();
    let bb = ElemBox::scalar(u8::from(flag));
    let unit = ElemBox::scalar(());
    assert!(unit.is_live());
    let uninit = ElemBox::new_uninit(I64_OPS);
    assert!(!uninit.is_live());
    // SAFETY: A read of a live, sufficiently large slot always uses the
    // scalar's own type. Vacant or short slots must reject before reading.
    unsafe {
        assert_eq!(b.read_prefix::<i64>(), Some(x));
        assert_eq!(bb.read_prefix::<u8>(), Some(u8::from(flag)));
        assert!(
            b.read_prefix::<u128>().is_none(),
            "a short slot must refuse a wide read"
        );
        assert!(
            uninit.read_prefix::<i64>().is_none(),
            "a vacant slot must refuse a read"
        );
        assert_eq!(unit.read_prefix::<()>(), Some(()));
    }

    // 5. A u128 forces the heap path on Finch targets.
    let w: u128 = kani::any();
    let wb = ElemBox::scalar(w);
    assert!(!fits_inline(size_of::<u128>(), align_of::<u128>()));
    // SAFETY: The wide slot was initialized with an entire u128.
    assert_eq!(unsafe { wb.read_prefix::<u128>() }, Some(w));
    assert_eq!(wb.as_ptr().addr() % 16, 0);

    // 6. Promotion: visitor runs once per live value; non-live boxes skip.
    let v0 = ELEM_VISITS.load(Ordering::SeqCst);
    // SAFETY: `v` holds 16 initialized bytes.
    let mut pv = unsafe { ElemBox::from_borrowed(v.as_ptr(), VISITED16_OPS) };
    pv.promote();
    assert_eq!(ELEM_VISITS.load(Ordering::SeqCst), v0 + 1);
    let mut dead = ElemBox::new_uninit(VISITED16_OPS);
    dead.promote();
    assert_eq!(ELEM_VISITS.load(Ordering::SeqCst), v0 + 1);
    drop(pv);
    drop(dead);

    // Pointer-sized retainable values are promoted as one ARC handle.
    let child = new_env_object(true).cast::<ObjHeader>();
    let mut handle_slot: *mut ObjHeader = child;
    // SAFETY: `handle_slot` holds a live handle owned by this task.
    unsafe {
        assert!(!(*child).is_shared(Ordering::Acquire));
        elem_promote((&raw mut handle_slot).cast::<u8>(), &HANDLE_OPS);
        assert!((*child).is_shared(Ordering::Acquire));
        assert_eq!((*child).strong_count(Ordering::Acquire), 1);
    }
    free_env(child.cast::<u8>());

    // 7. Layout predicates and validated ops reads.
    let size = bounded(64);
    let align = 1usize << bounded(5);
    assert_eq!(fits_inline(size, align), size <= 32 && align <= 8);
    let ops = ElemOps {
        elem_size: size,
        elem_align: align,
        retain: None,
        release: None,
        visit_strong: None,
        ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
    };
    assert!(ops_layout_ok(&ops));
    assert!(!ops_layout_ok(&ElemOps {
        elem_align: 0,
        ..ops
    }));
    assert!(!ops_layout_ok(&ElemOps {
        elem_align: 3,
        ..ops
    }));
    // SAFETY: `I64_OPS` is a readable, valid ops table.
    let read = unsafe { read_ops(&I64_OPS, "kani") };
    assert_eq!((read.elem_size, read.elem_align), (8, 8));
}

// ---------------------------------------------------------------------------
// stream/thunk.rs
// ---------------------------------------------------------------------------

/// Proves `Closure::capture` rejects null thunks, retains and promotes the env
/// once, every call retains the env exactly once for the consuming callee
/// (net zero), argument claims move into the callee without a runtime
/// release, results are adopted only on `Ok`, and drop releases the capture
/// claim exactly once.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_thunk_env_claims() {
    let with_env: bool = kani::any();
    let arity = bounded(3);
    let cancel: bool = kani::any();
    let x: i64 = kani::any();
    let y: i64 = kani::any();

    // SAFETY: All successful thunks in this fixture write one complete i64.
    let read_int = |value: ElemBox| unsafe { value.read_prefix::<i64>() };
    match arity {
        0 => {
            let code: RtNullaryThunk = if cancel { thunk0_cancel } else { thunk0_ok };
            check_env_claims(with_env, code, |closure| {
                let r = closure.call0(I64_OPS);
                if cancel {
                    assert!(r.is_err());
                } else {
                    assert!(r.is_ok_and(|b| read_int(b) == Some(42)));
                }
            });
        }
        1 => check_env_claims(with_env, thunk1_inc as RtUnaryThunk, |closure| {
            let r = closure.call1(ElemBox::scalar(x), I64_OPS);
            assert!(r.is_ok_and(|b| read_int(b) == Some(x.wrapping_add(1))));
        }),
        2 => check_env_claims(with_env, thunk2_sum as RtBinaryThunk, |closure| {
            let r = closure.call2(ElemBox::scalar(x), ElemBox::scalar(y), I64_OPS);
            assert!(r.is_ok_and(|b| read_int(b) == Some(x.wrapping_add(y))));
        }),
        _ => check_env_claims(
            with_env,
            thunk1_consume_counted as RtUnaryThunk,
            |closure| {
                let (r0, l0) = (retains(), releases());
                let raw = [0u8; 16];
                // SAFETY: `raw` holds 16 initialized bytes.
                let arg = unsafe { ElemBox::from_borrowed(raw.as_ptr(), COUNTED16_OPS) };
                let r = closure.call1(arg, I64_OPS);
                assert!(r.is_ok_and(|b| read_int(b) == Some(7)));
                // One retain (borrowed copy) and exactly one release (by the callee).
                assert_eq!(retains(), r0 + 1);
                assert_eq!(releases(), l0 + 1);
            },
        ),
    }
}

/// Counts the claims on the environment before, during and after one call.
fn check_env_claims<F>(with_env: bool, code: F, call: impl FnOnce(&Closure<F>)) {
    let env = new_env_object(with_env);
    // SAFETY: A missing thunk is rejected before `env` is touched.
    assert!(unsafe { Closure::<F>::capture(None, env) }.is_none());
    assert_eq!(env_count(env), usize::from(with_env));

    // SAFETY: The code has the slot types used by `call`. `env` is null or live.
    let closure = unsafe { Closure::capture(Some(code), env) };
    assert!(closure.is_some());
    let Some(closure) = closure else {
        free_env(env);
        return;
    };
    if with_env {
        assert_eq!(env_count(env), 2);
        // SAFETY: `env` is live.
        assert!(unsafe { (*env.cast::<ObjHeader>()).is_shared(Ordering::Acquire) });
    }
    call(&closure);
    // Every call's env retain was consumed by the callee.
    assert_eq!(env_count(env), 2 * usize::from(with_env));
    drop(closure);
    assert_eq!(env_count(env), usize::from(with_env));
    free_env(env);
}

// ---------------------------------------------------------------------------
// Filter predicate result
// ---------------------------------------------------------------------------

/// The filter slot is a single Bool byte. A cancelled call writes no result.
unsafe extern "C" fn predicate(out: *mut u8, _: *mut u8, arg: *mut u8) -> u8 {
    // SAFETY: This fixture passes one i64 argument and a null environment.
    let n = unsafe { arg.cast::<i64>().read_unaligned() };
    if n < 0 {
        return CallStatus::Cancel.as_u8();
    }
    // SAFETY: The unary thunk receives at least one byte after the header.
    unsafe { out.add(OUTCOME_HEADER_SIZE).write(u8::from(n > 0)) };
    CallStatus::Ok.as_u8()
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
pub(super) fn proof_stream_predicate_result() {
    #[cfg(kani)]
    check_predicate(kani::any());
    #[cfg(not(kani))]
    for input in [-1, 0, 1] {
        check_predicate(input);
    }
}

fn check_predicate(input: i64) {
    // SAFETY: This is a unary i64 -> Bool thunk without a capture.
    let closure =
        unsafe { Closure::<RtUnaryThunk>::capture(Some(predicate), core::ptr::null_mut()) };
    assert!(closure.is_some(), "a valid predicate must be captured");
    let Some(closure) = closure else {
        return;
    };
    let result = closure.call_predicate(ElemBox::scalar(input));
    assert!(
        result.ok() == (input >= 0).then_some(input != 0),
        "a filter must preserve true, false and cancellation"
    );
    #[cfg(kani)]
    {
        kani::cover!(result == Ok(true), "keep the item");
        kani::cover!(result == Ok(false), "discard the item");
        kani::cover!(result.is_err(), "cancel without a result");
    }
}

// ---------------------------------------------------------------------------
// scope/pool.rs
// ---------------------------------------------------------------------------

/// The CAS step respects the limit. Six symbolic acquire, release or handoff
/// operations conserve `active == holders <= limit`. A sibling can only run
/// inline if its caller already owns a slot and is still active.
#[cfg_attr(kani, kani::unwind(7))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_pool_slot_quota_and_sibling_decision() {
    // 1. Pure CAS step.
    let cur: usize = kani::any();
    let limit: usize = kani::any();
    match slot_claim_step(cur, limit) {
        Some(next) => {
            assert!(cur < limit);
            assert_eq!(next, cur + 1);
            assert!(next <= limit);
        }
        None => {
            assert!(cur >= limit);
        }
    }

    // 2. Quota model driven by the production step (bounded pool).
    let lim = 1 + bounded(2);
    let mut active = 0usize;
    let mut holders = 0usize;
    let mut waiting = 0usize;
    for _ in 0..6 {
        let acquire: bool = kani::any();
        if acquire {
            match slot_claim_step(active, lim) {
                Some(next) if waiting == 0 => {
                    active = next;
                    holders += 1;
                }
                _ => waiting += 1,
            }
        } else if holders > 0 {
            holders -= 1;
            if waiting > 0 {
                // Downstream-first hand-off: the slot moves to a waiter.
                waiting -= 1;
                holders += 1;
            } else {
                active -= 1;
            }
        }
        assert!(active <= lim);
        assert_eq!(active, holders);
        // Waiters only exist while the pool is saturated.
        assert!(waiting == 0 || active == lim);
    }

    // 3. Sibling decision table (exhaustive over symbolic inputs).
    let claimed: bool = kani::any();
    let owns: bool = kani::any();
    let interrupted: bool = kani::any();
    let mut releases = 0;
    let (action, token) = settle_sibling(claimed, owns, interrupted, 7, || releases += 1);
    let spawn = claimed && !interrupted;
    let inline = !claimed && owns && !interrupted;
    assert!(
        (action == SiblingAdmission::Spawn) == spawn,
        "a live grant starts a new child"
    );
    assert!(
        (action == SiblingAdmission::Inline) == inline,
        "inline work needs a live parent slot and no new grant"
    );
    assert!(
        (action == SiblingAdmission::Cancelled) == (!spawn && !inline),
        "cancel when neither execution path is available"
    );
    assert!(
        token == spawn.then_some(7),
        "only a spawned child receives the pool token"
    );
    assert!(
        releases == i32::from(claimed && interrupted),
        "return exactly the grant lost to cancellation"
    );
    #[cfg(kani)]
    {
        kani::cover!(interrupted && !owns && releases == 1);
        kani::cover!(interrupted && owns && releases == 0);
        kani::cover!(action == SiblingAdmission::Inline);
        kani::cover!(token == Some(7));
        kani::cover!(!interrupted && action == SiblingAdmission::Cancelled);
    }
}

#[cfg(kani)]
fn reject_slot_update(_: u64, _: bool) {
    panic!("a null sibling token cannot change task ownership");
}

#[cfg(kani)]
fn reject_slot_release(_: &crate::scope::pool::PoolInner) {
    panic!("a null sibling token has no quota slot to release");
}

/// Neither a null nor a foreign handle projects to a pool. Keep this direct
/// check separate so the quota model's six iterations do not also unroll
/// unrelated pool teardown paths. A null sibling token must not touch
/// either task-local state or a slot. Miri exercises the live pool lifecycle.
#[cfg_attr(kani, kani::stub(crate::scope::pool::mark_owned, reject_slot_update))]
#[cfg_attr(
    kani,
    kani::stub(crate::scope::pool::PoolInner::release_raw, reject_slot_release)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_pool_handle_projection() {
    let foreign = new_handle(&TBB_OTHER_DESC, 5u64);
    // SAFETY: Null and the live foreign handle are valid inputs.
    unsafe {
        assert!(pool_inner_of(core::ptr::null()).is_none());
        rt_pool_sibling_enter(core::ptr::null_mut());
        crate::scope::pool::rt_pool_abandon_sibling(core::ptr::null_mut());
        rt_pool_release_sibling(core::ptr::null_mut());
        assert_eq!(rt_pool_limit(core::ptr::null()), -1);
        assert_eq!(rt_pool_limit(foreign), -1);
        assert!(pool_inner_of(foreign).is_none());
        assert_eq!((*foreign).strong_count(Ordering::Acquire), 1);
        rt_rc_dec(foreign);
    }
}

// ---------------------------------------------------------------------------
// stream/mod.rs (cursor handles)
// ---------------------------------------------------------------------------

/// Finite source yielding `n` `Int`s then `Eof` (or `Cancel`).
struct CountdownSource {
    vals: [i64; 3],
    n: usize,
    cancel_at_end: bool,
}

struct CountdownCursor {
    vals: [i64; 3],
    idx: usize,
    n: usize,
    cancel_at_end: bool,
}

impl Cursor for CountdownCursor {
    fn next(&mut self) -> Pull {
        if self.idx < self.n {
            let v = self.vals[self.idx];
            self.idx += 1;
            Pull::Item(ElemBox::scalar(v))
        } else if self.cancel_at_end {
            Pull::Cancel
        } else {
            Pull::Eof
        }
    }

    fn close(&mut self) {
        CURSOR_CLOSES.fetch_add(1, Ordering::SeqCst);
    }
}

impl Source for CountdownSource {
    fn open(&self, _ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(CountdownCursor {
            vals: self.vals,
            idx: 0,
            n: self.n,
            cancel_at_end: self.cancel_at_end,
        })
    }
}

// Neither null nor a handle with the wrong descriptor can reach a cursor's
// mutex or virtual dispatch. Assert that boundary instead of asking CBMC to
// unfold every possible stream implementation behind the vtable. The real
// entry points, handle checks, return status and writes all remain in scope.
#[cfg(kani)]
fn reject_cursor_pull(_: &crate::stream::CursorData) -> Pull {
    assert!(false, "invalid handle reached cursor pull");
    Pull::Eof
}

#[cfg(kani)]
fn reject_cursor_close(_: &crate::stream::CursorData) {
    assert!(false, "invalid handle reached cursor close");
}

/// A close can win before, during or after a pull. Exactly one site
/// receives the cursor to close and a nested pull never steals it.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_cursor_cancel_during_pull() {
    use crate::stream::CursorSlot;
    let value: u64 = kani::any();
    let mut slot = CursorSlot::Ready(value);
    let before = if kani::any() { slot.close() } else { None };
    let pull = slot.take();
    assert_eq!(pull.is_some(), before.is_none());
    assert!(slot.take().is_none());
    let during: bool = kani::any();
    if during {
        assert!(slot.close().is_none());
    }
    let abandoned = pull.and_then(|owned| slot.restore(owned).err());
    assert_eq!(abandoned.is_some(), during && before.is_none());
    let after = slot.close();
    let owners =
        u8::from(before.is_some()) + u8::from(abandoned.is_some()) + u8::from(after.is_some());
    assert_eq!(owners, 1);
    assert_eq!(before.or(abandoned).or(after), Some(value));
    assert!(slot.close().is_none());
    assert!(slot.take().is_none());
}

/// A null handle acts like an exhausted cursor and must never
/// dispatch to a live cursor. Miri exercises real opened cursors, including
/// item delivery, cancellation and close, in `lifecycle_stream_cursor`.
#[cfg_attr(kani, kani::stub(crate::stream::CursorData::pull, reject_cursor_pull))]
#[cfg_attr(
    kani,
    kani::stub(crate::stream::CursorData::close, reject_cursor_close)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_cursor_lifecycle() {
    // A null handle behaves as an exhausted cursor.
    let mut has: u8 = 9;
    let mut out: i64 = 42;
    let out_ptr = (&raw mut out).cast::<u8>();
    // SAFETY: Null handle; `has`/`out` are writable locals.
    unsafe {
        assert_eq!(
            rt_stream_cursor_next(core::ptr::null_mut(), &raw mut has, out_ptr),
            CallStatus::Ok.as_u8()
        );
        assert_eq!(has, 0);
        assert_eq!(out, 42);
        rt_stream_cursor_close(core::ptr::null_mut());
        assert_eq!(
            rt_stream_cursor_next(
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut()
            ),
            CallStatus::Ok.as_u8()
        );
    }

    // SAFETY: Null stands for an empty source.
    unsafe { drop(source_of(core::ptr::null())) };
}

#[cfg(kani)]
static WRONG_HANDLE: core::sync::atomic::AtomicPtr<ObjHeader> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[cfg(kani)]
fn wrong_handle_reached(_: &str) -> ! {
    let foreign = WRONG_HANDLE.load(Ordering::Relaxed);
    // SAFETY: The harness keeps this object live and never releases it.
    let count = unsafe { (*foreign).strong_count(Ordering::Relaxed) };
    assert_eq!(count, 1, "retained an object of another kind");
    kani::cover!(true, "an object of another kind stops the program");
    kani::assume(false);
    loop {}
}

/// An object of another kind never acts as an empty stream or cursor. Every
/// entry stops before it touches the count or the payload. A child process
/// checks the message in `stream::tests`.
#[cfg(kani)]
#[kani::stub(crate::stream::CursorData::pull, reject_cursor_pull)]
#[kani::stub(crate::stream::CursorData::close, reject_cursor_close)]
#[kani::stub(crate::trap::wrong_handle, wrong_handle_reached)]
#[kani::unwind(2)]
#[kani::proof]
pub(super) fn proof_stream_wrong_handle_traps() {
    let foreign = new_handle(&TBB_OTHER_DESC, kani::any::<u64>());
    WRONG_HANDLE.store(foreign, Ordering::Relaxed);
    // SAFETY: `foreign` is a live shared handle of a different type.
    unsafe {
        match kani::any::<u8>() {
            0 => core::mem::forget(source_of(foreign)),
            1 => {
                rt_stream_cursor_next(foreign, core::ptr::null_mut(), core::ptr::null_mut());
            }
            _ => rt_stream_cursor_close(foreign),
        }
    }
    assert!(false, "an object of another kind passed for a stream");
}

// ---------------------------------------------------------------------------
// stream/pipe.rs (ArrayBuilder)
// ---------------------------------------------------------------------------

/// An empty noncyclic builder exports a null buffer as a raw result or
/// a live ARC slot. A discarded builder releases no elements. Populated
/// batches and cyclic allocation are checked in the native and Miri tests.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_pipe_and_array_builder() {
    // A noncyclic empty builder finishes to null.
    let finish_builder: bool = kani::any();
    let cap_hint: usize = kani::any();
    let initial = initial_batch_capacity(cap_hint);
    assert!((1..=4).contains(&initial));
    assert!(initial <= cap_hint.max(1));
    let b = ArrayBuilder::new(I64_OPS, false, cap_hint);
    let arr = b.finish();
    assert!(arr.is_null());
    // SAFETY: `rt_array_len` accepts null and returns 0.
    assert_eq!(unsafe { rt_array_len(arr) }, 0);

    let item = ArrayBuilder::new(I64_OPS, false, cap_hint).finish_item();
    // SAFETY: finish_item initialized an entire array handle slot.
    let buffer = unsafe { item.read_prefix::<*mut BufferHeader>() };
    assert_eq!(buffer, Some(core::ptr::null_mut()));
    drop(item);

    // Unfinished empty builder drops cleanly.
    let (r0, l0) = (retains(), releases());
    let cb = ArrayBuilder::new(COUNTED16_OPS, false, cap_hint);
    if finish_builder {
        assert!(cb.finish().is_null());
    } else {
        drop(cb);
    }
    assert_eq!(retains() - r0, 0);
    assert_eq!(releases() - l0, 0);
}

// ---------------------------------------------------------------------------
// stream/lazy.rs
// ---------------------------------------------------------------------------

#[cfg(kani)]
unsafe fn reject_snapshot_destroy(_: *mut ObjHeader) {
    assert!(false, "the caller still owns the array snapshot");
}

/// Retaining a stream snapshot promotes a local array or keeps a shared
/// array shared. The original owner outlives the read and the source.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, reject_snapshot_destroy)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
pub(super) fn proof_stream_array_capture() {
    #[cfg(kani)]
    check_array_capture(kani::any(), kani::any());
    #[cfg(not(kani))]
    for shared in [false, true] {
        check_array_capture(shared, 42);
    }
}

// A caller-owned one-element buffer. The independent claim keeps the
// stack storage alive. Its scalar element has no children to promote.
fn check_array_capture(shared: bool, value: i64) {
    use crate::collections::array::{ARRAY_ACYCLIC_DESC, ArrayMeta};
    #[repr(C)]
    struct One {
        header: BufferHeader,
        meta: ArrayMeta,
        value: i64,
    }
    let array = One {
        header: if shared {
            BufferHeader::new_shared(&ARRAY_ACYCLIC_DESC, 1, 1)
        } else {
            BufferHeader::new_local(&ARRAY_ACYCLIC_DESC, 1, 1)
        },
        meta: ArrayMeta {
            ops: I64_OPS,
            data_offset: core::mem::offset_of!(One, value),
            total_alloc_size: core::mem::size_of::<One>(),
            alloc_align: core::mem::align_of::<One>(),
        },
        value,
    };
    let header = &array.header.header;
    // SAFETY: The complete initialized array stays live through source
    // destruction. Only this task accesses its initial local claim.
    let source = unsafe { ArraySource::retain((&raw const array).cast(), I64_OPS) };
    assert!(
        header.raw_count_word(Ordering::Acquire) == -2,
        "capture must retain and promote the borrowed array"
    );
    assert_eq!(source.len(), 1);
    // SAFETY: The initialized first array element is one i64.
    assert_eq!(unsafe { source.get(0).read_prefix::<i64>() }, Some(value));
    drop(source);
    assert!(
        header.raw_count_word(Ordering::Acquire) == -1,
        "dropping the source must leave the caller's shared claim"
    );
    #[cfg(kani)]
    {
        kani::cover!(!shared, "promote a local snapshot");
        kani::cover!(shared, "retain an already shared snapshot");
    }
}

/// Proves `range_step` yields only in-range values, advances by exactly one,
/// never overflows (including at `i64::MAX`), and terminates; `batch_full` is
/// the `>=` boundary. Check the empty array source and the field order
/// and ownership of a zipped pair.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
// Comparing every byte of the 16-byte left field also unwinds memcmp.
#[cfg_attr(kani, kani::unwind(17))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_lazy_sources() {
    // 1. Single range step.
    let next: Option<i64> = if kani::any::<bool>() {
        Some(kani::any())
    } else {
        None
    };
    let end: i64 = kani::any();
    let inclusive: bool = kani::any();
    match range_step(next, end, inclusive) {
        Some((cur, following)) => {
            assert_eq!(Some(cur), next);
            assert!(if inclusive { cur <= end } else { cur < end });
            match following {
                Some(f) => {
                    assert_eq!(f, cur + 1);
                    assert!(cur != end);
                }
                None => {
                    assert!(cur == end);
                }
            }
        }
        None => {
            if let Some(cur) = next {
                assert!(if inclusive { cur > end } else { cur >= end });
            }
        }
    }

    // 2. Termination near `i64::MAX` within `k + 1` steps.
    let k = i64::from(u8::try_from(bounded(2)).unwrap_or(0));
    let mut state = Some(i64::MAX - k);
    let mut yielded = 0i64;
    for _ in 0..4 {
        match range_step(state, i64::MAX, true) {
            Some((v, nxt)) => {
                assert_eq!(v, i64::MAX - k + yielded);
                yielded += 1;
                state = nxt;
            }
            None => break,
        }
    }
    assert_eq!(yielded, k + 1);
    assert!(range_step(state, i64::MAX, true).is_none());

    // 3. Batch boundary.
    let len: usize = kani::any();
    let max: usize = kani::any();
    assert_eq!(batch_full(len, max), len >= max);

    // 4. Empty sources have no claim to retain or release.
    // SAFETY: Null arrays are explicitly supported.
    let empty = unsafe { ArraySource::retain(core::ptr::null(), I64_OPS) };
    assert_eq!(empty.len(), 0);

    // 5. Zipping moves both claims into a single owned pair. The counted
    // field is followed by an independent scalar at byte offset 16.
    let first: [u8; 16] = kani::any();
    let second: i64 = kani::any();
    let (before_retain, before_release) = (retains(), releases());
    // SAFETY: The counted hooks only observe ownership of these bytes.
    let left = unsafe { ElemBox::from_borrowed(first.as_ptr(), COUNTED16_OPS) };
    let right = ElemBox::scalar(second);
    let pair_ops = ElemOps {
        elem_size: 24,
        ..COUNTED16_OPS
    };
    // SAFETY: Fields occupy [0,16) and [16,24), with alignment 8. The
    // counted hook describes the only retainable field at offset zero.
    let pair = unsafe { crate::stream::inline::zip_pair(left, right, pair_ops, 16) };
    // SAFETY: The first field consists of exactly 16 initialized bytes.
    assert_eq!(unsafe { pair.read_prefix::<[u8; 16]>() }, Some(first));
    // SAFETY: The second field is an initialized, aligned i64.
    assert_eq!(
        unsafe { pair.as_ptr().add(16).cast::<i64>().read() },
        second
    );
    assert_eq!(retains(), before_retain + 1);
    assert_eq!(releases(), before_release);
    drop(pair);
    assert_eq!(releases(), before_release + 1);
}

// ---------------------------------------------------------------------------
// stream/par_stage.rs
// ---------------------------------------------------------------------------

/// Proves `stage_sizing` always yields `workers >= 1` and `max_in_flight >= 1`
/// with the documented precedence and no overflow, and `finish_reduce` writes
/// the value on `Ok`, releases it exactly once for a null out-pointer, and
/// leaves the out-slot untouched on cancellation.
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_par_stage_sizing() {
    let limit: i64 = kani::any();
    let mif: i64 = kani::any();
    let pool_limit: usize = kani::any();
    let default: usize = kani::any();
    let (workers, max_in_flight) = stage_sizing(limit, mif, pool_limit, default);
    assert!(workers >= 1);
    assert!(max_in_flight >= 1);
    if limit > 0 {
        assert_eq!(i64::try_from(workers).ok(), Some(limit));
    } else if pool_limit > 0 {
        assert_eq!(workers, pool_limit);
    } else {
        assert_eq!(workers, default.max(1));
    }
    if mif > 0 {
        assert_eq!(i64::try_from(max_in_flight).ok(), Some(mif));
    } else {
        assert_eq!(max_in_flight, workers.saturating_mul(2));
    }

    let ceiling = worker_ceiling(workers, max_in_flight, pool_limit);
    assert!(ceiling > 0 && ceiling <= workers && ceiling <= max_in_flight);
    assert!(pool_limit == 0 || ceiling <= pool_limit);
    let previous: usize = kani::any();
    let started: usize = kani::any();
    if needs_worker(previous, started, ceiling) {
        let next = started + 1;
        assert!(next <= ceiling && next <= previous.saturating_add(1));
    } else {
        assert!(started >= ceiling || started > previous);
    }

    // finish_reduce
    let x: i64 = kani::any();
    let mut out: i64 = 0;
    // SAFETY: `out` is writable for one `i64`.
    let st = unsafe { finish_reduce(Ok(ElemBox::scalar(x)), (&raw mut out).cast::<u8>()) };
    assert_eq!(st, CallStatus::Ok.as_u8());
    assert_eq!(out, x);
    let mut untouched: i64 = 5;
    // SAFETY: `untouched` is writable.
    let st = unsafe { finish_reduce(Err(()), (&raw mut untouched).cast::<u8>()) };
    assert_eq!(st, CallStatus::Cancel.as_u8());
    assert_eq!(untouched, 5);
    let raw = [0u8; 16];
    let (r0, l0) = (retains(), releases());
    // SAFETY: `raw` holds 16 initialized bytes; null out releases the value.
    let st = unsafe {
        finish_reduce(
            Ok(ElemBox::from_borrowed(raw.as_ptr(), COUNTED16_OPS)),
            core::ptr::null_mut(),
        )
    };
    assert_eq!(st, CallStatus::Ok.as_u8());
    assert_eq!(retains(), r0 + 1);
    assert_eq!(releases(), l0 + 1);
}

// ---------------------------------------------------------------------------
// stream/merge_buf.rs
// ---------------------------------------------------------------------------

/// Proves `next_ready` returns a ready slot iff one exists, never skips a
/// ready slot in cyclic order from `start`, is total for every `start`, and
/// that the merge rotation serves every initially ready slot exactly once in
/// `n` picks (no head-of-line blocking). (Merge constructors spawn producers
/// and run as a Miri lifecycle check.)
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(6))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_merge_rotation() {
    let ready_all: [bool; 4] = kani::any();
    let n = bounded(4);
    let start: usize = kani::any();
    let ready = &ready_all[..n];
    match next_ready(n, start, |i| ready[i]) {
        Some(i) => {
            assert!(i < n);
            assert!(ready[i]);
            // Every slot strictly between `start` and `i` (cyclically) is idle.
            let s = start % n;
            let dist = (i + n - s) % n;
            for k in 0..dist {
                assert!(!ready[(s + k) % n]);
            }
        }
        None => {
            for r in ready {
                assert!(!*r);
            }
        }
    }

    // Rotation fairness without refills.
    let mut slots = ready_all;
    let initially = ready.iter().filter(|r| **r).count();
    let mut rr = if n == 0 { 0 } else { start % n };
    let mut served = 0usize;
    for _ in 0..n {
        if let Some(i) = next_ready(n, rr, |i| slots[i]) {
            assert!(slots[i]);
            slots[i] = false;
            served += 1;
            rr = (i + 1) % n;
        }
    }
    assert_eq!(served, initially);
    assert!(next_ready(n, rr, |i| slots[i]).is_none());
}

// ---------------------------------------------------------------------------
// stream/worklist.rs
// ---------------------------------------------------------------------------

/// Proves `shard_of` is total and in range for every hash, `worklist_finished`
/// holds exactly at quiescence, and a bounded worker/feeder model built on it
/// never underflows and terminates exactly when drained. (The feeder C ABI
/// shims reach the scheduler and run as Miri lifecycle checks.)
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_worklist_dedup_and_termination() {
    let h: u64 = kani::any();
    let s = shard_of(h);
    assert!(s < DEDUP_SHARDS);
    assert_eq!(u64::try_from(s).ok(), Some(h % 32));
    assert_eq!(DEDUP_SHARDS, 32);

    let q: usize = kani::any();
    let a: usize = kani::any();
    assert_eq!(worklist_finished(q, a), q == 0 && a == 0);
    let slots: usize = kani::any();
    let demand = worklist_demand(q, a, slots);
    assert!(demand >= a);
    assert!(demand - a <= q && demand - a <= slots);
    assert_eq!(demand == 0, a == 0 && (q == 0 || slots == 0));

    // Termination model: seeds + at most `budget` distinct pushed keys.
    let seeds = bounded(2);
    let budget = bounded(2);
    let mut queued = seeds;
    let mut active = 0usize;
    let mut pushes_left = budget;
    let mut finished = worklist_finished(queued, active);
    for _ in 0..8 {
        if finished {
            break;
        }
        let start_worker: bool = kani::any();
        let push_child: bool = kani::any();
        if start_worker && queued > 0 {
            queued -= 1;
            active += 1;
        } else if active > 0 {
            if push_child && pushes_left > 0 {
                pushes_left -= 1;
                queued += 1;
            }
            active -= 1;
        } else if queued > 0 {
            queued -= 1;
            active += 1;
        }
        finished = worklist_finished(queued, active);
    }
    // Each item needs at most two steps; 2 * (seeds + budget) <= 8.
    assert!(finished);
    assert_eq!((queued, active), (0, 0));
}

/// Proves that a task never adds a key that another task added while it
/// compared without the lock. Of two tasks, one adds its key first. It has
/// compared that key with the whole shard. This follows the other task.
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_worklist_keys_admitted_once() {
    let [first, faster, mine]: [u8; 3] = kani::any();
    let mut seen = Vec::with_capacity(3);
    seen.push(first);
    let mut compared = 0;
    let mut answer = None;
    for look in 0..3 {
        // Between two looks, the faster task may add its key.
        if look == 1 && faster != first && kani::any() {
            seen.push(faster);
        }
        match admit_or_compare(&mut seen, compared, mine, |key| *key) {
            Ok(()) => answer = Some(true),
            Err((key, unseen)) => {
                assert!(key == mine, "a refused key comes back");
                assert!(unseen.len() == 1, "only the new key is left to compare");
                if unseen[0] == mine {
                    answer = Some(false);
                }
                compared += unseen.len();
            }
        }
        if answer.is_some() {
            break;
        }
    }
    let copies = seen.iter().filter(|key| **key == mine).count();
    assert!(copies == 1, "each distinct key is admitted exactly once");
    assert!(answer.is_some(), "three looks are enough");
    #[cfg(kani)]
    {
        kani::cover!(
            seen.len() == 2 && faster == mine && first != mine,
            "both had the same new key"
        );
        kani::cover!(seen.len() == 3, "both keys were new");
        kani::cover!(answer == Some(false) && first == mine, "an old key");
    }
}

// ---------------------------------------------------------------------------
// collections/array_par.rs
// ---------------------------------------------------------------------------

/// Proves `auto_grain` is always `>= 1`, the fetch-add chunk cursor partitions
/// `0..len` into disjoint, in-bounds, gap-free chunks, `helper_count` is
/// `< workers` and never exceeds the chunk count. (`rt_array_par_map`'s
/// rejected-closure path reaches `Scope` and runs as a Miri lifecycle check.)
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_array_par_grain_and_cursor() {
    // Grain is total over every `(len, workers)` pair.
    let len: usize = kani::any();
    let workers: usize = kani::any();
    let g = auto_grain(len, workers);
    assert!(g >= 1);
    assert!(g <= len.max(1));
    if len <= workers.max(1).saturating_mul(4) {
        assert_eq!(g, 1);
    }

    // Helper count on bounded shapes (64-bit symbolic division is costly).
    let hlen = bounded(255);
    let hgrain = bounded(16);
    let hworkers = bounded(16);
    let hc = helper_count(hlen, hgrain, hworkers);
    let chunks = hlen.div_ceil(hgrain.max(1));
    assert!(hc < hworkers.max(1));
    assert!(hc <= chunks.saturating_sub(1));
    if chunks >= 1 && hworkers >= 1 {
        assert_eq!(hc, chunks.min(hworkers) - 1);
    }

    // Drive the same atomic claims as Job::work. Exact full-width bounds
    // and transitions after a failed callback are checked in array_claims.
    let plen = bounded(6);
    let pgrain = 1 + bounded(2);
    let cursor = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let mut covered = 0usize;
    for _ in 0..8 {
        match claim_chunk(&cursor, &failed, pgrain, plen) {
            Some((lo, hi)) => {
                assert_eq!(lo, covered);
                covered = hi;
            }
            None => break,
        }
    }
    assert_eq!(covered, plen);
}

// ---------------------------------------------------------------------------
// scope/race.rs
// ---------------------------------------------------------------------------

/// Proves exactly one of any sequence of claimers wins `race_claim`.
/// (`rt_tasks_par_race`'s null-thunk rejection and env release reach `Scope`
/// and run as a Miri lifecycle check.)
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_tasks_par_race_winner() {
    let preclaimed: bool = kani::any();
    let claimers = bounded(4);
    let winner = AtomicBool::new(preclaimed);
    let mut wins = 0usize;
    for _ in 0..claimers {
        if race_claim(&winner) {
            wins += 1;
        }
    }
    if preclaimed || claimers == 0 {
        assert_eq!(wins, 0);
    } else {
        assert_eq!(wins, 1);
    }
    assert_eq!(winner.load(Ordering::SeqCst), preclaimed || claimers > 0);
}

// ---------------------------------------------------------------------------
// scope/cancellation.rs (C ABI)
// ---------------------------------------------------------------------------

/// Proves the `withCancellation` status mapping (ancestor dominates, then
/// completion). (Handle shims lock `std::sync::Mutex` / reach the scheduler
/// and run as a Miri lifecycle check: null and foreign handles are never
/// cancelled, live handles cancel idempotently and are destroyed once.)
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        kani_destroy_object_model
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, kani_record_suspect_model)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_cancellation_c_abi_shims() {
    let completed: bool = kani::any();
    let ancestor: bool = kani::any();
    let code = with_cancellation_code(completed, ancestor);
    let expected = if ancestor {
        2
    } else if completed {
        0
    } else {
        1
    };
    assert_eq!(code, expected);
}

// ---------------------------------------------------------------------------
// Miri-only lifecycle checks (scheduler / `Scope` / `std::sync::Mutex` paths)
// ---------------------------------------------------------------------------
//
// These paths statically reach `scheduler_hooks()` (a `LazyLock`, see the
// stub note above) or execute `std::sync::Mutex`, which this Kani release
// cannot model, so they run as smoke checks under native `cargo test` and
// Miri (Stacked + Tree Borrows) with the real production ARC functions.

#[cfg(all(feature = "kani-check", not(kani)))]
fn lifecycle_pool_sibling_shims() {
    let foreign = new_handle(&TBB_OTHER_DESC, 5u64);
    // SAFETY: Null and the live foreign handle are valid inputs.
    unsafe {
        rt_pool_sibling_enter(core::ptr::null_mut());
        rt_pool_release_sibling(core::ptr::null_mut());
        crate::scope::pool::rt_pool_abandon_sibling(core::ptr::null_mut());
        rt_pool_sibling_enter(foreign);
        rt_pool_release_sibling(foreign);
        crate::scope::pool::rt_pool_abandon_sibling(foreign);
        assert_eq!((*foreign).strong_count(Ordering::Acquire), 1);
        rt_rc_dec(foreign);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
fn lifecycle_stream_cursor(
    vals: [i64; 3],
    n: usize,
    cancel_at_end: bool,
    explicit_close: bool,
    null_out: bool,
) {
    let src: Arc<dyn Source> = Arc::new(CountdownSource {
        vals,
        n,
        cancel_at_end,
    });
    let stream = new_stream(src);
    let closes0 = CURSOR_CLOSES.load(Ordering::SeqCst);
    let result = with_internal_scope(|scope| {
        // Locals live inside the closure so no protected closure-capture
        // borrow of `out` overlaps the runtime's raw-pointer writes.
        let mut has: u8;
        let mut out: i64 = 0;
        let out_ptr = (&raw mut out).cast::<u8>();
        // SAFETY: The stream owner below keeps the shared recipe live.
        let cur = open_cursor_handle(&unsafe { source_of(stream) }, scope);
        for v in vals.iter().take(n) {
            has = 0;
            let o = if null_out {
                core::ptr::null_mut()
            } else {
                out_ptr
            };
            // SAFETY: `cur` is a live cursor owned by this task.
            let st = unsafe { rt_stream_cursor_next(cur, &raw mut has, o) };
            assert_eq!(st, CallStatus::Ok.as_u8());
            assert_eq!(has, 1);
            if !null_out {
                assert_eq!(out, *v);
            }
        }
        has = 9;
        // SAFETY: `cur` is live.
        let st = unsafe { rt_stream_cursor_next(cur, &raw mut has, out_ptr) };
        assert_eq!(has, 0);
        if cancel_at_end {
            assert_eq!(st, CallStatus::Cancel.as_u8());
        } else {
            assert_eq!(st, CallStatus::Ok.as_u8());
        }
        if explicit_close {
            // SAFETY: `cur` is live; close is idempotent.
            unsafe {
                rt_stream_cursor_close(cur);
                rt_stream_cursor_close(cur);
                // After close the cursor reports a clean end-of-stream.
                has = 9;
                assert_eq!(
                    rt_stream_cursor_next(cur, &raw mut has, out_ptr),
                    CallStatus::Ok.as_u8()
                );
                assert_eq!(has, 0);
            }
            assert_eq!(CURSOR_CLOSES.load(Ordering::SeqCst), closes0 + 1);
        }
        // SAFETY: Final release of our cursor claim.
        unsafe { rt_rc_dec(cur) };
        Ok(())
    });
    assert!(result.is_ok());
    assert_eq!(CURSOR_CLOSES.load(Ordering::SeqCst), closes0 + 1);

    // `rt_stream_to_array` collects every item (or reports cancellation).
    let mut arr: *mut BufferHeader = core::ptr::null_mut();
    // SAFETY: `stream` is live; `I64_OPS` describes its elements; `arr` writable.
    let st = unsafe { rt_stream_to_array(stream, &I64_OPS, false, &raw mut arr) };
    if cancel_at_end {
        assert_eq!(st, CallStatus::Cancel.as_u8());
        assert!(arr.is_null());
    } else {
        assert_eq!(st, CallStatus::Ok.as_u8());
        // SAFETY: `arr` is null or a live array we own.
        assert_eq!(unsafe { rt_array_len(arr) }, n);
        for (i, v) in vals.iter().enumerate().take(n) {
            assert_eq!(array_i64_at(arr, i), *v);
        }
    }
    // SAFETY: Release our claims (null is a no-op).
    unsafe {
        rt_rc_dec(arr.cast::<ObjHeader>());
        rt_rc_dec(stream);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
fn lifecycle_merge_worklist_par_race() {
    // Feeder C ABI shims on null / foreign handles.
    let item: i64 = kani::any();
    let foreign = new_handle(&TBB_OTHER_DESC, 1u64);
    // SAFETY: Null and the live foreign handle are valid inputs.
    unsafe {
        let ip = (&raw const item).cast::<u8>();
        assert!(!rt_feeder_push(core::ptr::null_mut(), ip));
        assert!(!rt_feeder_push(foreign, ip));
        rt_feeder_push_all(core::ptr::null_mut(), core::ptr::null());
        rt_feeder_push_all(foreign, core::ptr::null());
        rt_feeder_close(core::ptr::null_mut());
        rt_feeder_close(foreign);
        assert_eq!((*foreign).strong_count(Ordering::Acquire), 1);
        rt_rc_dec(foreign);
    }
    // Constructors are total on null sources.
    // Non-empty / cyclic ArrayBuilder & counted-element claim conservation.
    for (vals, cyclic) in [
        (&[][..], true),
        (&[11, -22, 33][..], false),
        (&[7][..], true),
    ] {
        let mut b = ArrayBuilder::new(I64_OPS, cyclic, usize::MAX);
        for v in vals {
            // SAFETY: Both sides use the i64 scalar operations.
            unsafe { b.push(ElemBox::scalar(*v)) };
        }
        // SAFETY: The vacant i64 slot has no live value.
        unsafe { b.push(ElemBox::new_uninit(I64_OPS)) };
        let built = b.finish();
        assert!(!built.is_null());
        // SAFETY: `built` is our live array.
        assert_eq!(unsafe { rt_array_len(built) }, vals.len());
        for (i, v) in vals.iter().enumerate() {
            assert_eq!(array_i64_at(built, i), *v);
        }
        // SAFETY: Release our claim.
        unsafe { rt_rc_dec(built.cast::<ObjHeader>()) };
    }
    let raw = [0u8; 16];
    let (r0, l0) = (retains(), releases());
    let mut cb = ArrayBuilder::new(COUNTED16_OPS, false, 0);
    for _ in 0..3 {
        // SAFETY: `raw` holds 16 initialized bytes.
        unsafe { cb.push(ElemBox::from_borrowed(raw.as_ptr(), COUNTED16_OPS)) };
    }
    drop(cb);
    assert_eq!(retains() - r0, releases() - l0);

    // SAFETY: Null streams are valid; `I64_OPS` is a valid table.
    unsafe {
        let arr = build_i64_array(&[10, 20], false);
        let obj = arr.cast::<ObjHeader>();
        let src = ArraySource::retain(arr, I64_OPS);
        assert_eq!((*obj).strong_count(Ordering::Acquire), 2);
        assert_eq!(src.len(), 2);
        // Both slots hold the i64 values supplied by this fixture.
        assert_eq!(src.get(0).read_prefix::<i64>(), Some(10));
        assert_eq!(src.get(1).read_prefix::<i64>(), Some(20));
        drop(src);
        assert_eq!((*obj).strong_count(Ordering::Acquire), 1);
        let stream = rt_stream_from_array(arr, &I64_OPS);
        assert_eq!((*obj).strong_count(Ordering::Acquire), 2);
        rt_rc_dec(stream);
        assert_eq!((*obj).strong_count(Ordering::Acquire), 1);
        rt_rc_dec(obj);

        let m = rt_stream_merge_two(core::ptr::null_mut(), core::ptr::null_mut(), &I64_OPS);
        assert!(!m.is_null());
        rt_rc_dec(m);
    }
    // SAFETY: Null worker / ops tables valid.
    unsafe {
        // A null worker yields the empty stream without touching anything else.
        let wl = rt_stream_worklist(
            core::ptr::null(),
            0,
            0,
            None,
            core::ptr::null_mut(),
            core::ptr::null(),
            None,
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
        );
        assert!(!wl.is_null());
        rt_rc_dec(wl);
    }

    // Rejected closure: out-slot receives null, status Cancel.
    let mut out: *mut BufferHeader = core::ptr::without_provenance_mut(8);
    // SAFETY: Null array/closure are valid; ops tables valid; `out` writable.
    unsafe {
        let st = rt_array_par_map(
            core::ptr::null(),
            0,
            kani::any(),
            None,
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
            false,
            &raw mut out,
        );
        assert_eq!(st, CallStatus::Cancel.as_u8());
        assert!(out.is_null());
        let st = rt_array_par_map(
            core::ptr::null(),
            0,
            false,
            None,
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
            false,
            core::ptr::null_mut(),
        );
        assert_eq!(st, CallStatus::Cancel.as_u8());
    }

    // Null thunk rejection releases the other side's env claim.
    let with_env: bool = kani::any();
    let a_valid: bool = kani::any();
    let env = new_env_object(with_env);
    let fa: Option<RtNullaryThunk> = if a_valid { Some(thunk0_ok) } else { None };
    let mut out: i64 = 3;
    // SAFETY: `fa` is null or a valid nullary thunk; `env` null or live.
    let st = unsafe {
        rt_tasks_par_race(
            fa,
            env,
            None,
            core::ptr::null_mut(),
            &I64_OPS,
            (&raw mut out).cast::<u8>(),
        )
    };
    assert_eq!(st, CallStatus::Cancel.as_u8());
    assert_eq!(out, 3);
    assert_eq!(env_count(env), usize::from(with_env));
    free_env(env);
}

#[cfg(all(feature = "kani-check", not(kani)))]
fn lifecycle_cancellation_handles() {
    let cancel_twice = true;
    let foreign = new_handle(&TBB_OTHER_DESC, 2u64);
    // SAFETY: Null, foreign, and fresh cancellation handles are valid inputs.
    unsafe {
        assert!(!rt_cancellation_is_cancelled(core::ptr::null()));
        rt_cancellation_cancel(core::ptr::null());
        assert!(!rt_cancellation_is_cancelled(foreign));
        rt_cancellation_cancel(foreign);
        assert!(!rt_cancellation_is_cancelled(foreign));
        rt_rc_dec(foreign);

        let h = rt_cancellation_new();
        assert!(!h.is_null());
        assert!(!rt_cancellation_is_cancelled(h));
        rt_cancellation_cancel(h);
        if cancel_twice {
            rt_cancellation_cancel(h);
        }
        assert!(rt_cancellation_is_cancelled(h));
        assert_eq!((*h).strong_count(Ordering::Acquire), 1);
        rt_rc_dec(h);
    }
}

/// The caller keeps its input claim. Each binding and each value read
/// acquires exactly one claim, including a missing binding's fallback.
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::rt_make_shared, kani_make_shared_model)
)]
#[cfg_attr(kani, kani::unwind(17))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_task_scoped_slots() {
    use crate::scope::context::{capture_slot, read_slot};
    // Keep byte-level assertions independent of the host word order and
    // honor the eight-byte alignment required by COUNTED16_OPS.
    #[repr(align(8))]
    struct Slot([u8; 16]);
    let value = Slot(kani::any());
    let fallback = Slot(kani::any());
    let present: bool = kani::any();
    let mut out = Slot([0_u8; 16]);
    let (retained, released) = (retains(), releases());
    // SAFETY: All slots have the counted two-word layout and disjoint storage.
    let slot = unsafe { capture_slot(value.0.as_ptr().cast(), &COUNTED16_OPS) };
    assert_eq!(retains(), retained + 1);
    // SAFETY: The selected slot and fallback both match the output descriptor.
    unsafe {
        read_slot(
            present.then_some(&slot),
            fallback.0.as_ptr().cast(),
            &COUNTED16_OPS,
            out.0.as_mut_ptr().cast(),
        );
    }
    let expected = if present { value } else { fallback };
    for i in 0..16 {
        assert_eq!(out.0[i], expected.0[i]);
    }
    assert_eq!(retains(), retained + 2);
    drop(slot);
    assert_eq!(releases(), released + 1);
    // SAFETY: This consumes exactly the output claim produced by read_slot.
    unsafe { release(&COUNTED16_OPS, out.0.as_mut_ptr().cast()) };
    assert_eq!(releases(), released + 2);
}

/// The optional slot owns exactly one payload claim on success. Moving it
/// through the production bridge preserves the payload and never releases it
/// twice. Offset validation remains total even for out-of-range machine words.
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_stream_pull_factory() {
    use crate::stream::pull_source::OptionalLayout;
    let item = ElemOps {
        release: Some(count_release),
        ..I64_OPS
    };
    let offset: usize = kani::any();
    assert_eq!(
        OptionalLayout::new(COUNTED16_OPS, item, offset).is_some(),
        (4..=8).contains(&offset)
    );
    let canonical = OptionalLayout::new(COUNTED16_OPS, item, 8);
    assert!(canonical.is_some());
    let Some(layout) = canonical else { return };
    let present = kani::any::<bool>();
    let payload: i64 = kani::any();
    let words = [i64::from(present), payload];
    // SAFETY: The two words hold the counted optional's only claim.
    let optional = unsafe { ElemBox::from_owned((&raw const words).cast(), COUNTED16_OPS) };
    let before = releases();
    // SAFETY: This owned test slot stores a four-byte tag followed by a
    // four-byte pad and an initialized i64 at offset eight.
    let result = unsafe { layout.unpack(optional) };
    assert!(
        !matches!(result, Pull::Cancel),
        "the tag must be readable at the start of a larger optional"
    );
    match result {
        Pull::Item(value) => {
            assert!(present);
            // SAFETY: The successful optional contains one initialized i64.
            assert_eq!(unsafe { value.read_prefix::<i64>() }, Some(payload));
            assert_eq!(releases(), before);
            drop(value);
        }
        Pull::Eof => {
            assert!(!present);
        }
        Pull::Cancel => {}
    }
    assert_eq!(releases(), before + 1);
    #[cfg(kani)]
    {
        kani::cover!(present, "payload claim transferred");
        kani::cover!(!present, "empty value released");
    }
}

/// A model of the Finch take/filter loop driven by the production range step.
/// Every 8-position acceptance pattern and limit must leave the cursor at
/// the first unread item, including a zero limit and an exhausted source.
#[cfg_attr(kani, kani::unwind(10))]
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_resume_after_take() {
    let mask: u8 = kani::any();
    let limit = bounded(8);
    let mut position = Some(0);
    let mut emitted = 0usize;
    let mut read = 0usize;
    while emitted < limit {
        let Some((item, after)) = range_step(position, 8, false) else {
            break;
        };
        position = after;
        read += 1;
        if mask & (1 << item) != 0 {
            emitted += 1;
        }
    }
    let mut expected = 0usize;
    let mut hits = 0usize;
    for index in 0..8 {
        if hits < limit {
            expected = index + 1;
            hits += usize::from(mask & (1 << index) != 0);
        }
    }
    assert_eq!(read, expected);
    assert_eq!(emitted, (mask.count_ones() as usize).min(limit));
    let next = range_step(position, 8, false).map(|(n, _)| n as usize);
    assert_eq!(next, (read < 8).then_some(read));
}

/// Smoke-runs every harness on default inputs under `--features kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_rt_handle_payload_roundtrip();
    proof_module_handle_publication();
    proof_stream_elem_box_kernels();
    proof_stream_thunk_env_claims();
    proof_stream_predicate_result();
    proof_pool_slot_quota_and_sibling_decision();
    proof_pool_handle_projection();
    proof_stream_cursor_lifecycle();
    proof_cursor_cancel_during_pull();
    proof_stream_pipe_and_array_builder();
    proof_stream_array_capture();
    proof_stream_lazy_sources();
    proof_task_scoped_slots();
    proof_stream_pull_factory();
    proof_resume_after_take();
    proof_stream_par_stage_sizing();
    proof_stream_merge_rotation();
    proof_worklist_dedup_and_termination();
    proof_worklist_keys_admitted_once();
    proof_array_par_grain_and_cursor();
    proof_tasks_par_race_winner();
    proof_cancellation_c_abi_shims();
    lifecycle_pool_sibling_shims();
    for (n, cancel_at_end, explicit_close, null_out) in [
        (0, false, false, false),
        (2, false, true, false),
        (3, true, false, true),
        (1, false, true, true),
    ] {
        lifecycle_stream_cursor([4, -5, 6], n, cancel_at_end, explicit_close, null_out);
    }
    lifecycle_merge_worklist_par_race();
    lifecycle_cancellation_handles();
}
