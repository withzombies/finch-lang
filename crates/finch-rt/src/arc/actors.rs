//! Trial deletion for groups of idle actors, including intermediate class,
//! collection and closure objects. The caller stack itself keeps an actor
//! alive while queued, running, suspended or returning a reply.
//!
//! 1. Upgrade non-owning observations to temporary pins. Active actors are
//!    boundaries. Only an idle actor's stable, private graph may be visited.
//! 2. Count *physical* strong edges, once per allocation, including repeated
//!    fields. Any residual client claim keeps all its descendants alive.
//! 3. Validate counts with new retains and weak upgrades excluded. Releases
//!    need no validation lock. Invalidate every retired weak link and reserve
//!    one teardown claim per dead object before unlocking.
//! 4. Outside the collector, tear down fields (including weak slots) and run
//!    outgoing ARC releases. The teardown claims prevent recursive destruction
//!    inside the group, in any order. No user hook runs under a collector lock.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{MAX_STRONG_COUNT, ObjHeader};

use super::cycles::collect_child_edge;
use super::header::rt_rc_dec;
use super::retire::{Retired, release_group, retire};
use super::weak::{has_actor_observations, pin_observed_actors};

static COLLECTOR: Mutex<()> = Mutex::new(());
// A collector never waits for a concurrent retain. It defers the scan if
// there is any such operation in flight. Only the final count recheck and
// retirement take the exclusive state, never graph tracing or field teardown.
// Dropping a handle never acquires this gate.
const VALIDATING: usize = usize::MAX;
static RETAINS: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct RetainGuard;

pub(crate) fn retain_guard() -> RetainGuard {
    loop {
        let readers = RETAINS.load(Ordering::Relaxed);
        if readers < VALIDATING - 1
            && RETAINS
                .compare_exchange_weak(readers, readers + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return RetainGuard;
        }
        core::hint::spin_loop();
    }
}

impl Drop for RetainGuard {
    fn drop(&mut self) {
        RETAINS.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct Validation(());

impl Validation {
    fn begin() -> Option<Self> {
        RETAINS
            .compare_exchange(0, VALIDATING, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self(()))
    }
}

impl Drop for Validation {
    fn drop(&mut self) {
        RETAINS.store(0, Ordering::Release);
    }
}

type Object = *mut ObjHeader;

struct Node {
    edges: Vec<Object>,
    incoming: usize,
    live: bool,
}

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
/// obj is pinned directly or through an immutable chain of strong references.
/// Actor admissions are excluded for the duration of the visit.
// SAFETY: The root pin and turn registry protect visited allocations.
// KANI: proof_actor_edges_alias_accounting
#[cfg_attr(kani, kani::requires(!obj.is_null() && crate::kani_proofs::arc::live_or_empty(obj)))]
pub(crate) unsafe fn visit_edges(obj: Object, idle: &dyn Fn(usize) -> bool) -> Option<Vec<Object>> {
    // SAFETY: The caller pins the header and its static descriptor.
    // KANI: proof_actor_edges_alias_accounting
    let (hdr, desc) = unsafe { (&*obj, (*obj).desc()) };
    let visit = desc.visit_strong?;
    if desc.drop_hook.is_some() || hdr.is_buffered() || (desc.flags.is_actor() && !idle(obj.addr()))
    {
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
/// Every member of pins has a live, owned strong reference. The closure
/// reports idleness under the same registry lock used by turn admission.
// SAFETY: collect holds pins and the turn registry until all retirements commit.
// KANI: proof_actor_edges_alias_accounting
pub(crate) unsafe fn identify(
    pins: &mut Vec<Object>,
    idle: &dyn Fn(usize) -> bool,
) -> Vec<Retired> {
    let mut graph = HashMap::<Object, Node>::new();
    let mut seen = HashSet::new();
    let mut work = pins.clone();
    while let Some(obj) = work.pop() {
        if !seen.insert(obj) {
            continue;
        }
        // SAFETY: Pinned roots or stable outgoing edges of pinned idle actors.
        // KANI: proof_actor_edges_alias_accounting
        if let Some(edges) = unsafe { visit_edges(obj, idle) } {
            work.extend_from_slice(&edges);
            graph.insert(
                obj,
                Node {
                    edges,
                    incoming: 0,
                    live: false,
                },
            );
        }
    }
    if graph.is_empty() {
        return Vec::new();
    }

    let mut incoming = HashMap::<Object, usize>::new();
    for node in graph.values() {
        for &child in &node.edges {
            *incoming.entry(child).or_default() += 1;
        }
    }

    let pinned: HashSet<Object> = pins.iter().copied().collect();
    for (&obj, node) in &mut graph {
        node.incoming = incoming.get(&obj).copied().unwrap_or_default();
        // SAFETY: Every object is still held by the root or an immutable edge.
        // KANI: proof_actor_edges_alias_accounting
        let count = unsafe { (*obj).count.load(Ordering::Acquire) };
        if !exclusively_internal(count, node.incoming, pinned.contains(&obj)) {
            work.push(obj);
        }
    }
    // The optimistic scan may race with a client moving a claim. It only
    // chooses candidates. The definitive recheck below excludes retains.
    while let Some(obj) = work.pop() {
        if let Some(node) = graph.get_mut(&obj)
            && !node.live
        {
            node.live = true;
            work.extend_from_slice(&node.edges);
        }
    }

    graph.retain(|_, node| !node.live);
    if graph.is_empty() {
        return Vec::new();
    }
    let candidates = graph
        .iter()
        .map(|(&obj, node)| (obj, node.incoming, pinned.contains(&obj)));
    // SAFETY: Root pins and stable outgoing edges outlive the validation.
    // KANI: proof_actor_edges_recheck
    let Some(_validation) = (unsafe { validate_candidates(candidates) }) else {
        return Vec::new();
    };
    pins.retain(|ptr| !graph.contains_key(ptr));
    let mut retired = Vec::new();
    for (obj, node) in graph {
        // SAFETY: No external edge, admission or upgrade can reach this
        // group. Existing collector pins become the teardown claims.
        // KANI: proof_actor_edges_recheck
        retired.push(unsafe { retire(obj, node.incoming, node.edges) });
    }
    retired
}

// Take the global collector gate only for observation and detachment. The
// caller tears down fields and releases pins after this scope has ended.
fn try_observe<T>(inspect: impl FnOnce() -> T) -> Option<T> {
    if !has_actor_observations() {
        return None;
    }
    let _collector = COLLECTOR.try_lock().ok()?;
    Some(inspect())
}

/// Opportunistic safe point. Concurrent collectors never wait for one another.
pub(crate) fn collect() -> usize {
    let Some((pins, retired)) = try_observe(|| {
        let mut pins = pin_observed_actors();
        let retired = crate::sync::actor::with_idle_actors(|idle| {
            // SAFETY: Each pin is a live owned claim. The registry blocks
            // admission until idle graphs have been validated and detached.
            // KANI: proof_actor_edges_pin_return
            unsafe { identify(&mut pins, idle) }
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
            let _collector = COLLECTOR.lock().unwrap();
            open(actor);
            rt_actor_exit(actor);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            rt_rc_dec(actor);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }
}
