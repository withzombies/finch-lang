#![cfg(test)]

use super::*;
use crate::arc::rt_handle::OwnedHandle;
use crate::arc::{
    rt_alloc_obj, rt_make_shared, rt_rc_inc, rt_weak_destroy, rt_weak_load, rt_weak_store,
};
use crate::collections::array::{array_elem_ops_rc, array_new_cyclic, rt_array_push};
use crate::sync::{rt_actor_enter, rt_actor_exit};
use finch_abi::{OBJ_HEADER_SIZE, TypeDesc, TypeFlags, VisitCallbackFn};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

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
            assert!(identify(&mut pins, &|obj| paused.stable(obj, &|_| true)).is_empty());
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

#[test]
fn a_retain_in_any_part_defers_the_comparison() {
    // Another test may be retaining something, so opening can take a while.
    let closes = || {
        let end = Instant::now() + std::time::Duration::from_secs(10);
        while Instant::now() < end {
            if Validation::begin().is_some() {
                return true;
            }
            std::thread::yield_now();
        }
        false
    };
    for part in parts() {
        let retain = part.enter();
        assert!(Validation::begin().is_none());
        drop(retain);
    }
    assert!(closes());
    // All parts are open again, for every thread.
    for part in parts() {
        drop(part.enter());
    }
}

#[test]
fn no_retain_overlaps_a_comparison() {
    // Each thread changes its own number only inside the gate. During a
    // comparison all numbers must stand still and be even.
    let rounds = if cfg!(miri) { 20 } else { 20_000 };
    let numbers: [AtomicUsize; 4] = std::array::from_fn(|_| AtomicUsize::new(0));
    let mut compared = 0;
    std::thread::scope(|scope| {
        let running: Vec<_> = numbers
            .iter()
            .map(|number| {
                scope.spawn(move || {
                    for _ in 0..rounds {
                        let _retain = retain_guard();
                        number.fetch_add(1, Ordering::Relaxed);
                        number.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        while running.iter().any(|thread| !thread.is_finished()) {
            if let Some(_gate) = Validation::begin() {
                let read = || numbers.each_ref().map(|n| n.load(Ordering::Relaxed));
                let first = read();
                assert!(first.iter().all(|n| n % 2 == 0));
                std::hint::spin_loop();
                assert_eq!(first, read());
                compared += 1;
            }
            std::thread::yield_now();
        }
    });
    assert!(
        numbers
            .iter()
            .all(|n| n.load(Ordering::Relaxed) == 2 * rounds)
    );
    eprintln!("{compared} comparisons");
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
        let _collector = COLLECTOR.scan.lock().unwrap();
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
    use std::sync::mpsc::{Receiver, Sender, channel};

    static READER: TypeDesc = TypeDesc {
        type_id: 0xAC10_0014,
        visit_strong: Some(wait_for_the_other_thread),
        ..ACTOR
    };
    type Meeting = (Sender<()>, Receiver<()>);
    static MEETING: Mutex<Option<Meeting>> = Mutex::new(None);
    static FINISHED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn wait_for_the_other_thread(_: *mut u8, _: VisitCallbackFn, _: *mut u8) {
        let Some((begin, done)) = MEETING.lock().unwrap().take() else {
            return;
        };
        begin.send(()).unwrap();
        let finished = done.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
        FINISHED.store(usize::from(finished), Ordering::SeqCst);
    }

    let (begin, began) = channel();
    let (finish, done) = channel();
    *MEETING.lock().unwrap() = Some((begin, done));
    // SAFETY: The test keeps its claim until all searches have ended. The
    // fields are null and the visitor does not read them.
    unsafe {
        let actor = rt_alloc_obj(&READER);
        open(actor);
        rt_actor_exit(actor);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                began.recv().unwrap();
                other();
                let _ = finish.send(());
            });
            while MEETING.lock().unwrap().is_some() {
                collect();
            }
        });
        rt_rc_dec(actor);
    }
    FINISHED.load(Ordering::SeqCst) == 1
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
