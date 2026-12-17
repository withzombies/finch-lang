//! Bounded Kani model-checking proofs (`#[cfg(kani)]`) for critical `finch-abi`
//! and `finch-rt` invariants.
//!
//! Run with `cargo kani -p finch-rt` when `cargo-kani` is installed.

use core::sync::atomic::Ordering;

use finch_abi::{
    BufferHeader, CycleColor, DESC_TAG_MASK, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags,
    pack_tagged_desc, unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};

use crate::arc::header::try_demote_unique_cow_buffer;
use crate::collections::array::next_growth_cap;
use crate::sched::park::{ParkCommit, ParkState, ParkStateMachine, WakeDecision, WakeReason};

static KANI_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0000_0001,
    size: OBJ_HEADER_SIZE,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

fn cycle_color_from_u8(v: u8) -> CycleColor {
    match v & 0b11 {
        0 => CycleColor::Black,
        1 => CycleColor::Gray,
        2 => CycleColor::White,
        _ => CycleColor::Purple,
    }
}

/// Proves that `ObjHeader` 3-bit tagged descriptor packing/unpacking is lossless
/// across every symbolic 8-byte-aligned address and all 8 `(CycleColor, buffered)`
/// tag states, and that mutating color/buffered on a live `ObjHeader` preserves
/// exact `TypeDesc` pointer identity and provenance.
#[kani::proof]
fn proof_obj_header_tagged_desc_invariants() {
    let raw_addr: usize = kani::any();
    kani::assume((raw_addr & DESC_TAG_MASK) == 0);

    let color_bits: u8 = kani::any();
    let color = cycle_color_from_u8(color_bits);
    let buffered: bool = kani::any();

    let desc_ptr: *const TypeDesc = core::ptr::without_provenance(raw_addr);
    let packed = pack_tagged_desc(desc_ptr, color, buffered);

    assert_eq!(unpack_desc_ptr(packed).addr(), raw_addr);
    assert_eq!(unpack_cycle_color(packed), color);
    assert_eq!(unpack_buffered(packed), buffered);

    // Also prove round-trip through a live `ObjHeader` with a real static `TypeDesc`.
    let hdr = ObjHeader::new_local(&KANI_DESC);
    hdr.set_cycle_color(color);
    hdr.set_buffered(buffered);
    assert_eq!(hdr.desc_ptr(), &KANI_DESC as *const TypeDesc);
    assert_eq!(hdr.cycle_color(), color);
    assert_eq!(hdr.is_buffered(), buffered);
    // SAFETY: `hdr` holds a valid static pointer to `KANI_DESC`.
    let desc_ref = unsafe { hdr.desc() };
    assert_eq!(desc_ref.type_id, KANI_DESC.type_id);
}

/// Proves `BufferHeader` CoW exclusivity (`strong == 1 && foreign_borrows == 0`)
/// and `try_demote_unique_cow_buffer` invariants across symbolic count words,
/// foreign borrow counts, and buffered flags.
#[kani::proof]
fn proof_buffer_header_cow_exclusivity_and_demotion() {
    let count_word: isize = kani::any();
    kani::assume((-4..=4).contains(&count_word));
    let foreign_borrows: usize = kani::any();
    kani::assume(foreign_borrows <= 3);
    let buffered: bool = kani::any();

    let mut buf = BufferHeader::new_local(&KANI_DESC, 0, 4);
    buf.header.count.store(count_word, Ordering::Relaxed);
    buf.foreign_borrows
        .store(foreign_borrows, Ordering::Relaxed);
    buf.header.set_buffered(buffered);

    let expected_unique = (count_word == 1 || count_word == -1) && foreign_borrows == 0;
    assert_eq!(buf.is_uniquely_owned(), expected_unique);

    let expected_demote_ok = expected_unique && !buffered;
    // SAFETY: `buf` is exclusively owned on this stack frame.
    let demoted = unsafe { try_demote_unique_cow_buffer(core::ptr::addr_of_mut!(buf)) };
    assert_eq!(demoted, expected_demote_ok);

    if demoted {
        // After successful demotion, the buffer MUST be in `Local(1)` (`+1`) mode.
        assert_eq!(buf.header.raw_count_word(Ordering::Acquire), 1);
    } else {
        // Failed demotion MUST leave the count word completely untouched.
        assert_eq!(buf.header.raw_count_word(Ordering::Acquire), count_word);
    }
}

/// Proves that the `Parking(gen)` generation-tagged state machine never loses a
/// wake notification and never double-enqueues a task across symbolic orderings
/// of `prepare_wait`, `wake`, and `commit_park_after_switch`.
#[kani::proof]
fn proof_parking_generation_never_loses_wake_or_double_enqueues() {
    let wake_before_commit: bool = kani::any();
    let send_duplicate_wake: bool = kani::any();
    let send_stale_wake: bool = kani::any();
    let use_grant: bool = kani::any();

    let pm = ParkStateMachine::new_running();
    let gen1 = pm.prepare_wait();
    assert_eq!(pm.state(), ParkState::Parking { generation: gen1 });

    let reason = if use_grant {
        WakeReason::Grant { payload: 0x42 }
    } else {
        WakeReason::Ready
    };

    let mut enqueues = 0usize;

    if wake_before_commit {
        let d1 = pm.wake(gen1, reason);
        assert_eq!(d1, WakeDecision::RecordedPending);
        assert_eq!(pm.total_enqueues(), 0);

        if send_duplicate_wake {
            let d_dup = pm.wake(gen1, WakeReason::Ready);
            assert_eq!(d_dup, WakeDecision::RecordedPending);
        }

        let commit = pm.commit_park_after_switch(gen1);
        assert_eq!(commit, ParkCommit::EnqueueNow);
        enqueues += 1;
    } else {
        let commit = pm.commit_park_after_switch(gen1);
        assert_eq!(commit, ParkCommit::Parked);
        assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });

        if send_stale_wake {
            let stale = pm.wake(gen1.wrapping_sub(1), WakeReason::Ready);
            assert_eq!(stale, WakeDecision::IgnoredStale);
            assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });
        }

        let d1 = pm.wake(gen1, reason);
        assert_eq!(d1, WakeDecision::EnqueueOnce);
        enqueues += 1;

        if send_duplicate_wake {
            let d_dup = pm.wake(gen1, WakeReason::Ready);
            assert_eq!(d_dup, WakeDecision::RecordedPending);
        }
    }

    assert_eq!(enqueues, 1);
    assert_eq!(pm.total_enqueues(), 1);
    assert_eq!(pm.state(), ParkState::Runnable);
    assert!(pm.claim_runnable().is_ok());

    let outcome = pm.retire_after_resume(gen1);
    if use_grant {
        assert_eq!(outcome.committed_grant, Some(0x42));
    }
    assert!(!outcome.reasons.is_empty());
}

/// Proves that collection capacity growth (`next_growth_cap`) is overflow-free
/// across all `usize` inputs and always returns a capacity `>= required`,
/// `>= current_cap`, and `>= 4`.
#[kani::proof]
fn proof_next_growth_cap_overflow_safety() {
    let current_cap: usize = kani::any();
    let required: usize = kani::any();

    let grown = next_growth_cap(current_cap, required);
    assert!(grown >= 4);
    assert!(grown >= required);
    assert!(grown >= current_cap);
    if current_cap <= usize::MAX / 2 {
        assert!(grown >= current_cap * 2);
    } else {
        assert_eq!(grown, usize::MAX);
    }
}
