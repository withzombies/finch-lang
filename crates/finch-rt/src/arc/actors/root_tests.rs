//! The table of roots, and groups that hang together through mutexes.
#![cfg(test)]

use super::roots::limit_after;
use super::tests::{ACTOR, ACTOR_TESTS, PROBE, array_of_links, becomes_true, mutex_of, open};
use super::*;
use crate::arc::{rt_alloc_obj, rt_make_shared, rt_rc_dec, rt_rc_inc};
use crate::sync::mutex::{rt_mutex_destroy, rt_mutex_init, rt_mutex_lock, rt_mutex_unlock};
use crate::sync::{rt_actor_exit, run_in_fresh_task};
use finch_abi::{MUTEX_VALUE_OFFSET, OBJ_HEADER_SIZE, TypeDesc, TypeFlags, VisitCallbackFn};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

const FIELDS: usize = 6;
#[cfg(not(miri))]
const FEW_ROOTS: isize = 2048;
type Fields = [Object; FIELDS];

/// An actor with six fields.
static HOUSE: TypeDesc = TypeDesc {
    type_id: 0xAC10_0020,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    destroy_fields: Some(release_fields),
    visit_strong: Some(visit_fields),
    ..ACTOR
};

/// A mutex with six objects as its value.
static VAULT: TypeDesc = TypeDesc {
    type_id: 0xAC10_0021,
    size: MUTEX_VALUE_OFFSET + size_of::<Fields>(),
    payload_offset: MUTEX_VALUE_OFFSET,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::IS_MUTEX)
        .union(TypeFlags::SHAREABLE)
        .union(TypeFlags::CAN_CYCLE),
    destroy_fields: Some(release_vault),
    visit_strong: Some(visit_fields),
    ..ACTOR
};

extern "C" fn visit_fields(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: These descriptors have six initialized strong fields.
    let fields = unsafe { payload.cast::<Fields>().read() };
    for child in fields.into_iter().filter(|child| !child.is_null()) {
        cb(child, ctx);
    }
}

extern "C" fn release_fields(payload: *mut u8) {
    // SAFETY: The claims belong to the object being destroyed.
    unsafe {
        for child in payload.cast::<Fields>().read() {
            rt_rc_dec(child);
        }
    }
}

extern "C" fn release_vault(payload: *mut u8) {
    // SAFETY: The object owns its lock and its value and is destroyed once.
    unsafe { rt_mutex_destroy(mutex_of(payload)) };
    release_fields(payload);
}

fn fields(obj: Object) -> *mut Fields {
    // SAFETY: Every object of this file has its fields at this distance.
    unsafe { obj.cast::<u8>().add((*obj).desc().payload_offset).cast() }
}

/// A shared object with empty fields. The caller has the claim.
fn new(desc: &'static TypeDesc) -> Object {
    // SAFETY: The descriptor fits its fields. The lock is initialized once,
    // before anybody else can reach it.
    unsafe {
        let obj = rt_alloc_obj(desc);
        if desc.flags.is_mutex() {
            rt_mutex_init(obj.cast());
            rt_make_shared(obj);
        }
        obj
    }
}

fn retain(obj: Object) {
    // SAFETY: The test has a claim, or one inside of a group remains.
    unsafe { rt_rc_inc(obj) };
}

fn release(obj: Object) {
    // SAFETY: The caller gives up one claim of its own.
    unsafe { rt_rc_dec(obj) };
}

/// Begins a turn, or takes the lock.
fn enter(obj: Object) {
    // SAFETY: The caller has a claim on this object.
    unsafe {
        if (*obj).desc().flags.is_actor() {
            open(obj);
        } else {
            assert_eq!(rt_mutex_lock(obj.cast(), core::ptr::null(), 0), 0);
        }
    }
}

fn exit(obj: Object) {
    // SAFETY: As above, and this task has the turn or the lock.
    unsafe {
        if (*obj).desc().flags.is_actor() {
            rt_actor_exit(obj);
        } else {
            rt_mutex_unlock(obj.cast());
        }
    }
}

/// Puts `value` in the first field and returns the old one.
fn replace(obj: Object, value: Object) -> Object {
    run_in_fresh_task(|_| {
        enter(obj);
        // SAFETY: This task has the fields for itself.
        let old = unsafe { core::mem::replace(&mut (*fields(obj))[0], value) };
        exit(obj);
        old
    })
}

fn free(retired: Vec<Retired>) -> usize {
    super::release(retired)
}

/// A search from these objects alone. The caller holds the right to search.
fn dead_among(roots: &[Object]) -> usize {
    loop {
        let mut search = Search::begin(|| roots.to_vec());
        let mut refusals = 0;
        while search.step() {
            if search.is_refused() {
                refusals += 1;
                std::thread::yield_now();
            }
        }
        let retired = search.finish();
        // Threads of other tests can be inside a retain each time.
        if refusals < 10 {
            return free(retired);
        }
    }
}

/// An object that counts its death in `drops`.
fn probe(drops: &Arc<AtomicUsize>) -> Object {
    // SAFETY: The fresh object has room for one Arc.
    unsafe {
        let obj = rt_alloc_obj(&PROBE);
        obj.add(1)
            .cast::<Arc<AtomicUsize>>()
            .write(Arc::clone(drops));
        rt_make_shared(obj);
        obj
    }
}

#[test]
fn a_mutex_is_a_root_from_its_publication_to_its_death() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    static FLAT: TypeDesc = TypeDesc {
        type_id: 0xAC10_0022,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::IS_MUTEX)
            .union(TypeFlags::SHAREABLE),
        ..VAULT
    };
    // SAFETY: Each fresh object gets its lock before anything else.
    unsafe {
        let [local, flat] = [&VAULT, &FLAT].map(|desc| {
            let obj = rt_alloc_obj(desc);
            rt_mutex_init(obj.cast());
            assert!(!roots::contains(obj), "no other task can reach it yet");
            obj
        });
        rt_make_shared(local);
        rt_make_shared(local);
        rt_make_shared(flat);
        assert!(roots::contains(local) && (*local).is_buffered());
        assert!(!roots::contains(flat), "its value refers to nothing");
        let left = roots::LEFT.get();
        release(flat);
        assert_eq!(roots::LEFT.get(), left);
        release(local);
        assert_eq!(roots::LEFT.get(), left + 1);
    }
}

#[test]
fn a_ring_through_mutexes_dies_with_its_last_reference() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    for kinds in [[&VAULT, &VAULT], [&VAULT, &HOUSE], [&HOUSE, &VAULT]] {
        let drops = Arc::new(AtomicUsize::new(0));
        let [a, b] = kinds.map(new);
        retain(b);
        replace(a, b);
        retain(a);
        replace(b, a);
        // SAFETY: Nobody else uses this field of the ring.
        unsafe { (*fields(a))[1] = probe(&drops) };
        assert_eq!(dead_among(&[a, b]), 0);
        release(b);
        assert_eq!(dead_among(&[a]), 0);
        // A task owns it, although it has given up its claim.
        run_in_fresh_task(|_| {
            enter(a);
            release(a);
            assert_eq!(dead_among(&[a, b]), 0);
            exit(a);
        });
        let left = roots::LEFT.get();
        // The probe has a hook, so the search leaves it to its last claim.
        assert_eq!(dead_among(&[a]), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(roots::LEFT.get(), left + 2);
    }
}

// Eight tasks make the first call of an actor at once, or share a mutex that is
// shared already. A search that lists the root in between must keep its note.
#[test]
fn a_root_that_many_add_at_once_keeps_its_note() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    let mut listed = 0;
    for round in 0..if cfg!(miri) { 4 } else { 400 } {
        let kind = [&HOUSE, &VAULT][round % 2];
        let obj = new(kind);
        let start = std::sync::Barrier::new(9);
        let address = std::sync::atomic::AtomicPtr::new(obj);
        let noted = std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let obj = address.load(Ordering::Relaxed);
                    // SAFETY: This function owns the object until they are done.
                    unsafe {
                        if kind.flags.is_actor() {
                            roots::enter(obj);
                        } else {
                            rt_make_shared(obj);
                        }
                    }
                });
            }
            start.wait();
            (0..)
                .map_while(roots::note_some)
                .fold(false, |found, part| found | part.contains(&obj))
        });
        listed += usize::from(noted);
        // SAFETY: The object is alive, and nobody else uses it any more.
        unsafe {
            assert_eq!(roots::leave(obj), Some(noted), "round {round}");
        }
        release(obj);
    }
    assert!(listed > 0);
}

/// Where a task puts what it took out of the first object.
#[derive(Clone, Copy, PartialEq, Debug)]
enum To {
    Local,
    /// A mutex that the search reads before the first object.
    Earlier,
    /// One that it reads after it.
    Later,
}

/// Moves `x` from `a` to another place after `steps` pieces of a search. No
/// count of `x` changes. Returns false if the search was over by then.
fn move_during_a_search(kind: &'static TypeDesc, to: To, gone: bool, steps: usize) -> bool {
    let what = format!(
        "{to:?}, gone {gone}, actor {}, {steps}",
        kind.flags.is_actor()
    );
    let drops = Arc::new(AtomicUsize::new(0));
    let [a, b, x] = [new(kind), new(&VAULT), new(&VAULT)];
    // SAFETY: Only this test can reach `x`.
    unsafe { (*fields(x))[1] = probe(&drops) };
    replace(a, x);
    // So many objects between both that one piece does not read them all.
    let between = array_of_links(if cfg!(miri) { 2 } else { 150 });
    let order = match to {
        To::Earlier => vec![b, between, a],
        To::Local | To::Later => vec![a, between, b],
    };
    let mut search = Search::begin(|| {
        roots::note_all();
        order
    });
    for _ in 0..steps {
        if !search.step() {
            break;
        }
    }
    let was_going_on = !search.is_over();
    assert_eq!(replace(a, core::ptr::null_mut()), x);
    if to != To::Local {
        replace(b, x);
    }
    if gone {
        release(a);
    }
    while search.step() {}
    let retired = search.finish();
    assert!(retired.is_empty(), "{what}");
    assert_eq!(drops.load(Ordering::SeqCst), 0, "{what}");
    // The task goes on to use it.
    let x = if to == To::Local {
        x
    } else {
        replace(b, core::ptr::null_mut())
    };
    assert!(replace(x, core::ptr::null_mut()).is_null());
    release(x);
    assert_eq!(drops.load(Ordering::SeqCst), 1, "{what}");
    if !gone {
        release(a);
    }
    release(b);
    release(between);
    was_going_on
}

// The search has read that `a` leads to `x`. Then `x` moves, and `a` may even
// be gone. Its count still fits what the search has read.
#[test]
fn a_reference_that_moves_during_a_search_keeps_its_object() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    for kind in [&VAULT, &HOUSE] {
        for to in [To::Local, To::Earlier, To::Later] {
            for gone in [false, true] {
                let mut steps = 0;
                while move_during_a_search(kind, to, gone, steps) {
                    steps += 1;
                }
                assert!(steps > 5, "the search has more phases than {steps}");
            }
        }
    }
}

/// A task has one claim, on `a`, and lends `x`, which it reaches through two
/// more fields. If the borrower `keeps` it, it takes a claim after so many
/// steps, and then the first claim goes. No field changes, so nobody reports.
fn lend_during_a_search(reverse: bool, keeps: bool, steps: usize) -> bool {
    let what = format!("reverse {reverse}, keeps {keeps}, {steps}");
    let drops = Arc::new(AtomicUsize::new(0));
    let [a, b, x] = [&HOUSE, &VAULT, &VAULT].map(new);
    // SAFETY: Only this test can reach `x`.
    unsafe { (*fields(x))[1] = probe(&drops) };
    replace(b, x);
    replace(a, b);
    retain(a);
    replace(x, a);
    let between = array_of_links(if cfg!(miri) { 2 } else { 150 });
    let mut order = vec![a, b, between, x];
    if reverse {
        order.reverse();
    }
    let mut search = Search::begin(|| {
        roots::note_all();
        order
    });
    for _ in 0..steps {
        if !search.step() {
            break;
        }
    }
    let was_going_on = !search.is_over();
    if keeps {
        retain(x);
        release(a);
    }
    while search.step() {}
    assert!(search.finish().is_empty(), "{what}");
    assert_eq!(dead_among(&[x]), 0, "{what}");
    assert_eq!(drops.load(Ordering::SeqCst), 0, "{what}");
    release(if keeps { x } else { a });
    assert_eq!(dead_among(&[x]), 3, "{what}");
    assert_eq!(drops.load(Ordering::SeqCst), 1, "{what}");
    release(between);
    was_going_on
}

// A lent object has no claim of its own. The claim further up does not explain
// itself by the edges of the group, and all below it stays.
#[test]
fn a_lent_object_lives_by_the_claim_further_up() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    for (reverse, keeps) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut steps = 0;
        while lend_during_a_search(reverse, keeps, steps) {
            steps += 1;
        }
        assert!(steps > 5, "the search has more phases than {steps}");
    }
}

// Three objects let a client preserve a cycle through a third party. The
// expected result is the transitive closure. It does not depend on counts, on
// the order of discovery or on how the search sets objects aside.
#[test]
fn a_search_agrees_with_reachability() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    for shape in 0u16..512 {
        // Miri takes a small selection.
        if cfg!(miri) && !matches!(shape, 0o124 | 0o533) {
            continue;
        }
        for case in 0u16..512 {
            if cfg!(miri) && !case.is_multiple_of(73) {
                continue;
            }
            run_in_fresh_task(|_| compare_with_reachability(shape, case));
        }
    }
}

fn compare_with_reachability(shape: u16, case: u16) {
    let (order, clients, busy) = (case & 7, (case >> 3) & 7, case >> 6);
    let label = format!("graph {shape:o}, order {order}, clients {clients:b}, busy {busy:b}");
    // Every mixture of mutexes and actors, and every order.
    let kinds = shape ^ (shape >> 5) ^ case;
    let all = [0, 1, 2];
    let ids = all.map(|i| {
        new(if kinds & (1 << i) == 0 {
            &VAULT
        } else {
            &HOUSE
        })
    });
    let drops = all.map(|_| Arc::new(AtomicUsize::new(0)));
    let is_gone = |i: usize| drops[i].load(Ordering::SeqCst) == 1;
    let mut reachable = clients | busy;
    // SAFETY: Only this test can reach these objects, and each field takes a
    // claim of its own.
    unsafe {
        for i in all {
            let links = &mut *fields(ids[i]);
            links[FIELDS - 1] = probe(&drops[i]);
            for j in all.into_iter().filter(|j| shape & (1 << (3 * i + j)) != 0) {
                retain(ids[j]);
                links[j] = ids[j];
                // Some edges are two fields with the same object.
                if j < 2 && (i + j) % 2 == 1 {
                    retain(ids[j]);
                    links[3 + j] = ids[j];
                }
            }
        }
    }
    for _ in all {
        for i in all.into_iter().filter(|i| shape >> (3 * i) & 7 != 0) {
            if reachable & (1 << i) != 0 {
                reachable |= shape >> (3 * i) & 7;
            }
        }
    }
    let chosen = |mask: u16| all.into_iter().filter(move |i| mask & (1 << i) != 0);
    chosen(busy).for_each(|i| enter(ids[i]));
    // A turn or a lock needs a claim of its task.
    chosen(!clients & !busy).for_each(|i| release(ids[i]));
    let mut left: Vec<_> = all.into_iter().filter(|&i| !is_gone(i)).collect();
    let steps = usize::from(order) % left.len().max(1);
    left.rotate_left(steps);
    if order > 2 {
        left.reverse();
    }
    dead_among(&left.iter().map(|&i| ids[i]).collect::<Vec<_>>());
    for i in all {
        assert_eq!(is_gone(i), reachable & (1 << i) == 0, "{i} in {label}");
    }
    // End the turns and give up the rest, so that nothing leaks.
    let held = busy;
    let mut busy: Vec<_> = chosen(busy).collect();
    while let Some(i) = busy.pop() {
        exit(ids[i]);
    }
    chosen(clients | held).for_each(|i| release(ids[i]));
    let left: Vec<_> = all.into_iter().filter(|&i| !is_gone(i)).collect();
    dead_among(&left.iter().map(|&i| ids[i]).collect::<Vec<_>>());
    assert!(all.into_iter().all(is_gone), "{label}");
}

#[test]
fn live_roots_that_grow_cost_one_search_for_each_doubling() {
    for objects in [1, 4, 20] {
        let (mut limit, mut searches, mut read) = (limit_after(0, 0), 0, 0);
        for live in 0..1_000_000 {
            if live > limit {
                searches += 1;
                read += live * objects;
                limit = limit_after(live, live * objects);
            }
        }
        assert!(searches <= 10, "{searches} searches");
        assert!(read <= 2 * 1_000_000 * objects, "{read} objects");
    }
}

// Eight servers that make a mutex for each request must not meet. The number of
// a mutex decides about its part, and a thread takes 1,024 numbers at a time.
#[test]
fn a_thread_keeps_its_part_of_the_table() {
    let parts = std::thread::scope(|scope| {
        let threads = [(); 8].map(|()| {
            scope.spawn(|| {
                let used = (0..if cfg!(miri) { 4 } else { 1000 }).map(|_| {
                    let obj = new(&VAULT);
                    let part = roots::part_number(obj);
                    release(obj);
                    part
                });
                used.collect::<std::collections::BTreeSet<_>>()
            })
        });
        threads.map(|thread| thread.join().unwrap())
    });
    assert!(parts.iter().all(|parts| parts.len() <= 2), "{parts:?}");
}

// Eight tasks pay at once while no search can run. None may go on before the
// steps for all payments up to its own are done.
#[test]
fn payments_at_the_same_time_add_up() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    let more: Vec<_> = (0..300).map(|_| new(&VAULT)).collect();
    let limit = roots::set_limit(roots::count_told() / 3);
    pace::forgive();
    let first = pace::add_payment();
    let price = pace::add_payment() - first;
    let paid = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                roots::owe();
                pay_for_roots();
                paid.fetch_add(1, Ordering::SeqCst);
            });
        }
        for steps in 1.. {
            let done = paid.load(Ordering::SeqCst);
            if done == 8 {
                assert!(steps > 9 * price, "{steps} steps, {price} for each");
                break;
            }
            pace::count_step();
            // Tests at the same time cannot search, so all steps are from here.
            assert!(steps as usize >= done * price as usize, "{done} paid");
            std::thread::yield_now();
        }
    });
    roots::set_limit(limit);
    more.into_iter().for_each(release);
}

/// Makes roots like a program does, and pays at once if one is due. Returns the
/// number of searches in the program and of slices on this thread.
#[cfg(not(miri))]
fn paid_for(mut root: impl FnMut()) -> (usize, usize) {
    let count = || [SEARCHES.load(Ordering::Relaxed), SLICES.get()];
    let before = count();
    for _ in 0..100_000 {
        root();
        pay_for_roots();
    }
    let after = count();
    (after[0] - before[0], after[1] - before[1])
}

#[cfg(not(miri))]
#[test]
fn a_program_with_many_live_mutexes_pays_only_while_they_grow() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    drop(scan());
    let mut live = Vec::new();
    let (searches, slices) = paid_for(|| live.push(new(&VAULT)));
    // 100,000 is less than six doublings of 2,048. A search that is going on
    // does not see what comes after it, so there may be one more for each.
    println!("{searches} searches in {slices} slices while 100,000 mutexes come");
    assert!((1..=12).contains(&searches), "{searches} searches");
    // As many again come and go, which adds nothing to those that are alive.
    let (_, slices) = paid_for(|| release(new(&VAULT)));
    println!("{slices} slices while 100,000 more come and go");
    assert_eq!(slices, 0);
    live.into_iter().for_each(release);
}

// The search leaves an object with a hook to its last claim, so it cannot say
// that it is dead. If such objects counted as alive, a program that makes
// garbage would raise its own limit.
#[cfg(not(miri))]
#[test]
fn what_dies_with_a_group_does_not_raise_the_limit() {
    const RINGS: usize = 64_000;
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    drop(scan());
    let drops = Arc::new(AtomicUsize::new(0));
    for _ in 0..RINGS {
        let obj = new(&VAULT);
        // SAFETY: Only this test can reach the object.
        unsafe { (*fields(obj))[1] = probe(&drops) };
        replace(obj, obj);
    }
    assert!(becomes_true(60, || {
        collect();
        drops.load(Ordering::SeqCst) == RINGS
    }));
    let limit = roots::set_limit(FEW_ROOTS);
    assert!(limit < 6000, "{limit} instead of about 2048");
}

// Both orders. The task that searches looks for others when it begins, and
// those that come later look for it.
#[test]
fn a_task_that_others_wait_for_ends_its_slice() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    for kind in [&VAULT, &HOUSE] {
        for before in [false, true] {
            let obj = new(kind);
            let address = std::sync::atomic::AtomicPtr::new(obj);
            let locked = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    assert!(becomes_true(10, || locked.load(Ordering::Acquire)));
                    let obj = address.load(Ordering::Relaxed);
                    run_in_fresh_task(|_| {
                        enter(obj);
                        exit(obj);
                    });
                });
                run_in_fresh_task(|task| {
                    enter(obj);
                    let waits = || somebody_waits_for(task);
                    assert!(!waits());
                    if before {
                        locked.store(true, Ordering::Release);
                        assert!(becomes_true(10, waits));
                        assert!(Turn::begin().is_hurried());
                        // The search is taken, and there are many roots. This
                        // task must not wait for it now.
                        let more: Vec<_> = (0..300).map(|_| new(&VAULT)).collect();
                        let limit = roots::set_limit(roots::count_told() * 2 / 3);
                        roots::owe();
                        pay_for_roots();
                        roots::set_limit(limit);
                        assert!(roots::take_debt(), "it pays later");
                        more.into_iter().for_each(release);
                    } else {
                        let turn = Turn::begin();
                        assert!(!turn.is_hurried(), "nobody waits yet");
                        locked.store(true, Ordering::Release);
                        assert!(becomes_true(10, || turn.is_hurried()));
                    }
                    exit(obj);
                });
            });
            release(obj);
        }
    }
}

// Eight tasks begin one after another. Each but the last has lost the word, so
// it must stop, because a task that waits for it could not tell it to.
#[test]
fn a_task_that_loses_the_word_ends_its_slice() {
    let _test = ACTOR_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let _search = scan();
    let mut turns: Vec<Turn> = Vec::new();
    for _ in 0..8 {
        turns.push(run_in_fresh_task(|_| Turn::begin()));
        let (last, others) = turns.split_last().unwrap();
        assert!(!last.is_hurried());
        assert!(others.iter().all(Turn::is_hurried));
        // Those who wait for the others leave the last one alone.
        others.iter().for_each(|turn| hurry(turn.0));
        assert!(!last.is_hurried());
    }
    let last = turns.pop().unwrap();
    drop(turns);
    assert!(
        !last.is_hurried(),
        "the end of another slice is not its end"
    );
    hurry(last.0);
    assert!(last.is_hurried());
}
