#![cfg(test)]

use super::desk::Session;
use super::gate::{Check, parts, parts_for};
use super::*;
use crate::arc::rt_handle::OwnedHandle;
use crate::arc::{
    rt_alloc_obj, rt_make_shared, rt_rc_dec, rt_rc_inc, rt_weak_destroy, rt_weak_load,
    rt_weak_store,
};
use crate::collections::array::{
    array_elem_ops_rc, array_new_cyclic, rt_array_data_ptr, rt_array_push,
};
use crate::sync::mutex::{RtMutex, rt_mutex_destroy, rt_mutex_init, rt_mutex_lock};
use crate::sync::{rt_actor_enter, rt_actor_exit, rt_mutex_unlock};
use finch_abi::{MUTEX_VALUE_OFFSET, OBJ_HEADER_SIZE, TypeDesc, TypeFlags, VisitCallbackFn};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

// The prompt-release test excludes collectors, while the cycle test
// needs its collection attempts to make progress.
pub(super) static ACTOR_TESTS: Mutex<()> = Mutex::new(());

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
pub(super) fn becomes_true(seconds: u64, condition: impl Fn() -> bool) -> bool {
    let end = Instant::now() + std::time::Duration::from_secs(seconds);
    while !condition() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

pub(super) static ACTOR: TypeDesc = TypeDesc {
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

pub(super) static LINK: TypeDesc = TypeDesc {
    type_id: 0xAC10_0011,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::CAN_CYCLE),
    ..ACTOR
};

pub(super) static PROBE: TypeDesc = TypeDesc {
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

pub(super) fn open(obj: Object) {
    // SAFETY: Tests retain this initialized receiver through its turn.
    assert_eq!(unsafe { rt_actor_enter(obj, core::ptr::null(), 0) }, 1);
}

#[test]
fn an_actor_that_only_reaches_a_cycle_is_no_root() {
    static HOLDER: TypeDesc = TypeDesc {
        flags: TypeFlags::IS_ACTOR
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::REACHES_CYCLE),
        ..ACTOR
    };
    // SAFETY: A fresh zeroed holder has two null strong fields.
    unsafe {
        let holder = rt_alloc_obj(&HOLDER);
        open(holder);
        rt_actor_exit(holder);
        assert!(!roots::contains(holder));
        rt_rc_dec(holder);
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
        // Another test may hold the right to search for a while.
        let end = Instant::now() + std::time::Duration::from_secs(10);
        while drops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
            collect();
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
    static BOX: TypeDesc = TypeDesc {
        type_id: 0xAC10_0013,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::IS_MUTEX)
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::CAN_CYCLE),
        size: MUTEX_VALUE_OFFSET,
        payload_offset: MUTEX_VALUE_OFFSET,
        destroy_fields: Some(free_lock),
        visit_strong: Some(visit_value),
        ..ACTOR
    };
    static VISITS: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn free_lock(payload: *mut u8) {
        // SAFETY: The object owns its lock and is destroyed once.
        unsafe { rt_mutex_destroy(mutex_of(payload)) };
    }

    extern "C" fn visit_value(payload: *mut u8, _: VisitCallbackFn, _: *mut u8) {
        // SAFETY: The payload belongs to a live object with a lock.
        let lock = unsafe { &*mutex_of(payload) };
        assert!(lock.is_noted(), "another task could replace the value");
        VISITS.fetch_add(1, Ordering::SeqCst);
    }

    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    // SAFETY: The test holds one claim on the actor and moves the claim
    // on the box into it. The pins are the only other claims.
    unsafe {
        let actor = rt_alloc_obj(&ACTOR);
        let boxed = crate::arc::alloc_obj_shared(&BOX);
        let lock = boxed.cast::<RtMutex>();
        rt_mutex_init(lock);
        actor.add(1).cast::<Object>().write(boxed);
        let scan = || {
            let mut search = Search::begin(|| vec![actor]);
            while search.step() {}
            assert!(search.finish().is_empty());
            VISITS.load(Ordering::SeqCst)
        };
        crate::sync::run_in_fresh_task(|_| {
            assert_eq!(rt_mutex_lock(lock, core::ptr::null(), 0), 0);
            assert_eq!(scan(), 0);
            rt_mutex_unlock(lock);
        });
        assert_eq!(scan(), 1);
        // The next owner takes the note away.
        crate::sync::run_in_fresh_task(|_| {
            assert_eq!(rt_mutex_lock(lock, core::ptr::null(), 0), 0);
            assert!(!(*lock).is_noted());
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
        if let Some(check) =
            Check::begin(gate::Set::from_iter(members.iter().map(|obj| obj.addr())))
        {
            return check;
        }
        assert!(Instant::now() < end, "a retain does not end");
        std::thread::yield_now();
    }
}

#[test]
fn a_retain_in_any_part_defers_the_announcement() {
    let _search = scan();
    for part in parts() {
        let retain = part.enter();
        assert!(Check::begin(gate::Set::default()).is_none());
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
    let _search = scan();
    let [a, b, c] = [actor(), actor(), actor()];
    let [a, b, c] = [&a, &b, &c].map(OwnedHandle::as_ptr);
    let mut graph = graph::Graph::new(vec![a, b, c]);
    graph.add(a, &[b], graph::State::Read);
    let session = Session::open();
    let _check = announce(&[a, b, c]);
    graph.begin_list();
    while graph.list_some(1) {}
    // SAFETY: The handles outlive this. Each claim is returned.
    unsafe {
        rt_rc_inc(a);
        rt_rc_dec(a);
    }
    let desk = session.listen(|reports| {
        graph.keep_reported(reports);
        graph.settle(usize::MAX)
    });
    drop(desk.unwrap());
    assert_eq!(
        graph.take_revived(),
        gate::Set::from_iter([a.addr(), b.addr()])
    );
}

#[test]
fn a_weak_reference_to_a_dead_object_is_nil_from_the_decision_on() {
    let _search = scan();
    let target = actor();
    let mut slot = core::ptr::null_mut();
    // SAFETY: The handle keeps the target alive, and only this thread uses
    // the slot. Every upgrade is released.
    unsafe {
        rt_weak_store(&raw mut slot, target.as_ptr());
        let session = Session::open();
        let check = announce(&[target.as_ptr()]);
        let found = rt_weak_load(&raw mut slot);
        assert_eq!(found, target.as_ptr());
        rt_rc_dec(found);
        let mut reported = Vec::new();
        let desk = session.listen(|reports| {
            reported.extend(reports);
            true
        });
        desk.unwrap().decide(gate::Set::default());
        // Another test may take away a note that an earlier search left.
        assert!(reported.contains(&target.as_ptr().addr()));
        assert!(rt_weak_load(&raw mut slot).is_null());
        drop(check);
        drop(session);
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
    // A search of another test may still wait.
    drop(scan());
    for _ in 0..100 {
        assert_eq!(collect_sometimes(), 0);
    }
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    // Another thread's retain can put a search off.
    let end = Instant::now() + std::time::Duration::from_secs(10);
    while drops.load(Ordering::SeqCst) == 0 && Instant::now() < end {
        // Each slice is paid for. Miri does little in a slice, and the wait
        // for the next one would then be longer than this test.
        PAID_AT.store(0, Ordering::SeqCst);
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
        let _search = scan();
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
fn a_call_to_another_actor_does_not_wait_for_a_search() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // It belongs to no cycle, so the search does not know it. The first call
    // to one that the search has read waits for the piece that is going on,
    // and the visitor above does not let that end.
    static OUTSIDE: TypeDesc = TypeDesc {
        type_id: 0xAC10_0016,
        flags: TypeFlags::IS_ACTOR.union(TypeFlags::SHAREABLE),
        ..ACTOR
    };
    // SAFETY: The handle takes a second claim and this returns the first.
    let counter = unsafe {
        let obj = rt_alloc_obj(&OUTSIDE);
        let handle = OwnedHandle::retain(obj).unwrap();
        rt_rc_dec(obj);
        handle
    };
    // The clock of Miri counts steps, and 100 calls take five seconds of it.
    let calls = if cfg!(miri) { 20 } else { 100 };
    assert!(finishes_during_a_search(|| {
        for _ in 0..calls {
            open(counter.as_ptr());
            rt_actor_exit(counter.as_ptr());
        }
    }));
}

fn note_roots() -> Vec<Object> {
    (0..).map_while(roots::note_some).flatten().collect()
}

/// Enough pieces to reach every phase. Under Miri each has one object.
const STEPS: usize = if cfg!(miri) { 80 } else { 5 };

/// Runs a search that starts at `root`, and `change` after `steps` pieces.
/// Returns the number of dead objects, which are freed. The caller holds the
/// right to search, or another test may free the group first.
fn search_with_a_change(root: Object, steps: usize, change: impl FnOnce()) -> usize {
    let mut search = Search::begin(|| {
        // Every root gets a note. Look only at this one.
        let mut roots = note_roots();
        roots.retain(|&obj| obj == root);
        roots
    });
    for _ in 0..steps {
        search.step();
    }
    change();
    while search.step() {}
    let retired = search.finish();
    let count = retired.len();
    // SAFETY: The search has ended and nobody can reach these objects.
    unsafe { release_group(retired) };
    count
}

/// A shared array that owns `count` objects.
pub(super) fn array_of_links(count: usize) -> Object {
    let ops = array_elem_ops_rc();
    // SAFETY: The array takes a claim of its own on each fresh element.
    unsafe {
        let mut items = array_new_cyclic(count + 1, ops);
        for _ in 0..count {
            let link = rt_alloc_obj(&LINK);
            items = rt_array_push(items, (&raw const link).cast(), &ops);
            rt_rc_dec(link);
        }
        rt_make_shared(items.cast());
        items.cast()
    }
}

/// An actor that refers to itself through an array with `count` elements. The
/// caller owns no claim any more.
fn ring_through_an_array(count: usize) -> Object {
    let ops = array_elem_ops_rc();
    // SAFETY: Every claim moves into the ring.
    unsafe {
        let root = rt_alloc_obj(&ACTOR);
        open(root);
        let mut items = array_new_cyclic(count, ops);
        for i in 0..count {
            // The array takes a claim of its own.
            if i == count - 1 {
                items = rt_array_push(items, (&raw const root).cast(), &ops);
            } else {
                let link = rt_alloc_obj(&LINK);
                rt_make_shared(link);
                items = rt_array_push(items, (&raw const link).cast(), &ops);
                rt_rc_dec(link);
            }
        }
        rt_make_shared(items.cast());
        root.add(1).cast::<Object>().write(items.cast());
        rt_actor_exit(root);
        rt_rc_dec(root);
        root
    }
}

// A task waits for one piece at most, so no piece may grow with the graph.
#[test]
fn a_large_array_is_read_in_pieces() {
    let _search = scan();
    let count = if cfg!(miri) { 40 } else { 5000 };
    let root = ring_through_an_array(count);
    let end = Instant::now() + std::time::Duration::from_secs(10);
    let retired = loop {
        let mut search = Search::begin(|| vec![root]);
        let mut found = search.found();
        while search.step() {
            let new = search.found().saturating_sub(found);
            assert!(new <= search::PIECE, "one long piece");
            found = search.found();
        }
        // Another test may be retaining something. Then the search gives up.
        let retired = search.finish();
        if !retired.is_empty() || Instant::now() >= end {
            break retired;
        }
    };
    // The elements, the array and the actor.
    assert_eq!(retired.len(), count + 1);
    // SAFETY: The search has ended and nobody can reach these objects.
    unsafe { release_group(retired) };
}

// A worker does a slice of the search and then runs tasks again. The next slice
// goes on where this one stopped, on any thread.
#[test]
fn a_search_goes_on_where_it_stopped() {
    // Other threads could go on with a search in the usual place.
    let _right = scan();
    let mut search = None;
    let count = if cfg!(miri) { 40 } else { 5000 };
    ring_through_an_array(count);
    let end = Instant::now() + std::time::Duration::from_secs(60);
    let mut slices = 0;
    loop {
        // Each slice has time for one piece.
        let search = &mut search;
        let retired = std::thread::scope(|scope| {
            let one = scope.spawn(|| release(slice(search, 0)));
            one.join().unwrap()
        });
        slices += 1;
        // Another test may have dead objects too.
        if retired > count {
            break;
        }
        assert!(Instant::now() < end, "the search does not get on");
    }
    assert!(slices > 5, "the whole search in {slices} slices");
}

// A weak load during the last comparison is a use, so that comparison must not
// grow with the rest of the program. Here a task looks between any two slices.
#[test]
fn a_small_dead_group_is_freed_although_a_task_looks_at_it() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let count = if cfg!(miri) { 40 } else { 5000 };
    let end = Instant::now() + std::time::Duration::from_secs(10);
    let mut slot = core::ptr::null_mut();
    // SAFETY: The large ring keeps its claims, and this test one more. Only
    // this thread uses the slot.
    unsafe {
        // No other search may free a ring before the claims are here.
        let right = scan();
        let large = ring_through_an_array(count);
        rt_rc_inc(large);
        rt_weak_store(&raw mut slot, ring_through_an_array(3));
        drop(right);
        loop {
            let mut right = SEARCH.lock().unwrap_or_else(|e| e.into_inner());
            // Enough pieces for the small group, but not for the large one.
            let mut retired = Vec::new();
            for _ in 0..20 {
                retired.append(&mut slice(&mut right, 0));
            }
            drop(right);
            release(retired);
            let found = rt_weak_load(&raw mut slot);
            if found.is_null() {
                break;
            }
            rt_rc_dec(found);
            assert!(Instant::now() < end, "the group never dies");
        }
        rt_weak_destroy(&raw mut slot);
        rt_rc_dec(large);
        collect();
    }
}

/// A dead ring of `count` objects. All links share one probe, so that it goes
/// with the last link. The order of the links depends on their addresses.
#[cfg(not(miri))]
fn dead_ring_with_probe(count: usize, drops: &Arc<AtomicUsize>) -> Vec<Retired> {
    let mut right = scan();
    let root = ring_through_an_array(count);
    // SAFETY: The second field of each link is empty, and nobody else can
    // reach the ring before the search. The last element is the actor.
    unsafe {
        let resource = rt_alloc_obj(&PROBE);
        let payload = resource.cast::<u8>().add(OBJ_HEADER_SIZE);
        payload.cast::<Arc<AtomicUsize>>().write(Arc::clone(drops));
        rt_make_shared(resource);
        let items = root.add(1).cast::<Object>().read();
        let links = rt_array_data_ptr(items.cast()).cast::<Object>();
        for i in 0..count - 1 {
            rt_rc_inc(resource);
            (*links.add(i))
                .add(1)
                .cast::<Object>()
                .add(1)
                .write(resource);
        }
        rt_rc_dec(resource);
    }
    search_all(&mut right)
}

/// Runs this as the first task on a runtime with one worker, until the last
/// task has ended.
#[cfg(not(miri))]
pub(super) fn on_one_worker(work: impl FnOnce() + Send + 'static) {
    let runtime = crate::sched::Runtime::with_config(crate::sched::RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..Default::default()
    })
    .unwrap();
    let task = runtime.spawn(work).unwrap();
    let terminal = task.join_blocking();
    assert!(matches!(terminal, crate::sched::TaskTerminal::Completed));
    runtime.wait_idle();
}

// A task that waits for the only worker gets it after one slice.
#[cfg(not(miri))]
#[test]
fn other_tasks_run_while_a_dead_group_is_freed() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let drops = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&drops);
    on_one_worker(move || {
        let group = dead_ring_with_probe(5000, &seen);
        let count = group.len();
        assert!(count >= 5000);
        // Each slice has time for one piece.
        assert_eq!(release_with(group, 0, 0), count);
        let mut turns = 0;
        while seen.load(Ordering::SeqCst) == 0 {
            turns += 1;
            assert!(turns < 1_000_000, "the rest is never freed");
            yield_current_task();
        }
        assert!(turns > 50, "only {turns} turns for others");
    });
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

// The first task ends at once. The program still frees everything.
#[cfg(not(miri))]
#[test]
fn a_program_ends_after_its_dead_groups_are_freed() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let drops = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&drops);
    on_one_worker(move || {
        release_in_slices(dead_ring_with_probe(5000, &seen), 0);
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    });
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

// The caller of an explicit search expects that it finds what died before the
// call, also if an earlier search has not seen that.
#[test]
fn an_explicit_search_does_not_go_on_with_an_old_one() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // A thread inside a retain can end the search early.
    let found = (0..20).any(|_| {
        let mut right = scan();
        let old = slice(&mut right, 0);
        assert!(old.is_empty() && right.is_some(), "one piece is no search");
        ring_through_an_array(3);
        let retired = search_all(&mut right);
        drop(right);
        release(retired) >= 4
    });
    assert!(found, "a dead group stays after an explicit search");
}

// Tasks report references until the group is detached. That must not take as
// long as the limit on time says.
#[test]
fn an_announced_search_does_not_wait_until_it_is_paid_for() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    // Miri needs a tenth of a second for each slice.
    let limit = if cfg!(miri) { 120 } else { 10 };
    let end = Instant::now() + std::time::Duration::from_secs(limit);
    let mut right = scan();
    ring_through_an_array(if cfg!(miri) { 40 } else { 5000 });
    while !right.as_ref().is_some_and(|search| search.is_announced()) {
        let retired = slice(&mut right, 0);
        assert!(retired.is_empty() && Instant::now() < end);
    }
    drop(right);
    let paid_at = PAID_AT.swap(u64::MAX, Ordering::SeqCst);
    while WAITING.load(Ordering::Relaxed) == URGENT && Instant::now() < end {
        collect_sometimes();
    }
    assert_ne!(WAITING.load(Ordering::Relaxed), URGENT, "it waits");
    PAID_AT.store(paid_at, Ordering::SeqCst);
}

// The steps cover every phase of the search. The call empties a field, which
// frees all that the search has found so far.
#[test]
fn a_call_in_the_middle_of_a_search_frees_what_was_read() {
    let _search = scan();
    for steps in 0..STEPS {
        let root = ring_through_an_array(20);
        // SAFETY: The ring keeps the actor alive. This claim is returned.
        unsafe { rt_rc_inc(root) };
        let dead = search_with_a_change(root, steps, || {
            open(root);
            // SAFETY: This task has the turn. The array leaves the field once.
            unsafe {
                let field = root.add(1).cast::<Object>();
                let items = field.replace(core::ptr::null_mut());
                rt_rc_dec(items);
            }
            rt_actor_exit(root);
        });
        assert_eq!(dead, 0, "after {steps} pieces");
        // SAFETY: The last claim. The array and its elements are gone.
        unsafe { rt_rc_dec(root) };
    }
}

#[test]
fn an_actor_that_dies_in_the_middle_of_a_search_is_not_read() {
    let _search = scan();
    for steps in 0..STEPS {
        // SAFETY: Each fresh actor has one claim, and the first one moves the
        // claim on the second into its field.
        let (root, child) = unsafe {
            let [root, child] = [(); 2].map(|()| {
                let obj = rt_alloc_obj(&ACTOR);
                open(obj);
                rt_actor_exit(obj);
                obj
            });
            root.add(1).cast::<Object>().write(child);
            (root, child)
        };
        // SAFETY: The last claim on the root, which holds the child.
        let dead = search_with_a_change(root, steps, || unsafe { rt_rc_dec(root) });
        assert_eq!(dead, 0, "after {steps} pieces");
        assert!(!roots::contains(child));
    }
}

/// The object with the lock in front of this value.
///
/// # Safety
/// `payload` is the value of an object with the flag `IS_MUTEX`.
pub(super) unsafe fn mutex_of(payload: *mut u8) -> *mut RtMutex {
    // SAFETY: The caller has a value at this distance from its object.
    unsafe { payload.sub(MUTEX_VALUE_OFFSET).cast() }
}

static BOX: TypeDesc = TypeDesc {
    type_id: 0xAC10_0015,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::IS_MUTEX)
        .union(TypeFlags::SHAREABLE)
        .union(TypeFlags::CAN_CYCLE),
    size: MUTEX_VALUE_OFFSET + size_of::<Object>(),
    payload_offset: MUTEX_VALUE_OFFSET,
    destroy_fields: Some(free_box),
    visit_strong: Some(visit_value),
    ..ACTOR
};

extern "C" fn free_box(payload: *mut u8) {
    // SAFETY: The object owns its lock and its value and is destroyed once.
    unsafe {
        rt_mutex_destroy(mutex_of(payload));
        rt_rc_dec(payload.cast::<Object>().read());
    }
}

extern "C" fn visit_value(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: The payload is the value, a claim or null.
    cb(unsafe { payload.cast::<Object>().read() }, ctx);
}

/// An actor that owns a mutex with an array as its value. Returns both, and the
/// place of the value. The caller has the claim on the actor.
fn actor_with_a_mutex() -> (Object, *mut RtMutex, *mut Object) {
    // SAFETY: Each claim moves into the next owner, except for the ones that
    // the caller gets.
    unsafe {
        let actor = rt_alloc_obj(&ACTOR);
        open(actor);
        let boxed = crate::arc::alloc_obj_shared(&BOX);
        let lock = boxed.cast::<RtMutex>();
        rt_mutex_init(lock);
        let value = boxed.cast::<u8>().add(MUTEX_VALUE_OFFSET).cast::<Object>();
        value.write(array_of_links(20));
        actor.add(1).cast::<Object>().write(boxed);
        rt_actor_exit(actor);
        (actor, lock, value)
    }
}

// The owner of a mutex replaces the value, which frees what the search found
// through it.
#[test]
fn a_lock_in_the_middle_of_a_search_frees_what_was_read() {
    let _search = scan();
    for steps in 0..STEPS {
        let (actor, lock, value) = actor_with_a_mutex();
        // SAFETY: The test has the claim on the actor, which holds the box.
        // Only the owner of the lock uses the value.
        unsafe {
            let dead = search_with_a_change(actor, steps, || {
                crate::sync::run_in_fresh_task(|_| {
                    assert_eq!(rt_mutex_lock(lock, core::ptr::null(), 0), 0);
                    let old = value.replace(core::ptr::null_mut());
                    rt_rc_dec(old);
                    rt_mutex_unlock(lock);
                });
            });
            assert_eq!(dead, 0, "after {steps} pieces");
            rt_rc_dec(actor);
        }
    }
}

// Everything that takes a note away, against searches in very short pieces.
// The sanitizers and Miri see a read of something that is freed.
#[test]
fn searches_run_next_to_calls_locks_deaths_and_weak_references() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    const TASKS: usize = 3;
    let rounds = if cfg!(miri) { 6 } else { 2_000 };
    let done = AtomicUsize::new(0);
    // SAFETY: Each thread owns the claims that it returns. A field changes
    // only during a turn, and a value only under its lock.
    unsafe {
        let called = {
            // No search may free the ring before this thread has a claim.
            let _search = scan();
            OwnedHandle::retain(ring_through_an_array(3)).unwrap()
        };
        let seen = called.clone();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let called = called;
                let field = called.as_ptr().add(1).cast::<Object>();
                for round in 0..rounds {
                    open(called.as_ptr());
                    let next = if round % 2 == 0 {
                        array_of_links(3)
                    } else {
                        rt_rc_inc(called.as_ptr());
                        called.as_ptr()
                    };
                    let old = field.replace(next);
                    rt_actor_exit(called.as_ptr());
                    rt_rc_dec(old);
                }
                // Break the ring, so that nothing stays.
                open(called.as_ptr());
                let old = field.replace(core::ptr::null_mut());
                rt_actor_exit(called.as_ptr());
                rt_rc_dec(old);
                drop(called);
                done.fetch_add(1, Ordering::Relaxed);
            });
            scope.spawn(|| {
                let seen = seen;
                let mut weak = core::ptr::null_mut();
                for _ in 0..rounds {
                    // This actor dies at once, with all that it leads to.
                    let short = rt_alloc_obj(&ACTOR);
                    open(short);
                    short.add(1).cast::<Object>().write(array_of_links(2));
                    rt_actor_exit(short);
                    rt_weak_store(&raw mut weak, short);
                    rt_rc_dec(short);
                    assert!(rt_weak_load(&raw mut weak).is_null());
                    rt_weak_store(&raw mut weak, seen.as_ptr());
                    let found = rt_weak_load(&raw mut weak);
                    assert_eq!(found, seen.as_ptr());
                    rt_rc_dec(found);
                }
                rt_weak_destroy(&raw mut weak);
                drop(seen);
                done.fetch_add(1, Ordering::Relaxed);
            });
            scope.spawn(|| {
                let (actor, lock, value) = actor_with_a_mutex();
                crate::sync::run_in_fresh_task(|_| {
                    for _ in 0..rounds {
                        assert_eq!(rt_mutex_lock(lock, core::ptr::null(), 0), 0);
                        rt_rc_dec(value.replace(array_of_links(2)));
                        rt_mutex_unlock(lock);
                    }
                });
                rt_rc_dec(actor);
                done.fetch_add(1, Ordering::Relaxed);
            });
            while done.load(Ordering::Relaxed) < TASKS {
                collect();
                std::thread::yield_now();
            }
        });
    }
}
