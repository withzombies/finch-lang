//! Trial deletion for groups of idle actors, including intermediate class,
//! collection and closure objects. The caller stack itself keeps an actor
//! alive while queued, running, suspended or returning a reply.
//!
//! 1. Upgrade non-owning observations to temporary pins. Active actors and
//!    locked mutexes are boundaries. Only an idle actor's stable, private
//!    graph may be visited. A free mutex stays paused until retirement, so
//!    that no task can replace its value and free what the scan has found.
//! 2. Count *physical* strong edges, once per allocation, including repeated
//!    fields. Any residual client claim keeps all its descendants alive.
//! 3. Validate counts with new retains and weak upgrades excluded. Releases
//!    need no validation lock. Invalidate every retired weak link and reserve
//!    one teardown claim per dead object before unlocking.
//! 4. Outside the collector, tear down fields (including weak slots) and run
//!    outgoing ARC releases. The teardown claims prevent recursive destruction
//!    inside the group, in any order. No user hook runs under a collector lock.

pub(crate) mod graph;

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use finch_abi::{MAX_STRONG_COUNT, ObjHeader};

use super::cycles::collect_child_edge;
use super::header::rt_rc_dec;
use super::retire::{Retired, release_group, retire};
use super::weak::{has_actor_observations, pin_observed_actors};
use crate::sync::mutex::{self, Pause};

/// One part of the gate that a retain passes. It holds the number of retains
/// inside, or `VALIDATING` while a search compares counts.
///
/// Tasks on different cores use different parts. One number for all of them
/// made every retain of a shared object wait for the other cores.
#[repr(align(128))]
pub(crate) struct Part(AtomicUsize);

/// Room for the largest machine we expect. Unused parts take no memory.
const MAX_PARTS: usize = if cfg!(kani) { 2 } else { 512 };

// Keep the two admission gates in one collector. Besides making their
// different roles explicit, this keeps the retain word in its own
// allocation in Kani 0.68. On macOS an isolated zero-valued atomic was
// reused as RawVec's immutable zero-capacity constant in the CBMC model.
struct Collector {
    scan: Mutex<()>,
    // The number of threads that have a part.
    entrants: AtomicUsize,
    parts: [Part; MAX_PARTS],
}

static COLLECTOR: Collector = Collector {
    scan: Mutex::new(()),
    entrants: AtomicUsize::new(0),
    parts: [const { Part(AtomicUsize::new(0)) }; MAX_PARTS],
};

/// Two parts for each core, rounded up to a power of two. The second leaves
/// room for threads besides the workers.
pub(crate) fn parts_for(cores: usize) -> usize {
    cores
        .saturating_mul(2)
        .checked_next_power_of_two()
        .map_or(MAX_PARTS, |parts| parts.clamp(1, MAX_PARTS))
}

/// The parts in use. Their number is decided once, so a search closes every
/// part that a retain can enter.
pub(crate) fn parts() -> &'static [Part] {
    static COUNT: OnceLock<usize> = OnceLock::new();
    let count = if cfg!(kani) {
        MAX_PARTS
    } else {
        *COUNT.get_or_init(|| {
            parts_for(std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
        })
    };
    COLLECTOR.parts.get(..count).unwrap_or(&COLLECTOR.parts)
}

/// The part of this thread. Two threads may have the same one, which costs
/// time and not safety.
fn own_part() -> &'static Part {
    // The number of the part, or one that does not exist before the first
    // retain. Kani would take a zero here for RawVec's constant as well.
    thread_local! {
        static OWN: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    OWN.with(|own| {
        COLLECTOR.parts.get(own.get()).unwrap_or_else(|| {
            let entrant = COLLECTOR.entrants.fetch_add(1, Ordering::Relaxed);
            own.set(entrant % parts().len());
            &COLLECTOR.parts[own.get()]
        })
    })
}

// A search closes all parts before it compares counts. If a retain is inside
// one, it tries that part again a few times and then defers the scan. Only the
// final count recheck and retirement take the exclusive state, never graph
// tracing or field teardown. Dropping a handle never acquires this gate.
const VALIDATING: usize = usize::MAX;
const TRIES: usize = if cfg!(kani) { 1 } else { 200 };

/// A retain that is going on. It leaves the part that it entered, also if the
/// thread has another one by then.
pub(crate) struct RetainGuard(&'static Part);

pub(crate) fn retain_guard() -> RetainGuard {
    own_part().enter()
}

impl Part {
    pub(crate) fn enter(&'static self) -> RetainGuard {
        loop {
            let retains = self.0.load(Ordering::Relaxed);
            if retains < VALIDATING - 1
                && self
                    .0
                    .compare_exchange_weak(
                        retains,
                        retains + 1,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                return RetainGuard(self);
            }
            core::hint::spin_loop();
        }
    }

    fn close(&self) -> bool {
        for _ in 0..TRIES {
            if self
                .0
                .compare_exchange(0, VALIDATING, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
            // Kani has no model of the pause, and tries only once.
            if !cfg!(kani) {
                core::hint::spin_loop();
            }
        }
        false
    }
}

impl Drop for RetainGuard {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::Release);
    }
}

/// While this exists and `begin` has returned it, no retain is going on.
pub(crate) struct Validation {
    closed: usize,
}

impl Validation {
    fn begin() -> Option<Self> {
        // Dropping this opens the closed parts again, also after giving up.
        let mut gate = Self { closed: 0 };
        for part in parts() {
            if !part.close() {
                return None;
            }
            gate.closed += 1;
        }
        Some(gate)
    }
}

impl Drop for Validation {
    fn drop(&mut self) {
        for part in parts().iter().take(self.closed) {
            part.0.store(0, Ordering::Release);
        }
    }
}

type Object = *mut ObjHeader;

/// A temporary root pin is internal to this collection. A mismatch in either
/// direction leaves the node live. Never overflow when reserving teardown.
#[cfg_attr(kani, kani::ensures(|yes: &bool| *yes == crate::kani_proofs::actor_edges::balanced(word, incoming, pinned)))]
pub(crate) fn exclusively_internal(word: isize, incoming: usize, pinned: bool) -> bool {
    word != 0
        && incoming < MAX_STRONG_COUNT
        && word.unsigned_abs() == incoming + usize::from(pinned)
}

/// Visit only stable edges. Opaque handles and objects with user Drop hooks
/// remain ordinary outgoing ARC claims. An active turn never exposes fields.
///
/// # Safety
/// `obj` is pinned directly or through a chain of stable strong fields. No
/// task may change a strong field that this scan reads until it ends. Each
/// kind of object has its own guarantor:
///
/// - `stable` answers for an actor and a mutex. It refuses one that is in use
///   and holds off the next turn or the next owner. [`collect`] passes
///   [`Paused::stable`] under `with_idle_actors`, which does both.
/// - The type checker answers for an object that several tasks can share. It
///   accepts only a class with fixed fields and a closure that writes no
///   capture (E0421, E0422). A shared buffer is copied before it changes.
/// - Only the actor or mutex that leads here can reach any other object. While
///   that one is held, no task runs that could write a field.
///
/// A new kind of object whose fields change while tasks share it needs a flag
/// here and an answer from `stable`. A pin keeps an object alive, but does not
/// keep its fields the same.
// SAFETY: The pins keep every visited object alive. The guarantors above keep
// the fields unchanged. `proof_mutex_pause` checks `Paused`, and this proof
// checks that the scan asks `stable` before it reads.
// KANI: proof_actor_edges_alias_accounting
#[cfg_attr(kani, kani::requires(!obj.is_null() && crate::kani_proofs::arc::live_or_empty(obj)))]
pub(crate) unsafe fn visit_edges(
    obj: Object,
    stable: &dyn Fn(Object) -> bool,
) -> Option<Vec<Object>> {
    // SAFETY: The caller pins the header and its static descriptor.
    // KANI: proof_actor_edges_alias_accounting
    let (hdr, desc) = unsafe { (&*obj, (*obj).desc()) };
    let visit = desc.visit_strong?;
    let guarded = desc.flags.is_actor() || desc.flags.is_mutex();
    if desc.drop_hook.is_some() || hdr.is_buffered() || (guarded && !stable(obj)) {
        return None;
    }
    // SAFETY: The descriptor's offset is within the pinned live allocation.
    // KANI: proof_actor_edges_alias_accounting
    let payload = unsafe { obj.cast::<u8>().add(desc.payload_offset) };
    let mut edges = Vec::new();
    visit(payload, collect_child_edge, (&raw mut edges).cast());
    Some(edges)
}

/// Concurrent retains may have invalidated the optimistic snapshot. Only a
/// complete, current match may keep the gate closed through retirement.
///
/// # Safety
/// Each candidate is pinned through a stable edge or an owned registry pin
/// until the returned validation guard is dropped.
// SAFETY: Caller retains the pins and excludes admission throughout the check.
// KANI: proof_actor_edges_recheck
pub(crate) unsafe fn validate_candidates(
    candidates: impl IntoIterator<Item = (Object, usize, bool)>,
) -> Option<Validation> {
    let gate = Validation::begin()?;
    for (obj, incoming, pinned) in candidates {
        // SAFETY: Each input remains live for the duration of validation.
        // KANI: proof_actor_edges_recheck
        let count = unsafe { (*obj).count.load(Ordering::Acquire) };
        if !exclusively_internal(count, incoming, pinned) {
            return None;
        }
    }
    Some(gate)
}

/// # Safety
/// Every member of pins has a distinct live, owned strong reference. `stable`
/// satisfies [`visit_edges`] until this returns, not only during one visit. It
/// reports an idle actor under the same registry lock used by turn admission,
/// and a free mutex under the lock that decides its next owner.
// SAFETY: collect holds pins and the turn registry until all retirements commit.
// KANI: proof_actor_edges_identify
pub(crate) unsafe fn identify(
    pins: &mut Vec<Object>,
    stable: &dyn Fn(Object) -> bool,
) -> Vec<Retired> {
    // SAFETY: Every object is a pinned root or is held through a chain
    // of stable strong fields. Nothing in use is ever traversed.
    // KANI: proof_actor_edges_identify
    let visit = |obj| unsafe { visit_edges(obj, stable) };
    // SAFETY: The same pins protect every object through the entire scan.
    // KANI: proof_actor_edges_identify
    let read = |obj: Object| unsafe { (*obj).count.load(Ordering::Acquire) };
    let graph = graph::isolated(pins, visit, read);
    if graph.is_empty() {
        return Vec::new();
    }
    let candidates = graph
        .iter()
        .map(|(&obj, node)| (obj, node.incoming, node.pinned));
    // SAFETY: Root pins and stable outgoing edges outlive the validation.
    // KANI: proof_actor_edges_identify
    let Some(_validation) = (unsafe { validate_candidates(candidates) }) else {
        return Vec::new();
    };
    pins.retain(|ptr| !graph.contains_key(ptr));
    let mut retired = Vec::new();
    for (obj, node) in graph {
        // SAFETY: No external edge, admission or upgrade can reach this
        // group. Existing collector pins become the teardown claims.
        // KANI: proof_actor_edges_identify
        retired.push(unsafe { retire(obj, node.incoming, node.edges) });
    }
    retired
}

/// The mutexes that a scan has read. Each one is found through its owner, so
/// an owner that is a mutex comes first. Resume in reverse order. A mutex is
/// then still owned while it resumes, because the value that leads to it
/// cannot be replaced yet.
#[derive(Default)]
pub(crate) struct Paused(RefCell<Vec<Pause<'static>>>);

impl Paused {
    pub(crate) fn stable(&self, obj: Object, idle: &dyn Fn(usize) -> bool) -> bool {
        // SAFETY: The scan only asks about an object that it keeps alive.
        // KANI: proof_mutex_pause
        let desc = unsafe { (*obj).desc() };
        if !desc.flags.is_mutex() {
            return idle(obj.addr());
        }
        // SAFETY: As above, until this pause is dropped. The payload of a
        // mutex box starts with the address of its lock.
        // KANI: proof_mutex_pause
        let pause = unsafe { mutex::pause_box(obj.cast::<u8>().add(desc.payload_offset).cast()) };
        let free = pause.is_some();
        self.0.borrow_mut().extend(pause);
        free
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        let paused = self.0.get_mut();
        while paused.pop().is_some() {}
    }
}

// Take the global collector gate only for observation and detachment. The
// caller tears down fields and releases pins after this scope has ended.
fn try_observe<T>(inspect: impl FnOnce() -> T) -> Option<T> {
    if !has_actor_observations() {
        return None;
    }
    let _collector = COLLECTOR.scan.try_lock().ok()?;
    Some(inspect())
}

/// The automatic searches may use one hundredth of the running time.
const SHARE: u64 = 100;

/// Up to ten milliseconds of searching may run ahead of that share. A small
/// program then frees its actors as soon as it loses them, even if the system
/// pauses the thread during a search.
const AHEAD_NS: u64 = 10_000_000 * SHARE;

/// When the searches so far are paid for, in nanoseconds since [`now_ns`]
/// first ran.
static PAID_AT: AtomicU64 = AtomicU64::new(0);

/// Whether an automatic search may start.
pub(crate) fn may_search(paid_at: u64, now: u64) -> bool {
    paid_at <= now.saturating_add(AHEAD_NS)
}

/// When a search that ended at `now` and took `cost` is paid for.
pub(crate) fn paid_after(paid_at: u64, now: u64, cost: u64) -> u64 {
    paid_at.max(now).saturating_add(cost.saturating_mul(SHARE))
}

fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The search at an ordinary safe point, such as a yield, the end of a task or
/// the transfer of a value to another one. It reads everything that idle actors can reach and pauses their free
/// mutexes meanwhile. Programs reach such points all the time, so its cost
/// must not depend on how often they do.
pub(crate) fn collect_sometimes() -> usize {
    if !has_actor_observations() {
        return 0;
    }
    let start = now_ns();
    if !may_search(PAID_AT.load(Ordering::Relaxed), start) {
        return 0;
    }
    let reclaimed = collect();
    let now = now_ns();
    let _ = PAID_AT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |paid_at| {
        Some(paid_after(paid_at, now, now.saturating_sub(start)))
    });
    reclaimed
}

/// Search now. Concurrent collectors never wait for one another.
pub(crate) fn collect() -> usize {
    let Some((pins, retired)) = try_observe(|| {
        let mut pins = pin_observed_actors();
        let retired = crate::sync::actor::with_idle_actors(|idle| {
            let paused = Paused::default();
            // SAFETY: Each pin is a live owned claim. The registry and the
            // paused mutexes keep every visited graph unchanged until it has
            // been validated and detached.
            // KANI: proof_actor_edges_pin_return
            unsafe { identify(&mut pins, &|obj| paused.stable(obj, idle)) }
        });
        (pins, retired)
    }) else {
        return 0;
    };
    let reclaimed = retired.len();
    // SAFETY: No thread can use a retired object. User code runs only after
    // all collector state and turn registry locks have been released.
    // KANI: proof_actor_edges_pin_return
    unsafe { release_group(retired) };
    for obj in pins {
        // SAFETY: Each surviving root still has one unconsumed temporary pin.
        // KANI: proof_actor_edges_pin_return
        unsafe { rt_rc_dec(obj) };
    }
    reclaimed
}

#[cfg(test)]
mod tests {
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
}
