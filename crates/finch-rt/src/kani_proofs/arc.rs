//! Bounded Kani checks of ARC state transitions and allocation kernels.
//! - `header.rs`: bi-modal ARC alloc/dealloc, `rt_rc_inc`, `rc_dec_step_kernel`,
//!   `try_inc_nonzero`, `rt_rc_is_unique`, `try_demote_unique_cow_buffer`,
//!   `flip_unbuffered_header_to_shared`
//! - `outcome.rs`: `outcome_layout`, `rt_outcome_new`, `outcome_payload_ptr`, `rt_outcome_free`
//! - `weak.rs`: `WeakTargetState` upgrade/invalidation, `weak_ref_dec_is_final`,
//!   `weak_slot_replace`, `weak_table_shard_index`
//! - `worklist.rs`: `DestroyWorklist` re-entrancy & `destroy_object_hooks_and_free`
//! - `cycles.rs`: Bacon–Rajan `is_traversable_gray_node`, `suspect_mark_purple_if_local`,
//!   `suspect_clear_unlinked_header`, `suspect_classify_white_header`

use core::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{
    BufferHeader, CACHE_LINE_BYTES, CycleColor, DESC_TAG_MASK, MAX_STRONG_COUNT, OBJ_HEADER_SIZE,
    OUTCOME_HEADER_SIZE, ObjHeader, STACK_ALIGNMENT_BYTES, TypeDesc, TypeFlags, UNCOUNTED,
    pack_tagged_desc, unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};

use crate::arc::cycles::{
    is_traversable_gray_node, suspect_classify_white_header, suspect_clear_unlinked_header,
    suspect_mark_purple_if_local,
};
use crate::arc::destroy::{DestroyWorklist, destroy_object_hooks_and_free_with_visitor};
use crate::arc::header::{
    RcDecStep, alloc_obj_local, alloc_obj_shared, dealloc_fixed_object, fixed_object_layout,
    flip_unbuffered_header_to_shared, rc_dec_step_kernel, rt_rc_inc, rt_rc_is_unique,
    try_demote_unique_cow_buffer, try_edit_unique_cow_buffer, try_inc_nonzero,
};
use crate::arc::outcome::{outcome_layout, outcome_payload_ptr, rt_outcome_free, rt_outcome_new};
use crate::arc::weak::{
    WeakControlBlock, WeakTargetState, weak_ref_dec_is_final, weak_slot_replace,
    weak_state_invalidate, weak_state_try_upgrade, weak_table_shard_index,
};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

static KANI_PLAIN_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0001,
    size: OBJ_HEADER_SIZE + 8,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

/// The compiler describes an object like this when a new task captures it.
static KANI_CAPTURED_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0004,
    size: CACHE_LINE_BYTES,
    align: CACHE_LINE_BYTES,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

static KANI_ACYCLIC_DROP_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0002,
    size: OBJ_HEADER_SIZE + 8,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
    drop_hook: Some(kani_noop_drop),
    destroy_fields: Some(kani_noop_destroy),
    visit_strong: None,
    promote_children: None,
};

static KANI_CYCLIC_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0003,
    size: OBJ_HEADER_SIZE + 8,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

extern "C" fn kani_noop_drop(payload: *mut u8) {
    if !payload.is_null() {
        // SAFETY: `payload` points to the 8-byte payload in `KANI_ACYCLIC_DROP_DESC`.
        unsafe {
            payload.cast::<u64>().write(0xD00D);
        }
    }
}

extern "C" fn kani_noop_destroy(payload: *mut u8) {
    if !payload.is_null() {
        // SAFETY: `payload` points to the 8-byte payload in `KANI_ACYCLIC_DROP_DESC`.
        unsafe {
            let v = payload.cast::<u64>().read();
            payload.cast::<u64>().write(v.wrapping_add(1));
        }
    }
}

fn cycle_color_from_u8(v: u8) -> CycleColor {
    CycleColor::from_bits(usize::from(v))
}

/// Proves `ObjHeader` 3-bit tagged descriptor packing/unpacking across every symbolic
/// 8-byte-aligned address and all 8 `(CycleColor, buffered)` states, preserving
/// pointer provenance and `TypeDesc` dereference validity.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_header_tag_and_mode_invariants() {
    let raw_addr: usize = kani::any();
    let aligned = (raw_addr & DESC_TAG_MASK) == 0;
    kani::assume(aligned);
    if !aligned {
        return;
    }

    let color = cycle_color_from_u8(kani::any());
    let buffered: bool = kani::any();

    let desc_ptr: *const TypeDesc = core::ptr::without_provenance(raw_addr);
    let packed = pack_tagged_desc(desc_ptr, color, buffered);
    assert_eq!(unpack_desc_ptr(packed).addr(), raw_addr);
    assert_eq!(unpack_cycle_color(packed), color);
    assert_eq!(unpack_buffered(packed), buffered);

    let hdr = ObjHeader::new_local(&KANI_PLAIN_DESC);
    hdr.set_cycle_color(color);
    hdr.set_buffered(buffered);
    assert_eq!(hdr.desc_ptr(), &KANI_PLAIN_DESC as *const TypeDesc);
    assert_eq!(hdr.cycle_color(), color);
    assert_eq!(hdr.is_buffered(), buffered);
    // SAFETY: `hdr` holds static `&KANI_PLAIN_DESC`.
    assert_eq!(unsafe { hdr.desc() }.type_id, KANI_PLAIN_DESC.type_id);
}

/// Proves bi-modal ARC `Local(+n)` and `Shared(-n)` retain/release count conservation,
/// `rc_dec_step_kernel` final-release transition, `try_inc_nonzero` dead-object
/// rejection, `rt_rc_is_unique` semantics, fixed layout validity, and null safety.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_bimodal_inc_dec_and_alloc_conservation() {
    #[cfg(kani)]
    {
        let captured: bool = kani::any();
        kani::cover!(captured, "an object that a task captures");
        kani::cover!(!captured, "an ordinary object");
        bimodal(if captured {
            &KANI_CAPTURED_DESC
        } else {
            &KANI_PLAIN_DESC
        });
    }
    #[cfg(not(kani))]
    for desc in [&KANI_PLAIN_DESC, &KANI_CAPTURED_DESC] {
        bimodal(desc);
    }
}

fn bimodal(desc: &'static TypeDesc) {
    let is_shared: bool = kani::any();
    #[cfg(kani)]
    kani::cover!(
        is_shared && desc.align == CACHE_LINE_BYTES,
        "a captured actor, which is shared from the start"
    );
    let check_cyclic: bool = kani::any();
    let init_count: usize = kani::any();
    let ok = (1..=3).contains(&init_count);
    kani::assume(ok);
    if !ok {
        return;
    }

    let layout = fixed_object_layout(desc);
    assert!(
        layout.size() == desc.size && layout.align() == desc.align,
        "an object is allocated and freed as its description says"
    );

    // SAFETY: Null pointers are explicitly documented as safe no-ops.
    unsafe {
        rt_rc_inc(core::ptr::null_mut());
        assert_eq!(
            rc_dec_step_kernel(core::ptr::null_mut(), check_cyclic),
            RcDecStep::KeepAlive
        );
        assert!(!rt_rc_is_unique(core::ptr::null()));
    }

    // SAFETY: `KANI_PLAIN_DESC` is a valid static descriptor; allocation is freed once.
    unsafe {
        let obj = if is_shared {
            alloc_obj_shared(desc)
        } else {
            alloc_obj_local(desc)
        };
        assert!(!obj.is_null());
        // The model of the allocator in Kani knows sizes and not addresses.
        #[cfg(not(kani))]
        assert!(obj.addr().is_multiple_of(desc.align));
        assert!(rt_rc_is_unique(obj));
        assert_eq!((*obj).strong_count(Ordering::Acquire), 1);

        if !is_shared {
            (*obj).set_cycle_color(CycleColor::Purple);
        }

        for _ in 1..init_count {
            rt_rc_inc(obj);
        }
        assert_eq!((*obj).strong_count(Ordering::Acquire), init_count);
        assert_eq!(rt_rc_is_unique(obj), init_count == 1);
        if !is_shared && init_count > 1 {
            assert_eq!((*obj).cycle_color(), CycleColor::Black);
        }

        // The whole object belongs to it, up to its last byte.
        let last = obj.cast::<u8>().add(desc.size - 1);
        last.write(7);
        assert_eq!(last.read(), 7);

        // `try_inc_nonzero` increments magnitude by 1 while preserving sign/mode.
        let upgraded = try_inc_nonzero(obj);
        assert!(upgraded.is_some());
        assert_eq!((*obj).strong_count(Ordering::Acquire), init_count + 1);
        assert_eq!((*obj).is_shared(Ordering::Acquire), is_shared);

        // Decrement down to 1: every non-final step preserves count and requests suspect check iff local && check_cyclic.
        for expected_rem in (1..=init_count).rev() {
            let step = rc_dec_step_kernel(obj, check_cyclic);
            assert_eq!((*obj).strong_count(Ordering::Acquire), expected_rem);
            if !is_shared && check_cyclic {
                assert_eq!(step, RcDecStep::CheckSuspect);
            } else {
                assert_eq!(step, RcDecStep::KeepAlive);
            }
        }
        assert!(rt_rc_is_unique(obj));

        // Final decrement from 1 -> 0 MUST return `DestroyNow` and forbid resurrection.
        assert_eq!(rc_dec_step_kernel(obj, check_cyclic), RcDecStep::DestroyNow);
        assert_eq!((*obj).raw_count_word(Ordering::Acquire), 0);
        assert!(try_inc_nonzero(obj).is_none());
        assert_eq!((*obj).raw_count_word(Ordering::Acquire), 0);

        dealloc_fixed_object(obj, desc);
    }

    assert!(MAX_STRONG_COUNT < (isize::MAX as usize));
}

/// The program holds a text literal in read-only memory. No claim, release, pin,
/// edit or publication may write to it or free it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_uncounted_object_is_never_written() {
    let check_cyclic: bool = kani::any();
    let is_counted: bool = kani::any();
    let mut buf = BufferHeader::new_shared(&KANI_PLAIN_DESC, 0, 4);
    if !is_counted {
        buf.header.count.store(UNCOUNTED, Ordering::Relaxed);
    }
    let word = buf.header.raw_count_word(Ordering::Relaxed);
    let raw = core::ptr::addr_of_mut!(buf);
    // SAFETY: The buffer stays on this stack frame, and nothing here frees it.
    unsafe {
        let obj = raw.cast::<ObjHeader>();
        rt_rc_inc(obj);
        let retained = (*raw).header.raw_count_word(Ordering::Relaxed);
        #[cfg(kani)]
        kani::cover!(retained != word, "an ordinary shared object counts");
        assert_eq!(
            retained == word,
            !is_counted,
            "only a constant is not counted"
        );
        assert_eq!(
            rc_dec_step_kernel(obj, check_cyclic),
            RcDecStep::KeepAlive,
            "the object outlives this claim"
        );
        assert_eq!((*raw).header.raw_count_word(Ordering::Relaxed), word);
        if is_counted {
            return;
        }
        #[cfg(kani)]
        kani::cover!(true, "an object that nobody counts");
        // Without a claim of its own, a release still changes nothing.
        assert_eq!(
            rc_dec_step_kernel(obj, check_cyclic),
            RcDecStep::KeepAlive,
            "a constant is never freed"
        );
        (*raw).acquire_foreign_borrow();
        assert_eq!(
            (*raw).foreign_borrows.load(Ordering::Relaxed),
            0,
            "a constant is not pinned"
        );
        (*raw).release_foreign_borrow();
        assert!(!rt_rc_is_unique(obj));
        assert!(
            !try_demote_unique_cow_buffer(raw),
            "an edit copies a constant"
        );
        assert!(!try_edit_unique_cow_buffer(raw, true));
        flip_unbuffered_header_to_shared(obj);
        assert_eq!(
            (*raw).header.raw_count_word(Ordering::Relaxed),
            word,
            "nobody wrote the count"
        );
        assert_eq!((*raw).foreign_borrows.load(Ordering::Relaxed), 0);
    }
}

/// Whether the list of the task gives up a buffer in this run of the proof.
static LIST_AT_REST: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Stands for `try_unlink_suspect_current`: the list holds the buffer and is
/// at rest, or it is not.
#[cfg(kani)]
unsafe fn unlink_if_at_rest(obj: *mut ObjHeader) -> bool {
    let at_rest = LIST_AT_REST.load(Ordering::Relaxed);
    if at_rest {
        // SAFETY: The proof passes its own live header.
        unsafe { suspect_clear_unlinked_header(obj) };
    }
    at_rest
}

/// Proves `BufferHeader` CoW exclusivity (`strong == 1 && foreign_borrows == 0`)
/// and `try_demote_unique_cow_buffer` invariants across symbolic count words,
/// foreign borrow counts, buffered flags, and null pointer input. A local
/// buffer with one claim leaves the suspect list, if the list lets it go.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::try_unlink_suspect_current, unlink_if_at_rest)
)]
pub(super) fn proof_arc_buffer_cow_exclusivity_and_demotion() {
    // SAFETY: Null pointer is explicitly handled by `try_demote_unique_cow_buffer`.
    assert!(!unsafe { try_demote_unique_cow_buffer(core::ptr::null_mut()) });

    let count_word: isize = kani::any();
    let count_ok = (-4..=4).contains(&count_word);
    kani::assume(count_ok);
    if !count_ok {
        return;
    }

    let foreign_borrows: usize = kani::any();
    let borrows_ok = foreign_borrows <= 3;
    kani::assume(borrows_ok);
    if !borrows_ok {
        return;
    }

    let buffered: bool = kani::any();

    let mut buf = BufferHeader::new_local(&KANI_PLAIN_DESC, 0, 4);
    buf.header.count.store(count_word, Ordering::Relaxed);
    buf.foreign_borrows
        .store(foreign_borrows, Ordering::Relaxed);
    buf.header.set_buffered(buffered);

    let expected_unique = (count_word == 1 || count_word == -1) && foreign_borrows == 0;
    assert_eq!(buf.is_uniquely_owned(), expected_unique);

    // Outside Kani the real list answers, and it does not hold `buf`.
    #[cfg(kani)]
    let at_rest: bool = kani::any();
    #[cfg(not(kani))]
    let at_rest = false;
    LIST_AT_REST.store(at_rest, Ordering::Relaxed);

    let leaves_list = count_word == 1 && at_rest;
    let expected_demote = expected_unique && (!buffered || leaves_list);
    // SAFETY: `buf` is exclusively owned on this stack frame.
    let demoted = unsafe { try_demote_unique_cow_buffer(core::ptr::addr_of_mut!(buf)) };
    assert!(
        demoted == expected_demote,
        "an edit in place needs the only claim, on no suspect list"
    );

    if demoted {
        assert_eq!(buf.header.raw_count_word(Ordering::Acquire), 1);
        assert!(
            !buf.header.is_buffered(),
            "an edited buffer is on no suspect list"
        );
        #[cfg(kani)]
        kani::cover!(buffered, "a candidate left its list for an edit");
    } else {
        assert_eq!(buf.header.raw_count_word(Ordering::Acquire), count_word);
        assert_eq!(
            buf.header.is_buffered(),
            buffered,
            "a refused edit leaves the list alone"
        );
        #[cfg(kani)]
        kani::cover!(
            buffered && expected_unique,
            "a candidate stayed and the edit copies"
        );
    }
}

/// Proves `flip_unbuffered_header_to_shared` preserves strong-count magnitude
/// (`+n -> -n`), clears non-Black color, remains idempotent on already-shared/dead
/// headers, and handles null safely.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_publication_promotion_monotonicity() {
    let init_word: isize = kani::any();
    let word_ok = (-4..=4).contains(&init_word);
    kani::assume(word_ok);
    if !word_ok {
        return;
    }
    let color = cycle_color_from_u8(kani::any());

    let mut hdr = ObjHeader::new_local(&KANI_PLAIN_DESC);
    hdr.count.store(init_word, Ordering::Relaxed);
    hdr.set_cycle_color(color);
    hdr.set_buffered(false);

    // SAFETY: `hdr` is exclusively owned on stack; null is a documented no-op.
    unsafe {
        flip_unbuffered_header_to_shared(core::ptr::null_mut());
        flip_unbuffered_header_to_shared(core::ptr::addr_of_mut!(hdr));
    }

    assert_eq!(hdr.cycle_color(), CycleColor::Black);
    if init_word > 0 {
        assert_eq!(hdr.raw_count_word(Ordering::Acquire), -init_word);
        assert!(hdr.is_shared(Ordering::Acquire));
    } else {
        assert_eq!(hdr.raw_count_word(Ordering::Acquire), init_word);
    }

    // Second promotion call is strictly idempotent.
    let after_first = hdr.raw_count_word(Ordering::Acquire);
    // SAFETY: `hdr` is still valid on stack.
    unsafe {
        flip_unbuffered_header_to_shared(core::ptr::addr_of_mut!(hdr));
    }
    assert_eq!(hdr.raw_count_word(Ordering::Acquire), after_first);
}

/// Proves `outcome_layout`, `rt_outcome_new`, `outcome_payload_ptr`, and
/// `rt_outcome_free` enforce 16-byte alignment, exact offset `OUTCOME_HEADER_SIZE`,
/// zero-initialization, and leak-free teardown across symbolic payload sizes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(16))]
pub(super) fn proof_arc_outcome_layout_and_lifecycle() {
    let any_size: u32 = kani::any();
    if let Some(layout) = outcome_layout(any_size) {
        assert_eq!(layout.size(), OUTCOME_HEADER_SIZE + (any_size as usize));
        assert_eq!(layout.align(), STACK_ALIGNMENT_BYTES);
    }

    let payload_size: u32 = kani::any();
    let bounded = payload_size <= 32;
    kani::assume(bounded);
    if !bounded {
        return;
    }

    // SAFETY: `rt_outcome_new` returns a valid 16B-aligned outcome record freed once below.
    unsafe {
        let out = rt_outcome_new(payload_size);
        assert!(!out.is_null());
        assert_eq!(out.addr() % STACK_ALIGNMENT_BYTES, 0);
        assert_eq!((*out).payload_size, payload_size);

        let payload = outcome_payload_ptr(out);
        assert_eq!(payload.addr() - out.addr(), OUTCOME_HEADER_SIZE);
        assert_eq!(payload.addr() % STACK_ALIGNMENT_BYTES, 0);

        if payload_size >= 8 {
            assert_eq!(payload.cast::<u64>().read(), 0);
            payload.cast::<u64>().write(0xCAFE_BABE_1234_5678);
            assert_eq!(payload.cast::<u64>().read(), 0xCAFE_BABE_1234_5678);
        }

        rt_outcome_free(out);
        rt_outcome_free(core::ptr::null_mut());
    }
}

/// Proves `WeakControlBlock` state transitions (`weak_state_try_upgrade`,
/// `weak_state_invalidate`, `weak_ref_dec_is_final`, `weak_slot_replace`,
/// `weak_table_shard_index`) across all symbolic count words & liveness states.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_weak_control_block_state_machine() {
    // Shard index is strictly in bounds `< 64` for every `usize` address.
    let addr: usize = kani::any();
    assert!(
        weak_table_shard_index(addr) < 64,
        "every address has a part of the weak table"
    );
    #[cfg(kani)]
    kani::cover!(
        weak_table_shard_index(addr) == 63,
        "the last part of the weak table"
    );

    // `weak_slot_replace` null guard and atomic pointer replacement.
    let mut slot: *mut WeakControlBlock = core::ptr::null_mut();
    let fake_a: *mut WeakControlBlock = core::ptr::without_provenance_mut(0x1000);
    let fake_b: *mut WeakControlBlock = core::ptr::without_provenance_mut(0x2000);
    // SAFETY: Null slot is guarded; `slot` is a valid stack pointer.
    unsafe {
        assert!(weak_slot_replace(core::ptr::null_mut(), fake_a).is_null());
        assert!(weak_slot_replace(core::ptr::addr_of_mut!(slot), fake_a).is_null());
        assert_eq!(slot, fake_a);
        assert_eq!(
            weak_slot_replace(core::ptr::addr_of_mut!(slot), fake_b),
            fake_a
        );
        assert_eq!(slot, fake_b);
        assert_eq!(
            weak_slot_replace(core::ptr::addr_of_mut!(slot), core::ptr::null_mut()),
            fake_b
        );
        assert!(slot.is_null());
    }

    let count_word: isize = kani::any();
    let count_ok = (-3..=3).contains(&count_word);
    kani::assume(count_ok);
    if !count_ok {
        return;
    }
    let already_dead: bool = kani::any();

    let mut target = ObjHeader::new_local(&KANI_PLAIN_DESC);
    target.count.store(count_word, Ordering::Relaxed);
    if count_word > 0 {
        target.set_cycle_color(CycleColor::Purple);
    }

    let mut state = WeakTargetState {
        target: core::ptr::addr_of_mut!(target),
        dead: already_dead,
    };

    // SAFETY: `state` and `target` are exclusively owned on this stack frame.
    let upgraded = unsafe { weak_state_try_upgrade(&mut state) };

    if already_dead || count_word == 0 {
        assert!(upgraded.is_null());
        assert!(state.dead);
        assert_eq!(target.raw_count_word(Ordering::Acquire), count_word);
    } else {
        assert_eq!(upgraded, core::ptr::addr_of_mut!(target));
        assert!(!state.dead);
        assert_eq!(
            target.strong_count(Ordering::Acquire),
            count_word.unsigned_abs() + 1
        );
        if count_word > 0 {
            assert_eq!(target.cycle_color(), CycleColor::Black);
        }
    }

    weak_state_invalidate(&mut state);
    assert!(state.dead);
    assert!(state.target.is_null());
    // SAFETY: `state` is invalidated so `weak_state_try_upgrade` returns null without touching `target`.
    assert!(unsafe { weak_state_try_upgrade(&mut state) }.is_null());

    let weak_refs = AtomicUsize::new(2);
    assert!(!weak_ref_dec_is_final(&weak_refs));
    assert_eq!(weak_refs.load(Ordering::Acquire), 1);
    assert!(weak_ref_dec_is_final(&weak_refs));
    assert_eq!(weak_refs.load(Ordering::Acquire), 0);
}

/// Proves iterative destruction worklist re-entrancy (`DestroyWorklist::push_and_enter`
/// / `pop_next`) and `destroy_object_hooks_and_free` (`drop_hook` -> `destroy_fields`
/// -> `dealloc_fixed_object`) cleanly drain & free dead objects.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_worklist_destruction_order() {
    // Only the bounded program has no unrelated concurrent allocations.
    #[cfg(kani)]
    let before = crate::arc::header::TelemetrySnapshot::capture();
    let has_drop: bool = kani::any();
    let desc: *const TypeDesc = if has_drop {
        &KANI_ACYCLIC_DROP_DESC
    } else {
        &KANI_PLAIN_DESC
    };

    // SAFETY: Allocates two objects, drives `DestroyWorklist` re-entrant push/pop,
    // and destroys each via `destroy_object_hooks_and_free`.
    unsafe {
        let obj1 = alloc_obj_local(desc);
        let obj2 = alloc_obj_local(desc);
        (*obj1).count.store(0, Ordering::Release);
        (*obj2).count.store(0, Ordering::Release);

        let mut wl = DestroyWorklist::new();
        assert!(!wl.active && wl.queue.is_empty());
        assert_eq!(wl.queue.capacity(), 0);
        assert!(wl.push_and_enter(obj1));
        assert!(!wl.push_and_enter(obj2)); // Re-entrant push does NOT re-enter drain loop!

        extern "C" fn noop_visit_cb(_child: *mut ObjHeader, _ctx: *mut u8) {}

        assert_eq!(wl.queue.len(), 2);
        let mut drained = 0usize;
        while let Some(cur) = wl.pop_next() {
            assert_eq!(cur, if drained == 0 { obj2 } else { obj1 });
            destroy_object_hooks_and_free_with_visitor(cur, noop_visit_cb);
            drained += 1;
        }
        assert_eq!(drained, 2);
        assert!(wl.queue.is_empty());
    }
    #[cfg(kani)]
    {
        assert_eq!(before.delta_live(), 0);
        assert_eq!(before.delta_allocs(), 2);
        assert_eq!(before.delta_deallocs(), 2);
        assert_eq!(before.delta_drops(), 2 * usize::from(has_drop));
    }
}

/// Proves Bacon–Rajan `is_traversable_gray_node` boundary filtering (stopping at
/// `Shared`, `Dead`, and acyclic `Drop` resources) and the header state-transition
/// kernels (`suspect_mark_purple_if_local`, `suspect_clear_unlinked_header`,
/// `suspect_classify_white_header`).
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_arc_cycle_collector_transitions_and_traversability() {
    let count_word: isize = kani::any();
    let count_ok = (-2..=2).contains(&count_word);
    kani::assume(count_ok);
    if !count_ok {
        return;
    }

    let desc_kind: u8 = kani::any();
    let desc_ok = desc_kind < 3;
    kani::assume(desc_ok);
    if !desc_ok {
        return;
    }
    let desc: &'static TypeDesc = match desc_kind {
        0 => &KANI_PLAIN_DESC,
        1 => &KANI_ACYCLIC_DROP_DESC,
        _ => &KANI_CYCLIC_DESC,
    };

    let mut hdr = ObjHeader::new_local(desc);
    hdr.count.store(count_word, Ordering::Relaxed);
    let ptr = core::ptr::addr_of_mut!(hdr);

    // SAFETY: `hdr` is live on stack with a valid static `TypeDesc`.
    unsafe {
        let traversable = is_traversable_gray_node(ptr);
        let is_acyclic_drop = desc.flags.has_drop() && !desc.flags.reaches_cycle();
        assert_eq!(traversable, count_word > 0 && !is_acyclic_drop);

        // Null guards.
        assert!(!suspect_mark_purple_if_local(core::ptr::null_mut()));
        suspect_clear_unlinked_header(core::ptr::null_mut());

        // Suspect marking + deduplication + unlinking.
        let inserted = suspect_mark_purple_if_local(ptr);
        if count_word > 0 {
            assert!(inserted);
            assert!(hdr.is_buffered());
            assert_eq!(hdr.cycle_color(), CycleColor::Purple);

            // Second mark returns `false` (already buffered -> O(1) deduplication).
            assert!(!suspect_mark_purple_if_local(ptr));

            suspect_clear_unlinked_header(ptr);
            assert!(!hdr.is_buffered());
            assert_eq!(hdr.cycle_color(), CycleColor::Black);
        } else {
            assert!(!inserted);
            assert!(!hdr.is_buffered());
        }

        // White classification transition across all 4 `CycleColor` values.
        let c = cycle_color_from_u8(kani::any());
        hdr.set_cycle_color(c);
        hdr.set_buffered(true);
        let incoming = suspect_classify_white_header(ptr);
        if count_word <= 0 || c == CycleColor::Black {
            assert!(
                incoming.is_none(),
                "a live or shared node cannot be retired"
            );
            #[cfg(kani)]
            {
                kani::cover!(c == CycleColor::Black && count_word > 0);
                kani::cover!(c == CycleColor::Gray && count_word < 0);
            }
            assert_eq!(hdr.raw_count_word(Ordering::Acquire), count_word);
        } else {
            assert_eq!(incoming, Some(count_word as usize));
            assert_eq!(hdr.cycle_color(), CycleColor::White);
            assert!(!hdr.is_buffered());
            crate::arc::retire::reserve_teardown(ptr, count_word as usize);
            assert!(
                hdr.raw_count_word(Ordering::Acquire) == -count_word - 1,
                "teardown must keep a pin beyond every internal edge"
            );
            for _ in 0..count_word {
                assert!(matches!(
                    crate::arc::header::rc_dec_step_kernel(ptr, true),
                    crate::arc::header::RcDecStep::KeepAlive
                ));
            }
            assert_eq!(hdr.raw_count_word(Ordering::Acquire), -1);
            #[cfg(kani)]
            kani::cover!(count_word == 2 && c == CycleColor::Gray);
        }
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_actor_graph_lifetime();
    proof_arc_header_tag_and_mode_invariants();
    proof_arc_bimodal_inc_dec_and_alloc_conservation();
    proof_arc_uncounted_object_is_never_written();
    proof_arc_buffer_cow_exclusivity_and_demotion();
    proof_arc_publication_promotion_monotonicity();
    proof_arc_outcome_layout_and_lifecycle();
    proof_arc_weak_control_block_state_machine();
    proof_arc_worklist_destruction_order();
    proof_arc_cycle_collector_transitions_and_traversability();
}

/// An actor with no outside claims receives exactly one claim for teardown.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_actor_graph_lifetime() {
    use crate::arc::actors::exclusively_internal;
    use crate::arc::header::rt_alloc_obj;
    use crate::arc::retire::reserve_teardown;
    static DESC: TypeDesc = TypeDesc {
        flags: TypeFlags::SHAREABLE
            .union(TypeFlags::IS_ACTOR)
            .union(TypeFlags::CAN_CYCLE)
            .union(TypeFlags::REACHES_CYCLE),
        visit_strong: Some(finch_abi::descriptor::noop_visit_strong),
        ..KANI_PLAIN_DESC
    };

    use crate::arc::actors::roots::can_close_cycle;
    let actor: bool = kani::any();
    let mutex: bool = kani::any();
    let member: bool = kani::any();
    let visitor: bool = kani::any();
    let mut candidate = TypeDesc {
        flags: TypeFlags::REACHES_CYCLE,
        ..DESC
    };
    if actor {
        candidate.flags |= TypeFlags::IS_ACTOR;
    }
    if mutex {
        candidate.flags |= TypeFlags::IS_MUTEX;
    }
    if member {
        candidate.flags |= TypeFlags::CAN_CYCLE;
    }
    if !visitor {
        candidate.visit_strong = None;
    }
    assert!(
        can_close_cycle(&candidate) == ((actor || mutex) && member && visitor),
        "only an actor or a mutex that can belong to a cycle is a root"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            actor && !member && visitor,
            "actor owns a separate private ring"
        );
        kani::cover!(actor && member && visitor, "actor belongs to a ring");
        kani::cover!(
            !actor && mutex && member && visitor,
            "mutex belongs to a ring"
        );
    }

    // The collector sees full-width counts, including stale observations.
    // Check both mismatch directions independently of the small heap below.
    let observed: isize = kani::any();
    let edges: usize = kani::any();
    let claims = observed.unsigned_abs();
    let eligible = observed != 0 && edges < MAX_STRONG_COUNT && claims == edges;
    assert!(
        exclusively_internal(observed, edges) == eligible,
        "only exact internal claims may retire an actor graph"
    );
    #[cfg(kani)]
    {
        kani::cover!(eligible && observed < 0 && edges == MAX_STRONG_COUNT - 1);
        kani::cover!(!eligible && claims == MAX_STRONG_COUNT && edges == MAX_STRONG_COUNT);
        kani::cover!(!eligible && observed == -2 && edges == 1);
    }

    let incoming = usize::from(kani::any::<u8>() % 3);
    let external: bool = kani::any();
    let count = incoming + usize::from(external);
    if count == 0 {
        assert!(!exclusively_internal(0, incoming));
        return;
    }
    // SAFETY: The static descriptor describes a fixed object, owned solely
    // by this harness. No real owner accesses the synthetic internal edges.
    unsafe {
        let root = rt_alloc_obj(&DESC);
        assert_eq!((*root).raw_count_word(Ordering::Acquire), -1);
        #[cfg(kani)]
        {
            kani::cover!(!external && incoming == 2);
            kani::cover!(external && incoming == 2);
        }
        let word = -(count as isize);
        (*root).count.store(word, Ordering::Relaxed);
        let internal = exclusively_internal(word, incoming);
        assert_eq!(internal, !external);
        if internal {
            reserve_teardown(root, incoming);
            for _ in 0..incoming {
                assert_eq!(rc_dec_step_kernel(root, true), RcDecStep::KeepAlive);
            }
            assert_eq!((*root).raw_count_word(Ordering::Acquire), -1);
            assert_eq!(rc_dec_step_kernel(root, false), RcDecStep::DestroyNow);
        } else {
            assert_eq!((*root).raw_count_word(Ordering::Acquire), word);
        }
        dealloc_fixed_object(root, &DESC);
    }
}
/// Mechanical part of the retain/release contract for every call reached
/// by Kani. Null is the empty handle. The allocation must still hold a live
/// count, even when its last release has not yet reclaimed the storage.
/// An accessible header cannot tell us which caller owns the claim.
#[cfg(kani)]
pub(crate) fn live_or_empty(obj: *const finch_abi::ObjHeader) -> bool {
    if obj.is_null() {
        return true;
    }
    if !kani::mem::can_dereference(obj) {
        return false;
    }
    // SAFETY: Kani has checked the complete header is readable. Only inspect
    // its atomic word. The descriptor may refer to separate storage.
    let count = unsafe { (*obj).strong_count(Ordering::Relaxed) };
    let uncounted = unsafe { (*obj).is_uncounted() };
    uncounted || (count != 0 && count <= MAX_STRONG_COUNT)
}

/// During group teardown the collector reserves one extra pin even when
/// every ordinary claim is in use. Only a release may see this sentinel.
/// A positive count this large is never valid, even during teardown.
#[cfg(kani)]
pub(crate) fn releasable_or_empty(obj: *const ObjHeader) -> bool {
    if live_or_empty(obj) {
        return true;
    }
    if !kani::mem::can_dereference(obj) {
        return false;
    }
    // SAFETY: the full header passed Kani's readability check above.
    let word = unsafe { (*obj).count.load(Ordering::Relaxed) };
    word == -((MAX_STRONG_COUNT + 1) as isize)
}

/// A positive local count cannot protect a claim sent to another worker.
#[cfg(kani)]
pub(crate) fn shared_or_empty(obj: *const finch_abi::ObjHeader) -> bool {
    if !live_or_empty(obj) {
        return false;
    }
    // SAFETY: live_or_empty checked the non-null header above.
    obj.is_null() || unsafe { (*obj).is_shared(Ordering::Relaxed) }
}
