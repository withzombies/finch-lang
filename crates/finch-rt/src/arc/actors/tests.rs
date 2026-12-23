#![cfg(test)]

use super::gate::{parts, parts_for};
use super::*;
use crate::arc::rt_handle::OwnedHandle;
use crate::arc::{
    rt_alloc_obj, rt_make_shared, rt_rc_inc, rt_weak_destroy, rt_weak_load, rt_weak_store,
};
use crate::collections::array::{array_elem_ops_rc, array_new_cyclic, rt_array_push};
use crate::sync::{rt_actor_enter, rt_actor_exit};
use finch_abi::{OBJ_HEADER_SIZE, TypeDesc, TypeFlags, VisitCallbackFn};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

// The prompt-release test excludes collectors, while the cycle test
// needs its collection attempts to make progress.
static ACTOR_TESTS: Mutex<()> = Mutex::new(());

#[test]
fn automatic_searches_use_a_small_share_of_the_time() {
    for cost in [500, 20_000, 3_000_000, 150_000_000] {
        // A program that reaches a safe point every microsecond.
        let (mut now, mut paid_at, mut spent) = (0, 0, 0);
        while now < 60_000_000_000 {
            if may_search(paid_at, now) {
                now += cost;
                spent += cost;
                paid_at = paid_after(paid_at, now, cost);
            }
            now += if may_search(paid_at, now) {
                1_000
            } else {
                100_000
            };
        }
        let allowed = now / SHARE + AHEAD_NS / SHARE + cost;
        assert!(spent <= allowed, "{cost} ns each: {spent} of {allowed}");
        assert!(spent >= allowed / 3, "{cost} ns each: {spent} of {allowed}");
    }
    // The first searches of a program do not wait.
    assert!(may_search(paid_after(0, 5_000, 10_000_000), 5_000));
    assert!(!may_search(paid_after(0, 5_000, 10_000_001), 5_000));
    assert_eq!(paid_after(u64::MAX, 1, u64::MAX), u64::MAX);
}

/// Waits up to `seconds`. Miri on macOS has no timed wait.
fn becomes_true(seconds: u64, condition: impl Fn() -> bool) -> bool {
    let end = Instant::now() + std::time::Duration::from_secs(seconds);
    while !condition() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

static ACTOR: TypeDesc = TypeDesc {
    type_id: 0xAC10_0010,
    size: OBJ_HEADER_SIZE + 16,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_ACTOR
        .union(TypeFlags::SHAREABLE)
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: Some(release_fields),
    visit_strong: Some(visit_fields),
    promote_children: None,
};

static LINK: TypeDesc = TypeDesc {
    type_id: 0xAC10_0011,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::CAN_CYCLE),
    ..ACTOR
};

static PROBE: TypeDesc = TypeDesc {
    type_id: 0xAC10_0012,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
    drop_hook: Some(drop_probe),
    destroy_fields: None,
    visit_strong: None,
    ..ACTOR
};

extern "C" fn visit_fields(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: This test descriptor has exactly two initialized strong fields.
    let fields = unsafe { payload.cast::<[Object; 2]>().read() };
    for child in fields {
        if !child.is_null() {
            cb(child, ctx);
        }
    }
}

extern "C" fn release_fields(payload: *mut u8) {
    // SAFETY: The two claims belong to the object being destroyed.
    unsafe {
        for child in payload.cast::<[Object; 2]>().read() {
            rt_rc_dec(child);
        }
    }
}

extern "C" fn drop_probe(payload: *mut u8) {
    // SAFETY: This class owns one initialized Arc and runs its hook once.
    let drops = unsafe { payload.cast::<Arc<AtomicUsize>>().read() };
    assert!(!crate::arc::is_sweeping_current());
    drops.fetch_add(1, Ordering::SeqCst);
}

fn open(obj: Object) {
    // SAFETY: Tests retain this initialized receiver through its turn.
    assert_eq!(unsafe { rt_actor_enter(obj, core::ptr::null(), 0) }, 1);
}

#[test]
fn an_actor_that_only_reaches_a_cycle_gets_no_collector_pin() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    static HOLDER: TypeDesc = TypeDesc {
        flags: TypeFlags::IS_ACTOR
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::REACHES_CYCLE),
        ..ACTOR
    };
    // SAFETY: A fresh zeroed holder has two null strong fields. Keep
    // the original claim until after releasing all temporary pins.
    unsafe {
        let holder = rt_alloc_obj(&HOLDER);
        crate::arc::weak::observe_actor(holder);
        let pins = pin_observed_actors();
        let pinned = pins.contains(&holder);
        for pin in pins {
            rt_rc_dec(pin);
        }
        rt_rc_dec(holder);
        assert!(!pinned);
    }
}

#[test]
fn room_member_cycle_with_private_array_and_duplicate_aliases() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let drops = Arc::new(AtomicUsize::new(0));
    // SAFETY: Initialize each fixed payload before publication. Every
    // claim is assigned to exactly one field, test client, or reply.
    unsafe {
        let room = rt_alloc_obj(&ACTOR);
        let member = rt_alloc_obj(&ACTOR);
        let link = rt_alloc_obj(&LINK);
        let resource = rt_alloc_obj(&PROBE);
        let payload = |ptr: Object| ptr.cast::<u8>().add(OBJ_HEADER_SIZE);
        payload(resource)
            .cast::<Arc<AtomicUsize>>()
            .write(Arc::clone(&drops));
        // Room -> two aliases of a private class -> array -> Member -> Room.
        let ops = array_elem_ops_rc();
        let array = array_new_cyclic(1, ops);
        let array = rt_array_push(array, (&raw const member).cast(), &ops);
        payload(link)
            .cast::<[Object; 2]>()
            .write([array.cast(), resource]);
        rt_rc_inc(link);
        payload(room).cast::<[Object; 2]>().write([link, link]);
        rt_rc_inc(room);
        payload(member).cast::<Object>().write(room);
        let mut weak = core::ptr::null_mut();
        rt_weak_store(&raw mut weak, link);
        rt_make_shared(room);
        assert!(!(*link).is_shared(Ordering::Acquire));
        open(member);
        rt_actor_exit(member);
        open(room);
        rt_rc_dec(member);
        collect();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        rt_actor_exit(room);
        // A client, then an in-flight reply, independently keeps the
        // complete group alive even with both mailboxes idle.
        collect();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        let reply = OwnedHandle::retain(room).unwrap();
        rt_rc_dec(room);
        collect();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        open(reply.as_ptr());
        rt_actor_exit(reply.as_ptr());
        drop(reply);
        for _ in 0..100 {
            collect();
            if drops.load(Ordering::SeqCst) != 0 {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(rt_weak_load(&raw mut weak).is_null());
        rt_weak_destroy(&raw mut weak);
        collect();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

// A task that owns a mutex can replace its value and free the old one.
// The scan may only follow the value while no task can become the owner.
#[test]
fn a_mutex_is_read_only_while_no_task_can_own_it() {
    use crate::sync::mutex::{RtMutex, rt_mutex_free, rt_mutex_lock, rt_mutex_new};
    use crate::sync::rt_mutex_unlock;

    static BOX: TypeDesc = TypeDesc {
        type_id: 0xAC10_0013,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::IS_MUTEX)
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::CAN_CYCLE),
        destroy_fields: Some(free_lock),
        visit_strong: Some(visit_value),
        ..ACTOR
    };
    static VISITS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn free_lock(payload: *mut u8) {
        // SAFETY: The box owns its lock and is destroyed once.
        unsafe { rt_mutex_free(payload.cast::<*mut RtMutex>().read()) };
    }

    extern "C" fn visit_value(payload: *mut u8, _: VisitCallbackFn, _: *mut u8) {
        // SAFETY: The payload starts with the address of a live lock.
        let taken = unsafe { mutex::pause_box(payload.cast()) };
        assert!(taken.is_none(), "another task could replace the value");
        VISITS.fetch_add(1, Ordering::SeqCst);
    }

    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: The test holds one claim on the actor and moves the claim
    // on the box into it. The pins are the only other claims.
    unsafe {
        let actor = rt_alloc_obj(&ACTOR);
        let lock = rt_mutex_new(0);
        let boxed = crate::arc::alloc_obj_shared(&BOX);
        boxed.add(1).cast::<*mut RtMutex>().write(lock);
        actor.add(1).cast::<Object>().write(boxed);
        let scan = || {
            rt_rc_inc(actor);
            let paused = Paused::default();
            let mut pins = vec![actor];
            assert!(identify(&mut pins, &|obj| paused.stable(obj, &|_| true)).is_none());
            drop(paused);
            rt_rc_dec(actor);
            VISITS.load(Ordering::SeqCst)
        };
        crate::sync::run_in_fresh_task(|_| {
            assert_eq!(rt_mutex_lock(lock), 0);
            assert_eq!(scan(), 0);
            rt_mutex_unlock(lock);
        });
        assert_eq!(scan(), 1);
        // The scan resumed the mutex. Another task can own it again.
        crate::sync::run_in_fresh_task(|_| {
            assert_eq!(rt_mutex_lock(lock), 0);
            rt_mutex_unlock(lock);
        });
        rt_rc_dec(actor);
    }
}

#[test]
fn the_gate_has_two_parts_for_each_core() {
    for (cores, parts) in [
        (0, 1),
        (1, 2),
        (3, 8),
        (10, 32),
        (18, 64),
        (128, 256),
        (300, 512),
        (usize::MAX, 512),
    ] {
        assert_eq!(parts_for(cores), parts, "{cores} cores");
    }
}

// Another test may be retaining something, so an announcement can fail.
fn announce(members: &[Object]) -> Check {
    let end = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(check) = Check::begin(members.iter().map(|obj| obj.addr()).collect()) {
            return check;
        }
        assert!(Instant::now() < end, "a retain does not end");
        std::thread::yield_now();
    }
}

#[test]
fn a_retain_in_any_part_defers_the_announcement() {
    let _search = gate::scan();
    for part in parts() {
        let retain = part.enter();
        assert!(Check::begin(gate::Set::new()).is_none());
        drop(retain);
    }
    drop(announce(&[]));
    // All parts are open again, for every thread.
    for part in parts() {
        drop(part.enter());
    }
}

#[test]
fn a_reference_that_is_taken_during_a_comparison_keeps_what_it_leads_to() {
    let _search = gate::scan();
    let [a, b, c] = [actor(), actor(), actor()];
    let [a, b, c] = [&a, &b, &c].map(OwnedHandle::as_ptr);
    let node = |edges: Vec<Object>| graph::Node::new(edges, 1, false);
    let graph = graph::Graph::from([(a, node(vec![b])), (b, node(vec![])), (c, node(vec![]))]);
    let check = announce(&[a, b, c]);
    // SAFETY: The handles outlive this. Each claim is returned.
    unsafe {
        rt_rc_inc(a);
        rt_rc_dec(a);
    }
    let alive = check.decide(gate::Set::new(), |alive, reports| {
        graph::set_aside(&graph, alive, reports);
    });
    assert_eq!(*alive, gate::Set::from([a.addr(), b.addr()]));
}

#[test]
fn a_weak_reference_to_a_dead_object_is_nil_from_the_decision_on() {
    let _search = gate::scan();
    let target = actor();
    let mut slot = core::ptr::null_mut();
    // SAFETY: The handle keeps the target alive, and only this thread uses
    // the slot. Every upgrade is released.
    unsafe {
        rt_weak_store(&raw mut slot, target.as_ptr());
        let check = announce(&[target.as_ptr()]);
        let found = rt_weak_load(&raw mut slot);
        assert_eq!(found, target.as_ptr());
        rt_rc_dec(found);
        let mut reported = Vec::new();
        check.decide(gate::Set::new(), |_, reports| reported.extend(reports));
        assert_eq!(reported, [target.as_ptr().addr()]);
        assert!(rt_weak_load(&raw mut slot).is_null());
        drop(check);
        // This decision was not a real one, so the target is still there.
        let found = rt_weak_load(&raw mut slot);
        assert_eq!(found, target.as_ptr());
        rt_rc_dec(found);
        rt_weak_destroy(&raw mut slot);
    }
}

// A search that has declared a group dead still has to detach it, which takes
// long for a large one. Tasks that take a reference waited for this before.
#[test]
fn a_retain_does_not_wait_until_a_dead_group_is_detached() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let other = actor();
    let mut slot = core::ptr::null_mut();
    // SAFETY: The ring keeps no claims but those in its own fields. Only this
    // thread uses the slot, which outlives the held lock and the search.
    unsafe {
        let ring = rt_alloc_obj(&ACTOR);
        open(ring);
        rt_actor_exit(ring);
        let link = rt_alloc_obj(&LINK);
        rt_make_shared(link);
        rt_weak_store(&raw mut slot, link);
        // The search needs this lock to remove the weak reference.
        let held = crate::arc::weak::hold_target(slot);
        link.add(1).cast::<Object>().write(ring);
        ring.add(1).cast::<Object>().write(link);
        let ring = ring.addr();
        let done = AtomicBool::new(false);
        let retained = AtomicBool::new(false);
        let in_time = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    collect();
                    std::thread::yield_now();
                }
            });
            let decided = becomes_true(10, || gate::declared_dead(ring));
            scope.spawn(|| {
                rt_rc_inc(other.as_ptr());
                rt_rc_dec(other.as_ptr());
                retained.store(true, Ordering::Relaxed);
            });
            let in_time = becomes_true(5, || retained.load(Ordering::Relaxed));
            done.store(true, Ordering::Relaxed);
            drop(held);
            decided && in_time
        });
        assert!(in_time, "a retain waited for a search");
        assert!(rt_weak_load(&raw mut slot).is_null());
        rt_weak_destroy(&raw mut slot);
    }
}

// Each task holds one reference into a ring and walks along it. It takes the
// next reference before it releases the last, or finds the ring again through
// a weak reference. Some search always runs. Miri notices a use after a free.
#[test]
fn a_group_stays_as_long_as_a_task_walks_through_it() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    const TASKS: usize = 3;
    let (rounds, steps) = if cfg!(miri) { (3, 6) } else { (200, 200) };
    for _ in 0..rounds {
        let done = AtomicUsize::new(0);
        let mut observer = core::ptr::null_mut();
        // SAFETY: Every task starts with a claim of its own on the first
        // actor and returns the one that it ends with. The fields of the ring
        // do not change. Each weak slot belongs to one thread.
        unsafe {
            let [a, b] = [(); 2].map(|()| {
                let obj = rt_alloc_obj(&ACTOR);
                open(obj);
                rt_actor_exit(obj);
                obj
            });
            a.add(1).cast::<Object>().write(b);
            rt_rc_inc(a);
            b.add(1).cast::<Object>().write(a);
            rt_weak_store(&raw mut observer, a);
            let tasks: Vec<_> = (0..TASKS)
                .map(|_| OwnedHandle::retain(a).unwrap())
                .collect();
            rt_rc_dec(a);
            std::thread::scope(|scope| {
                for (i, start) in tasks.into_iter().enumerate() {
                    let done = &done;
                    scope.spawn(move || {
                        let mut at = start.into_raw();
                        let mut weak = core::ptr::null_mut();
                        for step in 0..steps * (i + 1) {
                            let next = if step % 3 == 2 {
                                rt_weak_store(&raw mut weak, at);
                                rt_weak_load(&raw mut weak)
                            } else {
                                let next = at.add(1).cast::<Object>().read();
                                rt_rc_inc(next);
                                next
                            };
                            assert!(!next.is_null(), "this task still holds the group");
                            rt_rc_dec(at);
                            at = next;
                        }
                        rt_rc_dec(at);
                        rt_weak_destroy(&raw mut weak);
                        done.fetch_add(1, Ordering::Relaxed);
                    });
                }
                while done.load(Ordering::Relaxed) < TASKS {
                    collect();
                    std::thread::yield_now();
                }
            });
            // Nobody can reach the group now, so a search frees it.
            let end = Instant::now() + std::time::Duration::from_secs(60);
            loop {
                collect();
                let found = rt_weak_load(&raw mut observer);
                if found.is_null() {
                    break;
                }
                rt_rc_dec(found);
                assert!(Instant::now() < end, "a dead group stays");
                std::thread::yield_now();
            }
            rt_weak_destroy(&raw mut observer);
        }
    }
}

#[test]
fn an_ordinary_safe_point_waits_until_earlier_searches_are_paid_for() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let drops = Arc::new(AtomicUsize::new(0));
    PAID_AT.store(u64::MAX, Ordering::SeqCst);
    // SAFETY: The actor owns one claim on itself and one initialized
    // resource. Its last client claim is released once.
    unsafe {
        let actor = rt_alloc_obj(&ACTOR);
        let resource = rt_alloc_obj(&PROBE);
        let payload = |ptr: Object| ptr.cast::<u8>().add(OBJ_HEADER_SIZE);
        payload(resource)
            .cast::<Arc<AtomicUsize>>()
            .write(Arc::clone(&drops));
        rt_rc_inc(actor);
        payload(actor)
            .cast::<[Object; 2]>()
            .write([actor, resource]);
        rt_make_shared(actor);
        open(actor);
        rt_actor_exit(actor);
        rt_rc_dec(actor);
    }
    for _ in 0..100 {
        assert_eq!(collect_sometimes(), 0);
    }
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    PAID_AT.store(0, Ordering::SeqCst);
    // Another thread's retain can put a search off.
    let end = Instant::now() + std::time::Duration::from_secs(10);
    while drops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
        collect_sometimes();
        std::thread::yield_now();
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn last_release_of_uncycled_actor_is_prompt() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let drops = Arc::new(AtomicUsize::new(0));
    // SAFETY: The live actor owns one initialized resource until final release.
    unsafe {
        let actor = rt_alloc_obj(&ACTOR);
        let resource = rt_alloc_obj(&PROBE);
        resource
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<Arc<AtomicUsize>>()
            .write(Arc::clone(&drops));
        actor
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<Object>()
            .write(resource);
        // Entry registers this actor for collection. Keep parallel scans
        // from taking a temporary strong pin so our release is the last.
        let _search = gate::scan();
        open(actor);
        rt_actor_exit(actor);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        rt_rc_dec(actor);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

/// An actor with two null fields.
fn actor() -> OwnedHandle {
    // SAFETY: The handle takes a claim of its own before the first one goes.
    unsafe {
        let obj = rt_alloc_obj(&ACTOR);
        let handle = OwnedHandle::retain(obj).unwrap();
        rt_rc_dec(obj);
        handle
    }
}

/// Runs `other` on a second thread while a search reads the fields of an
/// actor. Returns whether it came back before the search went on.
fn finishes_during_a_search(other: impl FnOnce() + Send) -> bool {
    static READER: TypeDesc = TypeDesc {
        type_id: 0xAC10_0014,
        visit_strong: Some(wait_for_the_other_thread),
        ..ACTOR
    };
    static READING: AtomicBool = AtomicBool::new(false);
    static CAME_BACK: AtomicBool = AtomicBool::new(false);
    static IN_TIME: AtomicBool = AtomicBool::new(false);

    extern "C" fn wait_for_the_other_thread(_: *mut u8, _: VisitCallbackFn, _: *mut u8) {
        if !READING.swap(true, Ordering::Relaxed) {
            let in_time = becomes_true(5, || CAME_BACK.load(Ordering::Relaxed));
            IN_TIME.store(in_time, Ordering::Relaxed);
        }
    }

    // One test at a time uses this. The caller holds ACTOR_TESTS.
    READING.store(false, Ordering::Relaxed);
    CAME_BACK.store(false, Ordering::Relaxed);
    // SAFETY: The test keeps its claim until all searches have ended. The
    // fields are null and the visitor does not read them.
    unsafe {
        let actor = rt_alloc_obj(&READER);
        open(actor);
        rt_actor_exit(actor);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert!(becomes_true(10, || READING.load(Ordering::Relaxed)));
                other();
                CAME_BACK.store(true, Ordering::Relaxed);
            });
            while !READING.load(Ordering::Relaxed) {
                collect();
                std::thread::yield_now();
            }
        });
        rt_rc_dec(actor);
    }
    IN_TIME.load(Ordering::Relaxed)
}

#[test]
#[ignore = "a search stops all actor calls until step 2c of the RFC"]
fn a_call_to_another_actor_does_not_wait_for_a_search() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let counter = actor();
    assert!(finishes_during_a_search(|| {
        for _ in 0..100 {
            open(counter.as_ptr());
            rt_actor_exit(counter.as_ptr());
        }
    }));
}
