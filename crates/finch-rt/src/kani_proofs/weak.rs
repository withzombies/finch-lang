//! Exercise the exported weak operations with real allocations, reference
//! counts, actor validation gate and final frees. Kani explores sequential
//! orders at the lock boundary. Native tests in memory_and_collections,
//! local_cycles and arc::actors cover the real registry and concurrent races.

use core::ptr::null_mut;
use core::sync::atomic::Ordering::Relaxed;
use finch_abi::{CycleColor, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
use crate::arc::weak::{
    self, WeakControlBlock, invalidate_weak_for, rt_weak_clear, rt_weak_destroy, rt_weak_load,
    rt_weak_store,
};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
#[cfg(kani)]
mod model;
#[cfg(kani)]
pub(crate) use model::{StateGuard, StateLock};

static CLASS: TypeDesc = TypeDesc {
    type_id: 0x5745_414B_0001,
    size: OBJ_HEADER_SIZE,
    align: core::mem::align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::SHAREABLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

// Readability and a nonzero count are necessary. Neither establishes
// which slot owns the claim nor excludes a concurrent writer to the slot.
#[cfg(kani)]
pub(crate) fn has_claim(block: *mut WeakControlBlock) -> bool {
    if block.is_null() || !block.is_aligned() || !kani::mem::is_inbounds(block) {
        return false;
    }
    // SAFETY: The block is in bounds and aligned. Only inspect the atomic
    // count, whose initialization is checked by the read itself.
    unsafe { (*block).claims() > 0 }
}

#[cfg(kani)]
pub(crate) fn valid_slot(slot: *mut *mut WeakControlBlock) -> bool {
    if slot.is_null() {
        return true;
    }
    if !kani::mem::can_dereference(slot) {
        return false;
    }
    // SAFETY: The entire initialized pointer slot is readable.
    let ptr = unsafe { *slot };
    ptr.is_null() || has_claim(ptr)
}

// Kani runs each harness in isolation. Native tests share these counters
// with unrelated threads, so only assert per-slot values there.
fn drained(expected_drops: usize) {
    #[cfg(not(kani))]
    let _ = expected_drops;
    #[cfg(kani)]
    {
        assert!(
            model::drops() == expected_drops,
            "each control block must run its destructor once"
        );
        assert!(model::empty(), "last release removes the registry entry");
        assert!(
            weak::live_weak_blocks() == 0,
            "the final weak claim must free its block"
        );
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::arc::weak::weak_state_invalidate)
)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_invalidation() {
    invalidation(kani::any());
}

fn invalidation(already_dead: bool) {
    // A cycle under retirement can still carry a teardown count. The
    // pointer must be disconnected independently of that count.
    let header = ObjHeader::new_shared(&CLASS);
    let mut state = weak::WeakTargetState {
        target: if already_dead {
            null_mut()
        } else {
            (&raw const header).cast_mut()
        },
        dead: already_dead,
    };
    weak::weak_state_invalidate(&mut state);
    // SAFETY: We own the state exclusively and the header stays in scope.
    let loaded = unsafe { weak::weak_state_try_upgrade(&mut state) };
    assert!(
        loaded.is_null() && header.raw_count_word(Relaxed) == -1,
        "invalidation excludes upgrades even with a teardown claim"
    );
    #[cfg(kani)]
    {
        kani::cover!(already_dead && state.dead, "idempotent invalidation");
        kani::cover!(
            !already_dead && state.target.is_null(),
            "disconnect a target with a nonzero count"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(crate::arc::weak::register, model::register))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::unregister, model::unregister))]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_slot_claims() {
    #[cfg(kani)]
    model::start();
    slot_claims(kani::any());
}

fn slot_claims(table_last: bool) {
    let header = ObjHeader::new_local(&CLASS);
    let target = (&raw const header).cast_mut();
    let mut first: *mut WeakControlBlock = null_mut();
    let mut second: *mut WeakControlBlock = null_mut();
    // SAFETY: Both exclusive slots start empty. The caller holds the live
    // header through all stores and keeps its storage until invalidation.
    unsafe {
        rt_weak_store(null_mut(), target);
        rt_weak_store(&raw mut first, target);
        assert!(!first.is_null());
        assert!(
            (*first).claims() == 2,
            "registration gives one table and one slot claim"
        );
        rt_weak_store(&raw mut second, target);
        assert!(
            first == second && (*first).claims() == 3,
            "aliased slots share one registration"
        );
        rt_weak_store(&raw mut first, target);
        assert!(
            first == second && (*second).claims() == 3,
            "same-target replacement balances the displaced claim"
        );
        rt_weak_store(&raw mut first, null_mut());
        assert!(
            first.is_null() && (*second).claims() == 2,
            "a null store clears just its own claim"
        );
        rt_weak_clear(&raw mut first);
        assert_eq!((*second).claims(), 2);
        if table_last {
            rt_weak_destroy(&raw mut second);
            assert!(second.is_null(), "destroy must clear a live slot");
        }
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
        if !table_last {
            assert!(
                (*second).claims() == 1,
                "invalidation leaves only the surviving slot"
            );
            rt_weak_destroy(&raw mut second);
            assert!(second.is_null(), "destroy must clear an expired slot");
        }
        rt_weak_destroy(&raw mut second);
    }
    drained(1);
    #[cfg(kani)]
    {
        kani::cover!(table_last, "registration releases the last claim");
        kani::cover!(!table_last, "expired slot releases the last claim");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(crate::arc::weak::register, model::register))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::unregister, model::unregister))]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_upgrade_order() {
    #[cfg(kani)]
    model::start();
    upgrade_order(kani::any(), kani::any());
}

fn upgrade_order(shared: bool, release_first: bool) {
    let header = if shared {
        ObjHeader::new_shared(&CLASS)
    } else {
        ObjHeader::new_local(&CLASS)
    };
    let sign = if shared { -1 } else { 1 };
    let target = (&raw const header).cast_mut();
    let mut slot: *mut WeakControlBlock = null_mut();
    // SAFETY: The slot is exclusive. A losing upgrade runs in the interval
    // between the final count transition and reclamation of the header.
    unsafe {
        assert!(rt_weak_load(null_mut()).is_null());
        assert!(rt_weak_load(&raw mut slot).is_null());
        rt_weak_store(&raw mut slot, target);
        if !shared {
            header.set_cycle_color(CycleColor::Purple);
        }
        if release_first {
            assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        }
        let owned = rt_weak_load(&raw mut slot);
        if release_first {
            assert!(
                owned.is_null() && header.raw_count_word(Relaxed) == 0,
                "zero strong count cannot be resurrected"
            );
        } else {
            assert!(
                owned == target && header.raw_count_word(Relaxed) == 2 * sign,
                "upgrade adds one claim without changing mode"
            );
            assert!(
                header.cycle_color() == CycleColor::Black,
                "a successful local upgrade clears purple"
            );
            assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::KeepAlive);
            assert_eq!(header.raw_count_word(Relaxed), sign);
            assert_eq!(rc_dec_step_kernel(owned, false), RcDecStep::DestroyNow);
        }
        invalidate_weak_for(target);
        // Reuse the same still-allocated header with a fresh live count.
        // An expired slot must no longer be connected to that address.
        header.count.store(sign, Relaxed);
        assert!(
            rt_weak_load(&raw mut slot).is_null() && header.raw_count_word(Relaxed) == sign,
            "address reuse must not revive an expired slot"
        );
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        rt_weak_destroy(&raw mut slot);
    }
    drained(1);
    #[cfg(kani)]
    {
        kani::cover!(shared && release_first, "shared final release wins");
        kani::cover!(shared && !release_first, "shared upgrade wins");
        kani::cover!(!shared && !release_first, "local candidate retained");
    }
}

// The search declares an object dead before it has removed the weak references
// to it. Its count is not zero then, so only the desk can refuse an upgrade.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(crate::arc::weak::register, model::register))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::unregister, model::unregister))]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_declared_dead() {
    #[cfg(kani)]
    {
        model::start();
        declared_dead(kani::any(), kani::any());
    }
    #[cfg(not(kani))]
    for member in [false, true] {
        for decided in [false, true] {
            declared_dead(member, decided);
        }
    }
}

fn declared_dead(member: bool, decided: bool) {
    use crate::arc::actors::{desk::Session, gate};
    #[cfg(not(kani))]
    let _search = crate::arc::actors::scan();
    let header = ObjHeader::new_shared(&CLASS);
    let target = (&raw const header).cast_mut();
    let mut slot: *mut WeakControlBlock = null_mut();
    let mut members = gate::Set::default();
    if member {
        members.insert(target.addr());
    }
    // SAFETY: The slot is exclusive and the header outlives it. Every
    // successful upgrade is returned.
    unsafe {
        rt_weak_store(&raw mut slot, target);
        let session = Session::open();
        if let Some(_check) = gate::Check::begin(members) {
            if decided && let Some(desk) = session.listen(|_| true) {
                desk.decide(gate::Set::default());
            }
            let owned = rt_weak_load(&raw mut slot);
            assert!(
                owned.is_null() == (member && decided),
                "a dead object is nil from the decision on"
            );
            if !owned.is_null() {
                assert_eq!(rc_dec_step_kernel(owned, false), RcDecStep::KeepAlive);
            }
            if !decided {
                let mut reported = false;
                let desk = session.listen(|reports| {
                    reported |= reports.contains(&target.addr());
                    true
                });
                assert!(desk.is_some());
                drop(desk);
                assert!(reported == member, "an upgrade keeps a member alive");
            }
        } else {
            // A retain in another native test was in the way.
            #[cfg(kani)]
            panic!("no retain is going on");
        }
        drop(session);
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
        rt_weak_destroy(&raw mut slot);
    }
    drained(1);
    #[cfg(kani)]
    {
        kani::cover!(member && decided, "refuse a dead object");
        kani::cover!(member && !decided, "report an upgrade");
        kani::cover!(!member && decided, "upgrade an unrelated object");
    }
}

/// The model has a single shard.
fn note_all() -> Vec<*mut ObjHeader> {
    #[cfg(kani)]
    return weak::note_some_actors(0).unwrap_or_default();
    #[cfg(not(kani))]
    (0..).map_while(weak::note_some_actors).flatten().collect()
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(crate::arc::weak::register, model::register))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::unregister, model::unregister))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::visit_registered, model::visit))]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_actor_notes() {
    #[cfg(kani)]
    {
        model::start();
        if kani::any() {
            scan_ordinary_class();
            return;
        }
    }
    static HOLDER: TypeDesc = TypeDesc {
        flags: TypeFlags::IS_ACTOR
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::REACHES_CYCLE),
        visit_strong: Some(finch_abi::descriptor::noop_visit_strong),
        ..CLASS
    };
    static MEMBER: TypeDesc = TypeDesc {
        flags: HOLDER.flags.union(TypeFlags::CAN_CYCLE),
        ..HOLDER
    };
    // Never publish a stack actor to the process-wide collector. Native
    // smoke covers the excluded holder. The real actor tests allocate
    // eligible actors on the heap and exercise the global collector.
    #[cfg(kani)]
    let cyclic: bool = kani::any();
    #[cfg(not(kani))]
    let cyclic = false;
    let noted: bool = kani::any();
    let header = ObjHeader::new_shared(if cyclic { &MEMBER } else { &HOLDER });
    let target = (&raw const header).cast_mut();
    // SAFETY: The shared receiver stays live through both observations. The
    // search copies its address and never reads through it.
    unsafe {
        weak::observe_actor(target);
        weak::observe_actor(target);
        assert!(
            header.raw_count_word(Relaxed) == -1,
            "observations are not strong claims"
        );
        #[cfg(kani)]
        assert!(
            weak::has_actor_observations() == cyclic,
            "only cycle members are registered"
        );
        #[cfg(kani)]
        kani::cover!(
            !cyclic && !weak::has_actor_observations(),
            "an acyclic owner is no root"
        );
        if !cyclic {
            drained(0);
            assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
            return;
        }
        // A search that began earlier must not hear of a death without a note.
        #[cfg(kani)]
        let session = crate::arc::actors::desk::Session::open();
        if noted {
            let roots = note_all();
            assert!(
                roots.as_slice() == [target] && header.raw_count_word(Relaxed) == -1,
                "repeat registrations give one root and no claim"
            );
        }
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
        #[cfg(kani)]
        {
            let mut reported = false;
            let desk = session.listen(|reports| {
                reported |= reports.contains(&target.addr());
                true
            });
            assert!(desk.is_some());
            drop(desk);
            assert!(
                reported == noted,
                "the death of a noted actor is reported before its fields go"
            );
            drop(session);
        }
        assert!(
            !weak::has_actor_observations(),
            "actor observation ends at invalidation"
        );
    }
    drained(1);
    #[cfg(kani)]
    {
        kani::cover!(noted, "a noted actor dies");
        kani::cover!(!noted, "an actor dies that no search has seen");
    }
}

// Native tests share the process-wide registry with concurrent actor
// tests. Only an isolated registry can require a completely empty scan.
#[cfg(kani)]
fn scan_ordinary_class() {
    let header = ObjHeader::new_shared(&CLASS);
    let target = (&raw const header).cast_mut();
    let mut slot = null_mut();
    // SAFETY: The sole slot owns its claim until cleared. The shared
    // header remains live until the scan and release have completed.
    unsafe {
        rt_weak_store(&raw mut slot, target);
        assert!(!slot.is_null());
        let roots = note_all();
        assert!(
            roots.is_empty() && header.raw_count_word(Relaxed) == -1,
            "a class with a weak reference is no root"
        );
        kani::cover!(roots.is_empty(), "skip a registered ordinary class");
        rt_weak_clear(&raw mut slot);
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
    }
    drained(1);
}

// A new registration may reuse a target address while an old block is
// still held by a slot. The two blocks must remain independent even then.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub(crate::arc::weak::register, model::register))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::unregister, model::unregister))]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_weak_slot_retarget() {
    #[cfg(kani)]
    model::start();
    retarget(kani::any());
}

fn retarget(alias_first: bool) {
    let header = ObjHeader::new_local(&CLASS);
    let target = (&raw const header).cast_mut();
    let mut slot: *mut WeakControlBlock = null_mut();
    let mut other: *mut WeakControlBlock = null_mut();
    // SAFETY: Both slots are exclusive and initialized. The old target
    // has no live claims at reuse. Its storage remains valid throughout.
    unsafe {
        rt_weak_store(&raw mut slot, target);
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
        let expired = slot;
        header.count.store(-1, Relaxed);
        if alias_first {
            rt_weak_store(&raw mut other, target);
            assert_ne!(other, expired);
            assert!(
                rt_weak_load(&raw mut slot).is_null(),
                "a new registration must not reconnect an expired slot"
            );
        }
        rt_weak_store(&raw mut slot, target);
        assert!(
            !slot.is_null() && slot != expired,
            "retarget must install the new block"
        );
        assert!(
            (*slot).claims() == 2 + usize::from(alias_first),
            "only the new table and slots own the replacement"
        );
        #[cfg(kani)]
        assert!(
            weak::live_weak_blocks() == 1,
            "retarget must release the old expired block"
        );
        let owned = rt_weak_load(&raw mut slot);
        assert!(
            owned == target && header.raw_count_word(Relaxed) == -2,
            "retarget upgrades the new shared generation"
        );
        assert_eq!(rc_dec_step_kernel(owned, false), RcDecStep::KeepAlive);
        rt_weak_destroy(&raw mut slot);
        rt_weak_clear(&raw mut other);
        assert_eq!(rc_dec_step_kernel(target, false), RcDecStep::DestroyNow);
        invalidate_weak_for(target);
    }
    drained(2);
    #[cfg(kani)]
    {
        kani::cover!(alias_first, "redirect to an existing registration");
        kani::cover!(!alias_first, "redirect to a newly allocated block");
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_weak_invalidation();
    invalidation(true);
    proof_weak_slot_claims();
    slot_claims(true);
    proof_weak_upgrade_order();
    for shared in [false, true] {
        for release_first in [false, true] {
            upgrade_order(shared, release_first);
        }
    }
    proof_weak_declared_dead();
    proof_weak_actor_notes();
    proof_weak_slot_retarget();
    retarget(true);
}

#[cfg(all(feature = "kani-check", test, not(kani)))]
#[test]
fn weak_slots_and_upgrade_order() {
    smoke();
}

// Exercise the real registry and final Box drop while another thread
// retires the displaced target. Only this thread ever accesses the slot.
#[cfg(all(feature = "kani-check", test, not(kani)))]
#[test]
fn replacing_the_only_weak_slot_races_final_release() {
    use crate::arc::rt_handle::{HandleDesc, new_owned_handle};
    use std::sync::{Arc, Barrier};

    static DESC: HandleDesc<Arc<()>> = HandleDesc::new(0x5745_414B_0003);
    for _ in 0..if cfg!(miri) { 4 } else { 128 } {
        let old = Arc::new(());
        let new = Arc::new(());
        let prior = new_owned_handle(&DESC, Arc::clone(&old));
        let next = new_owned_handle(&DESC, Arc::clone(&new));
        let mut slot = null_mut();
        // SAFETY: The slot is exclusive and prior carries the strong claim.
        unsafe { rt_weak_store(&raw mut slot, prior.as_ptr()) };
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                drop(prior);
            });
            start.wait();
            // SAFETY: Only the old target can be retired concurrently.
            // The slot owns the displaced block until replacement.
            unsafe { rt_weak_store(&raw mut slot, next.as_ptr()) };
        });
        assert_eq!(Arc::strong_count(&old), 1);
        // SAFETY: The slot remains initialized and exclusively borrowed.
        let held = unsafe { rt_weak_load(&raw mut slot) };
        assert_eq!(held, next.as_ptr());
        drop(next);
        assert_eq!(Arc::strong_count(&new), 2);
        // SAFETY: The load returned the final live claim. Its release
        // invalidates the weak slot before the payload is freed.
        unsafe {
            crate::arc::rt_rc_dec(held);
            assert!(rt_weak_load(&raw mut slot).is_null());
            rt_weak_destroy(&raw mut slot);
        }
        assert!(slot.is_null());
        assert_eq!(Arc::strong_count(&new), 1);
    }
}
