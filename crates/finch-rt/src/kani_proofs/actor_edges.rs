//! Check self edges and aliases in the real visitor. Check a single pinned
//! actor with empty fields through discovery and retirement. Kani bounds the
//! graph to that single candidate and uses a checked weak registry.
//! Native and Miri run the visitor and teardown together on real cycles.
use crate::arc::actors::exclusively_internal;
#[cfg(not(kani))]
use crate::arc::alloc_obj_shared;
use core::{ptr, sync::atomic::Ordering};
use finch_abi::{
    MAX_STRONG_COUNT, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn,
};

type Object = *mut ObjHeader;
#[repr(C)]
#[derive(Clone, Copy)]
struct Fields {
    idle: bool,
    slots: [Object; 2],
}
static ACTOR: TypeDesc = TypeDesc {
    type_id: 0x656467655fa70001,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    align: align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE
        .union(TypeFlags::IS_ACTOR)
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: Some(visit),
    promote_children: None,
};

static MUTEX: TypeDesc = TypeDesc {
    type_id: 0x656467655fa70002,
    flags: TypeFlags::SHAREABLE
        .union(TypeFlags::IS_MUTEX)
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    ..ACTOR
};

extern "C" fn visit(payload: *mut u8, emit: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: The descriptor owns exactly two initialized pointer slots.
    let Fields { idle, slots } = unsafe { payload.cast::<Fields>().read() };
    assert!(idle, "do not visit fields during a turn");
    emit(slots[0], ctx);
    emit(slots[1], ctx);
}

pub(crate) fn balanced(word: isize, incoming: usize, pinned: bool) -> bool {
    let clients = word.unsigned_abs().checked_sub(usize::from(pinned));
    word != 0 && incoming < MAX_STRONG_COUNT && clients == Some(incoming)
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::arc::actors::exclusively_internal)
)]
pub(super) fn proof_actor_edges_count_contract() {
    #[cfg(kani)]
    {
        let word = kani::any::<isize>();
        let incoming = kani::any::<usize>();
        let pinned = kani::any::<bool>();
        let eligible = exclusively_internal(word, incoming, pinned);
        kani::cover!(
            eligible && pinned && incoming == 2 && word == -3,
            "duplicate self edges"
        );
        kani::cover!(
            !eligible && pinned && incoming == 1 && word == -3,
            "one external client"
        );
        kani::cover!(
            !eligible && incoming == usize::MAX,
            "incoming count overflow"
        );
    }
    #[cfg(not(kani))]
    for (count, incoming, pinned) in [(-3, 2, true), (-3, 1, true), (1, usize::MAX, false)] {
        assert_eq!(
            exclusively_internal(count, incoming, pinned),
            balanced(count, incoming, pinned)
        );
    }
}

#[repr(C)]
struct Slot {
    header: ObjHeader,
    fields: Fields,
}

impl Slot {
    fn new(idle: bool) -> Self {
        assert!(
            ACTOR.size == size_of::<Self>()
                && core::mem::offset_of!(Self, fields) == ACTOR.payload_offset
        );
        Self {
            header: ObjHeader::new_shared(&ACTOR),
            fields: Fields {
                idle,
                slots: [ptr::null_mut(); 2],
            },
        }
    }

    fn pin(&mut self, repeat: bool, client: bool) -> Object {
        let count = 2 + isize::from(repeat) + isize::from(client) + isize::from(!self.fields.idle);
        self.header.count.store(-count, Ordering::Release);
        let slot = ptr::from_mut(self);
        let obj = slot.cast::<ObjHeader>();
        // SAFETY: This stack slot remains live and exclusive throughout setup.
        // Initialize self edges through the same pointer the visitor receives.
        unsafe {
            (*slot).fields.slots = [obj, if repeat { obj } else { ptr::null_mut() }];
        }
        obj
    }
}

// Replay the exact stack-backed visitor under native tests and Miri too.
fn inspect(idle: bool, repeat: bool, mutex: bool) {
    let mut actor = Slot::new(idle);
    if mutex {
        actor.header = ObjHeader::new_shared(&MUTEX);
    }
    let obj = actor.pin(repeat, false);
    // SAFETY: The descriptor describes Slot exactly. The owned pin
    // and private fields outlive this synchronous inspection.
    let edges = unsafe { crate::arc::actors::visit_edges(obj, &|_| idle) };
    assert!(edges.is_some() == idle, "busy turns hide their fields");
    if let Some(edges) = edges {
        assert!(
            edges.len() == 1 + usize::from(repeat),
            "count physical strong fields"
        );
        assert!(edges[0] == obj && (!repeat || edges[1] == obj));
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_actor_edges_alias_accounting() {
    #[cfg(kani)]
    {
        let idle = kani::any::<bool>();
        let repeat = kani::any::<bool>();
        let mutex = kani::any::<bool>();
        inspect(idle, repeat, mutex);
        kani::cover!(!idle && mutex, "opaque locked mutex");
        kani::cover!(idle && repeat, "two self fields");
        kani::cover!(idle && !repeat, "one nullable field");
        kani::cover!(!idle, "opaque busy actor");
    }
    #[cfg(not(kani))]
    for idle in [true, false] {
        for repeat in [true, false] {
            inspect(idle, repeat, false);
            inspect(idle, repeat, true);
            for client in [true, false] {
                run(idle, client, repeat);
            }
        }
    }
}

/// The search must be the only one that announces itself. Kani runs a single
/// thread.
fn exclusive() -> impl Drop {
    #[cfg(not(kani))]
    return crate::arc::actors::gate::scan();
    #[cfg(kani)]
    {
        struct Alone;
        impl Drop for Alone {
            fn drop(&mut self) {}
        }
        Alone
    }
}

// Return which of two candidates are dead, or nothing if the search gave up.
fn confirm_pair(retained: bool, ongoing: Option<usize>) -> Option<[bool; 2]> {
    use crate::arc::actors::{confirm, gate, graph::Graph, graph::Node};
    let _search = exclusive();
    let mut first = Slot::new(true);
    let mut second = Slot::new(true);
    let a = first.pin(false, false);
    let b = second.pin(true, false);
    // A retain may complete between the snapshot and the comparison.
    if retained {
        // SAFETY: Retain through the still-live pin without reborrowing the slot.
        unsafe {
            (*b).count.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let guard = ongoing.map(|part| gate::parts()[part].enter());
    let mut graph = Graph::new();
    graph.insert(a, Node::new(Vec::new(), 1, true));
    graph.insert(b, Node::new(Vec::new(), 2, true));
    // SAFETY: Both self groups are retained by private stack fixtures. Every
    // field and the root pins remain live throughout the comparison.
    let dead = unsafe { confirm(graph) };
    let kept = dead
        .as_ref()
        .map(|dead| [a, b].map(|obj| dead.graph.contains_key(&obj)));
    assert!(
        dead.is_none() || (ongoing.is_none() && gate::announced()),
        "announce the comparison to a retain in any part"
    );
    drop(dead);
    drop(guard);
    assert!(gate::at_rest(), "open every part again on every return");
    kept
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::actors::graph::set_aside,
        crate::arc::actors::graph::set_aside_leaves
    )
)]
pub(super) fn proof_actor_edges_recheck() {
    #[cfg(kani)]
    {
        use crate::arc::actors::gate::parts;
        let retained = kani::any::<bool>();
        let ongoing = kani::any::<Option<usize>>();
        kani::assume(ongoing.is_none_or(|part| part < parts().len()));
        let dead = confirm_pair(retained, ongoing);
        assert!(
            dead.is_some() || ongoing.is_some(),
            "give up only for a retain that goes on"
        );
        assert!(
            dead.is_none_or(|dead| dead == [true, !retained]),
            "compare the count of every candidate"
        );
        kani::cover!(!retained && ongoing.is_none(), "stable paired candidates");
        kani::cover!(
            retained && ongoing.is_none(),
            "second candidate gained a client"
        );
        kani::cover!(ongoing == Some(0), "retain in the first part");
        kani::cover!(ongoing == Some(1), "retain in the last part");
    }
    #[cfg(not(kani))]
    {
        // A simultaneous retain in another test may defer a valid decision,
        // but can never change what an announced one says.
        let dead = confirm_pair(true, None);
        assert!(dead.is_none_or(|dead| dead == [true, false]));
        assert!(confirm_pair(false, Some(0)).is_none());
    }
}

// A task takes and returns a reference after the counts were read. Only its
// report tells the search about it.
fn report_one(member: bool, retained: bool) {
    use crate::arc::{actors::gate, rt_rc_inc};
    let _search = exclusive();
    let mut actor = Slot::new(true);
    let obj = actor.pin(false, false);
    let mut members = gate::Set::new();
    if member {
        members.insert(obj.addr());
    }
    let Some(check) = gate::Check::begin(members) else {
        // A retain in another native test was in the way.
        #[cfg(kani)]
        panic!("no retain is going on");
        #[cfg(not(kani))]
        return;
    };
    if retained {
        // SAFETY: The pin keeps the actor alive. Return the new claim.
        unsafe {
            rt_rc_inc(obj);
            assert!((*obj).raw_count_word(Ordering::Acquire) == -3);
            (*obj).count.fetch_add(1, Ordering::Release);
        }
    }
    let mut rounds = 0;
    let alive = check.decide(gate::Set::new(), |alive, reports| {
        rounds += 1;
        for obj in reports {
            alive.insert(obj);
        }
    });
    assert!(
        alive.contains(&obj.addr()) == (member && retained),
        "a member with a new reference is alive"
    );
    assert!(rounds == usize::from(member && retained));
    #[cfg(kani)]
    {
        kani::cover!(member && retained, "a report arrives in time");
        kani::cover!(!member && retained, "an unrelated object is not reported");
        kani::cover!(member && !retained, "a dead member");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_actor_edges_report() {
    #[cfg(kani)]
    report_one(kani::any(), kani::any());
    #[cfg(not(kani))]
    for member in [false, true] {
        for retained in [false, true] {
            report_one(member, retained);
        }
    }
}

// A retain that is still inside when the search ends may read the list of
// members once more. The search frees it later, and announces nothing before.
fn member_list(part: usize, inside: bool) {
    use crate::arc::actors::gate;
    let _search = exclusive();
    let actor = Slot::new(true);
    let obj = ptr::from_ref(&actor).addr();
    let begin = || {
        let mut members = gate::Set::new();
        members.insert(obj);
        gate::Check::begin(members)
    };
    let Some(check) = begin() else {
        // A retain in another native test was in the way.
        #[cfg(kani)]
        panic!("no retain is going on");
        #[cfg(not(kani))]
        return;
    };
    let guard = gate::parts()[part].enter();
    let guard = if inside {
        Some(guard)
    } else {
        guard.report(obj);
        drop(guard);
        None
    };
    drop(check);
    assert!(
        gate::has_members() || !inside,
        "keep the list while a task can read it"
    );
    if let Some(guard) = guard {
        guard.report(obj);
        assert!(begin().is_none(), "wait for a reader of the last list");
        guard.report(obj);
    }
    #[cfg(kani)]
    {
        assert!(gate::has_members() == inside, "free the list at once");
        let next = begin();
        assert!(next.is_some(), "the reader has left");
        drop(next);
        assert!(!gate::has_members(), "free every list");
        kani::cover!(inside && part == 1, "a reader in the last part");
        kani::cover!(!inside, "no reader");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_actor_edges_member_list() {
    #[cfg(kani)]
    {
        let last = kani::any::<bool>();
        member_list(usize::from(last), kani::any());
    }
    #[cfg(not(kani))]
    for inside in [false, true] {
        member_list(0, inside);
    }
}

// The candidate set passed to retirement must agree with the production
// graph on the entire domain of the single-actor replacement. Check both
// the root identity and the metadata used during detachment.
fn compare_graph(client: bool) {
    use crate::arc::actors::gate::Set;
    use crate::arc::actors::graph::{isolated, set_aside, set_aside_leaves, singleton};
    let actor = core::ptr::dangling_mut::<ObjHeader>();
    let visit = |_: Object| Some(Vec::new());
    let count = |_: Object| -1 - isize::from(client);
    let actual = isolated(&[actor], visit, count);
    let model = singleton(&[actor], visit, count);
    for graph in [actual, model] {
        assert!(
            graph.len() == usize::from(!client),
            "only the isolated pin is a candidate"
        );
        let member = graph.get(&actor);
        assert!(member.is_some() != client);
        if let Some(node) = member {
            assert!(node.pinned && node.incoming == 0 && node.edges.is_empty());
        }
        for spread in [set_aside, set_aside_leaves] {
            let mut from = Set::new();
            from.insert(actor.addr());
            let mut alive = Set::new();
            spread(&graph, &mut alive, from);
            assert!(
                alive.contains(&actor.addr()) != client,
                "a reported member is alive"
            );
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(!client, "isolated candidate");
        kani::cover!(client, "externally held");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_actor_edges_singleton() {
    #[cfg(kani)]
    compare_graph(kani::any());
    #[cfg(not(kani))]
    for client in [false, true] {
        compare_graph(client);
    }
}

// This actor has no weak observers. At the registry boundary check both the
// teardown reservation and that a weak load would still ask the desk.
#[cfg(kani)]
unsafe fn unobserved(obj: Object) {
    // SAFETY: The fixture holds the live actor through the collector pin.
    unsafe {
        assert_eq!((*obj).raw_count_word(Ordering::Acquire), -1);
    }
    assert!(
        crate::arc::actors::gate::announced(),
        "tasks ask the desk until the weak references are gone"
    );
}

/// The last client can leave after the collector takes a pin. Only an idle
/// actor with no remaining client and no retain in progress can retire.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::actors::graph::isolated,
        crate::arc::actors::graph::singleton
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::actors::graph::set_aside,
        crate::arc::actors::graph::set_aside_leaves
    )
)]
pub(super) fn proof_actor_edges_identify() {
    // Fixed values in each branch let the solver follow one path at a time.
    #[cfg(kani)]
    match (kani::any(), kani::any()) {
        (false, false) => identify_one(false, false),
        (false, true) => identify_one(false, true),
        (true, false) => identify_one(true, false),
        (true, true) => identify_one(true, true),
    }
    #[cfg(not(kani))]
    for (client, ongoing) in [(false, false), (false, true), (true, false), (true, true)] {
        identify_one(client, ongoing);
    }
}

fn identify_one(client: bool, ongoing: bool) {
    use crate::arc::actors::{detach, identify, retain_guard};
    let _search = exclusive();
    let mut actor = Slot::new(true);
    actor
        .header
        .count
        .store(-1 - isize::from(client), Ordering::Release);
    let obj = (&raw mut actor).cast::<ObjHeader>();
    let mut pins = vec![obj];
    let guard = ongoing.then(retain_guard);
    // Detect a modeling error before it manifests as an invalid free.
    // The visitor starts with an unallocated vector, even mid-retain.
    let empty = Vec::<Object>::new();
    assert_eq!(
        empty.capacity(),
        0,
        "a retain changed RawVec's empty capacity"
    );
    let eligible = !client && !ongoing;
    // SAFETY: Only this task can use the idle actor. The fields are null.
    // Its pin and any client claim remain live across discovery.
    let scan =
        |pins: &mut Vec<Object>| unsafe { identify(pins, &|_| true) }.map_or_else(Vec::new, detach);
    let retired = scan(&mut pins);
    #[cfg(not(kani))]
    let retired = {
        // A concurrent native test may be briefly holding the retain gate.
        let mut result = retired;
        for _ in 0..99 {
            if !eligible || !result.is_empty() {
                break;
            }
            assert_eq!(pins.as_slice(), &[obj]);
            std::thread::yield_now();
            result = scan(&mut pins);
        }
        result
    };
    drop(guard);
    assert!(
        retired.len() == usize::from(eligible),
        "only retire the isolated actor after an announced comparison"
    );
    if eligible {
        assert!(pins.is_empty(), "transfer the pin to the retired group");
        // SAFETY: The teardown claim preserves the fixture with no outward
        // edges. Storage belongs to this stack frame.
        unsafe {
            assert_eq!((*obj).raw_count_word(Ordering::Acquire), -1);
        }
    } else {
        assert_eq!(pins.as_slice(), &[obj]);
        // SAFETY: A failed scan leaves the pin and every field untouched.
        assert_eq!(
            unsafe { (*obj).raw_count_word(Ordering::Acquire) },
            -1 - isize::from(client)
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(eligible && retired.len() == 1, "retire an isolated actor");
        kani::cover!(
            ongoing && !client && retired.is_empty(),
            "retry an active retain"
        );
        kani::cover!(
            client && !ongoing && retired.is_empty(),
            "keep the client pin"
        );
    }
}

#[cfg(kani)]
mod boundary {
    use super::*;
    use crate::arc::retire::Retired;
    use core::sync::atomic::{AtomicBool, AtomicPtr};
    // Keep the two fields in the same mock registry. Kani 0.68 can
    // coalesce a stand-alone null pointer with Vec's zero capacity.
    struct Registry {
        root: AtomicPtr<ObjHeader>,
        locked: AtomicBool,
    }
    static REGISTRY: Registry = Registry {
        root: AtomicPtr::new(ptr::null_mut()),
        locked: AtomicBool::new(false),
    };
    pub(super) fn register(obj: Object) {
        REGISTRY.root.store(obj, Ordering::Relaxed);
    }
    pub(super) fn observed<R>(body: impl FnOnce() -> R) -> Option<R> {
        REGISTRY.locked.store(true, Ordering::Relaxed);
        let result = body();
        REGISTRY.locked.store(false, Ordering::Relaxed);
        Some(result)
    }
    pub(super) fn pins() -> Vec<Object> {
        vec![REGISTRY.root.load(Ordering::Relaxed)]
    }
    pub(super) fn registry<R>(inspect: impl FnOnce(&dyn Fn(usize) -> bool) -> R) -> R {
        inspect(&|_| false)
    }
    // SAFETY: The only pin is a busy actor, which may not be retired.
    pub(super) unsafe fn busy(
        pins: &mut Vec<Object>,
        stable: &dyn Fn(Object) -> bool,
    ) -> Option<crate::arc::actors::Dead> {
        assert!(REGISTRY.locked.load(Ordering::Relaxed));
        assert!(pins.len() == 1 && !stable(pins[0]));
        None
    }
    pub(super) fn never(_: crate::arc::actors::Dead) -> Vec<Retired> {
        panic!("a busy actor may not be retired");
    }
    // SAFETY: There can be no group members in this fixture.
    pub(super) unsafe fn empty(group: Vec<Retired>) {
        assert!(group.is_empty() && !REGISTRY.locked.load(Ordering::Relaxed));
    }
    // SAFETY: Release the actual pin on this privately held actor.
    pub(super) unsafe extern "C" fn unpin(obj: Object) {
        use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
        assert!(!REGISTRY.locked.load(Ordering::Relaxed));
        assert!(obj == REGISTRY.root.load(Ordering::Relaxed));
        // SAFETY: The active turn and one self field still retain this actor.
        assert!(unsafe { rc_dec_step_kernel(obj, true) } == RcDecStep::KeepAlive);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::arc::actors::try_observe, boundary::observed))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::pin_observed_actors, boundary::pins)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::with_idle_actors, boundary::registry)
)]
#[cfg_attr(kani, kani::stub(crate::arc::actors::identify, boundary::busy))]
#[cfg_attr(kani, kani::stub(crate::arc::actors::detach, boundary::never))]
#[cfg_attr(kani, kani::stub(crate::arc::retire::release_group, boundary::empty))]
#[cfg_attr(kani, kani::stub(crate::arc::header::rt_rc_dec, boundary::unpin))]
pub(super) fn proof_actor_edges_pin_return() {
    #[cfg(kani)]
    {
        let client = kani::any::<bool>();
        let mut root = Slot::new(false);
        let obj = root.pin(false, client);
        boundary::register(obj);
        assert_eq!(crate::arc::actors::collect(), 0);
        assert!(
            root.header.raw_count_word(Ordering::Acquire) == -2 - isize::from(client),
            "return exactly one temporary pin"
        );
        kani::cover!(client, "busy with a client");
        kani::cover!(!client, "busy after last client release");
    }
    #[cfg(not(kani))]
    run(false, false, true);
}
// SAFETY: The actor is private to this fixture and never enters the global weak
// registry. A simultaneous retain elsewhere may defer the decision. Retry
// the scan with the same owned pin, as the next safe point would.
#[cfg(not(kani))]
unsafe fn native_scan(obj: Object, idle: bool, eligible: bool) -> usize {
    use crate::arc::{actors::detach, actors::identify, retire::release_group, rt_rc_dec};
    let search = exclusive();
    let mut pins = vec![obj];
    let mut retries = 0;
    loop {
        // SAFETY: The sole pin protects a stable, isolated and fully
        // initialized graph. No other thread can access this actor.
        let dead = unsafe { identify(&mut pins, &|_| idle) };
        let retired = dead.map_or_else(Vec::new, detach);
        if eligible && retired.is_empty() && retries < 99 {
            retries += 1;
            std::thread::yield_now();
            continue;
        }
        let count = retired.len();
        drop(search);
        // SAFETY: Each pin was consumed by retirement or is still ours.
        unsafe {
            release_group(retired);
            for pin in pins {
                rt_rc_dec(pin);
            }
        }
        return count;
    }
}

#[cfg(not(kani))]
fn run(idle: bool, client: bool, repeat: bool) {
    let incoming = 1 + usize::from(repeat);
    // SAFETY: The sole actor's fields and synthetic pin are initialized
    // before inspection. The harness owns every remaining client claim.
    unsafe {
        let obj = alloc_obj_shared(&ACTOR);
        let extra = if repeat { obj } else { ptr::null_mut() };
        obj.add(1).cast::<Fields>().write(Fields {
            idle,
            slots: [obj, extra],
        });
        let count = (incoming + usize::from(client) + usize::from(!idle)) as isize;
        (*obj).count.store(-count - 1, Ordering::Release);
        let expected = usize::from(idle && !client);
        let reclaimed = native_scan(obj, idle, expected != 0);
        assert!(
            reclaimed == expected,
            "retire only an idle actor with no outside claims"
        );
        if expected == 0 {
            assert!(
                (*obj).raw_count_word(Ordering::Acquire) == -count,
                "return exactly one temporary pin"
            );
            (*obj).count.store(0, Ordering::Release);
            crate::arc::header::dealloc_fixed_object(obj, &ACTOR);
        }
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_actor_edges_count_contract();
    proof_actor_edges_alias_accounting();
    proof_actor_edges_recheck();
    proof_actor_edges_report();
    proof_actor_edges_member_list();
    proof_actor_edges_singleton();
    proof_actor_edges_identify();
    proof_actor_edges_pin_return();
}
