//! Read the fields of an actor on the stack that refers to itself. Then run
//! the search over one or two of them, with a call or a retain in its way.
//! Kani uses models of the table of turns and of the weak table. Native and
//! Miri use the real table of turns.
use crate::arc::actors::{
    exclusively_internal,
    search::{Found, Phase, Search},
};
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
    size: size_of::<Guarded>(),
    // The lock is smaller in Kani.
    payload_offset: core::mem::offset_of!(Guarded, fields),
    flags: TypeFlags::SHAREABLE
        .union(TypeFlags::IS_CLASS)
        .union(TypeFlags::IS_MUTEX)
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    ..ACTOR
};

extern "C" fn visit(payload: *mut u8, emit: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: Both descriptors own exactly two initialized pointer slots.
    let Fields { idle, slots } = unsafe { payload.cast::<Fields>().read() };
    assert!(idle, "do not visit fields during a turn");
    emit(slots[0], ctx);
    emit(slots[1], ctx);
}

pub(crate) fn balanced(word: isize, incoming: usize) -> bool {
    let clients = word.unsigned_abs().checked_sub(incoming);
    word != 0 && incoming < MAX_STRONG_COUNT && clients == Some(0)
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
        let eligible = exclusively_internal(word, incoming);
        kani::cover!(eligible && incoming == 2 && word == -2, "two self edges");
        kani::cover!(
            !eligible && incoming == 1 && word == -2,
            "one external client"
        );
        kani::cover!(
            !eligible && incoming == usize::MAX,
            "incoming count overflow"
        );
    }
    #[cfg(not(kani))]
    for (count, incoming) in [(-2, 2), (-2, 1), (0, 0), (1, usize::MAX)] {
        assert_eq!(
            exclusively_internal(count, incoming),
            balanced(count, incoming)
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

    /// Fills one or two fields with claims on the actor itself.
    fn ring(&mut self, repeat: bool, client: bool) -> Object {
        let count = 1 + isize::from(repeat) + isize::from(client);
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

/// These graphs have no collection. `proof_visit_in_pieces` and
/// `proof_dict_visit_in_pieces` check the real function.
#[cfg(kani)]
mod plain {
    use core::ops::Range;
    use finch_abi::{TypeDesc, VisitCallbackFn};

    // SAFETY: This has the contract of the function that it replaces.
    pub(super) unsafe fn visit(
        desc: &TypeDesc,
        payload: *mut u8,
        range: Range<usize>,
        visit: VisitCallbackFn,
        ctx: *mut u8,
    ) -> Option<usize> {
        assert!(!desc.flags.is_variable_size(), "no collection");
        assert!(range.start == 0, "a class has one piece");
        // SAFETY: The caller keeps the contract of `visit_some`.
        unsafe { crate::collections::visit::visit_whole(desc, payload, visit, ctx) };
        None
    }

    pub(super) fn no_actor(_: usize) -> bool {
        panic!("the graph has no actor")
    }

    // SAFETY: This has the contract of the function that it replaces.
    pub(super) unsafe fn no_mutex(_: *const crate::sync::mutex::RtMutex) -> bool {
        panic!("the graph has no mutex")
    }
}

/// The table of turns for a single thread. An address stands for the turn or
/// the note of one actor. More actors than two are a failed assertion.
#[cfg(kani)]
pub(super) mod turns {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    // The solver cannot settle early whether an address is zero. The flags
    // keep it from following a turn that does not exist.
    struct Table {
        held: AtomicBool,
        busy: AtomicUsize,
        count: AtomicUsize,
        noted: [AtomicUsize; 2],
    }
    static TABLE: Table = Table {
        held: AtomicBool::new(false),
        busy: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        noted: [AtomicUsize::new(0), AtomicUsize::new(0)],
    };

    pub(super) fn hold(actor: usize) -> impl Drop {
        struct Turn;
        impl Drop for Turn {
            fn drop(&mut self) {
                TABLE.held.store(false, Relaxed);
            }
        }
        TABLE.busy.store(actor, Relaxed);
        TABLE.held.store(true, Relaxed);
        Turn
    }
    pub(super) fn note_if_idle(actor: usize) -> bool {
        if TABLE.held.load(Relaxed) && TABLE.busy.load(Relaxed) == actor {
            return false;
        }
        let free = TABLE.count.load(Relaxed);
        assert!(free < 2, "more than two notes");
        TABLE.noted[free].store(actor, Relaxed);
        TABLE.count.store(free + 1, Relaxed);
        true
    }
    pub(crate) fn forget_note(actor: usize) {
        for noted in &TABLE.noted {
            if noted.load(Relaxed) == actor {
                noted.store(0, Relaxed);
            }
        }
    }
    pub(super) fn is_noted(actor: usize) -> bool {
        TABLE.noted[0].load(Relaxed) == actor || TABLE.noted[1].load(Relaxed) == actor
    }
}
/// The solver cannot settle early what the tag bits of a pointer say. It would
/// follow every way through `read_fields` for each object. So each of these
/// checks the header and then gives a plain value.
#[cfg(kani)]
mod plain_header {
    use finch_abi::{ObjHeader, TypeDesc};

    pub(super) fn desc_ptr(header: &ObjHeader) -> *const TypeDesc {
        let word = header.tagged_desc.load(super::Ordering::Relaxed);
        assert!(word.cast_const().cast() == &raw const super::ACTOR);
        &raw const super::ACTOR
    }

    pub(super) fn is_buffered(header: &ObjHeader) -> bool {
        assert!(header.tag_bits() == 0, "this object is in no list");
        false
    }
}

#[cfg(not(kani))]
use crate::sync::actor::hold_turn;
#[cfg(kani)]
use turns::hold as hold_turn;

// Replay the exact stack-backed visitor under native tests and Miri too.
fn inspect(idle: bool, repeat: bool) {
    let _right = exclusive();
    let mut actor = Slot::new(idle);
    let obj = actor.ring(repeat, false);
    let turn = (!idle).then(|| hold_turn(obj.addr()));
    let mut search = Search::begin(Vec::new);
    #[cfg(kani)]
    let mut edges = super::graph::list();
    #[cfg(not(kani))]
    let mut edges = Vec::new();
    // SAFETY: The actor outlives this, and no other thread knows it.
    let found = unsafe { search.read_fields(obj, 0, 16, &mut edges) };
    assert!(
        matches!(found, Found::All) == idle && matches!(found, Found::InUse) != idle,
        "busy turns hide their fields"
    );
    assert!(
        edges.len() == if idle { 1 + usize::from(repeat) } else { 0 },
        "count physical strong fields"
    );
    assert!(edges.iter().all(|&edge| edge == obj));
    #[cfg(kani)]
    assert!(turns::is_noted(obj.addr()) == idle, "note before reading");
    drop(search);
    #[cfg(kani)]
    assert!(!turns::is_noted(obj.addr()), "take every note back");
    drop(turn);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(kani, kani::stub(crate::collections::visit::visit_some, plain::visit))]
#[cfg_attr(kani, kani::stub(crate::sync::mutex::note_if_free, plain::no_mutex))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::note_if_idle, turns::note_if_idle)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_edges_alias_accounting() {
    #[cfg(kani)]
    {
        let idle = kani::any::<bool>();
        let repeat = kani::any::<bool>();
        match (idle, repeat) {
            (false, false) => inspect(false, false),
            (false, true) => inspect(false, true),
            (true, false) => inspect(true, false),
            (true, true) => inspect(true, true),
        }
        kani::cover!(idle && repeat, "two self fields");
        kani::cover!(idle && !repeat, "one nullable field");
        kani::cover!(!idle, "opaque busy actor");
    }
    #[cfg(not(kani))]
    for idle in [true, false] {
        for repeat in [true, false] {
            inspect(idle, repeat);
        }
    }
}

#[repr(C)]
struct Guarded {
    mutex: crate::sync::mutex::RtMutex,
    fields: Fields,
}

/// The value of a mutex is read only while nobody owns it, and its next owner
/// finds the note.
fn inspect_mutex(owned: bool) {
    use crate::sync::{TaskId, mutex::RtMutex};
    let _right = exclusive();
    let mut guarded = Guarded {
        mutex: RtMutex::with_owner(&MUTEX, owned.then_some(TaskId(7))),
        fields: Fields {
            idle: !owned,
            slots: [ptr::null_mut(); 2],
        },
    };
    let place = &raw mut guarded;
    let obj = place.cast::<ObjHeader>();
    let mut search = Search::begin(Vec::new);
    #[cfg(kani)]
    let mut edges = super::graph::list();
    #[cfg(not(kani))]
    let mut edges = Vec::new();
    // SAFETY: The object outlives this, and no other thread knows it.
    let (found, note) = unsafe {
        (*place).fields.slots[0] = obj;
        let found = search.read_fields(obj, 0, 16, &mut edges);
        (found, (*place).mutex.take_note())
    };
    assert!(
        matches!(found, Found::All) != owned && matches!(found, Found::InUse) == owned,
        "an owner hides the value"
    );
    assert!(
        edges.len() == usize::from(!owned) && edges.iter().all(|&edge| edge == obj),
        "count the field once"
    );
    assert!(
        note == (!owned).then_some(obj.addr()),
        "the next owner reports what was read"
    );
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::collections::visit::visit_some, plain::visit))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::note_if_idle, plain::no_actor)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_edges_mutex() {
    #[cfg(kani)]
    {
        let owned = kani::any();
        if owned {
            inspect_mutex(true);
        } else {
            inspect_mutex(false);
        }
        kani::cover!(owned, "a task has the mutex");
        kani::cover!(!owned, "a free mutex");
    }
    #[cfg(not(kani))]
    for owned in [false, true] {
        inspect_mutex(owned);
    }
}

/// The search must be the only one that announces itself. Kani runs a single
/// thread.
fn exclusive() -> impl Drop {
    #[cfg(not(kani))]
    return crate::arc::actors::scan();
    #[cfg(kani)]
    {
        struct Alone;
        impl Drop for Alone {
            fn drop(&mut self) {}
        }
        Alone
    }
}

/// What gets in the way of a search over one actor that refers to itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Event {
    Nothing,
    /// Another object holds a claim.
    Client,
    /// A retain is going on in this part of the gate.
    Retain(usize),
    /// A task calls the actor before this phase.
    Call(Phase),
}

/// Runs the search from the first comparison on. Each fixed event lets the
/// solver follow one path.
fn search_group(event: Event) {
    use crate::arc::actors::{gate, report_note};
    let _right = exclusive();
    let mut actor = Slot::new(true);
    let obj = actor.ring(false, event == Event::Client);
    let count = -1 - isize::from(event == Event::Client);
    let guard = match event {
        Event::Retain(part) => Some(gate::parts()[part].enter()),
        _ => None,
    };
    let retired = Search::begin(|| vec![obj]).run(&[(obj, &[obj])], |phase| {
        if event == Event::Call(phase) {
            // What the caller does once it has the turn.
            report_note(obj.addr());
        }
    });
    drop(guard);
    // A concurrent native test may be holding the retain gate.
    let dead = event == Event::Nothing && (cfg!(kani) || !retired.is_empty());
    assert!(
        retired.len() == usize::from(dead),
        "only retire an actor that nobody uses"
    );
    // SAFETY: The stack slot outlives this. Retirement adds one claim.
    let word = unsafe { (*obj).raw_count_word(Ordering::Acquire) };
    assert!(
        word == count - isize::from(dead),
        "the search leaves no claim behind"
    );
    assert!(gate::at_rest(), "open every part again on every return");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_search_group() {
    #[cfg(kani)]
    {
        let client = kani::any();
        if client {
            search_group(Event::Client);
        } else {
            search_group(Event::Nothing);
        }
        kani::cover!(client, "keep the actor of a client");
        kani::cover!(!client, "retire an isolated actor");
    }
    #[cfg(not(kani))]
    for event in [Event::Nothing, Event::Client] {
        search_group(event);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_search_retain() {
    #[cfg(kani)]
    {
        let first = kani::any();
        if first {
            search_group(Event::Retain(0));
        } else {
            search_group(Event::Retain(1));
        }
        kani::cover!(first, "a retain in the first part");
        kani::cover!(!first, "a retain in the last part");
    }
    #[cfg(not(kani))]
    search_group(Event::Retain(0));
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_search_call() {
    #[cfg(kani)]
    {
        let late = kani::any();
        if late {
            search_group(Event::Call(Phase::Detach));
        } else {
            search_group(Event::Call(Phase::Confirm));
        }
        kani::cover!(late, "a call before the decision");
        kani::cover!(!late, "a call before the announcement");
    }
    #[cfg(not(kani))]
    for phase in [Phase::Compare, Phase::Confirm, Phase::Detach] {
        search_group(Event::Call(phase));
    }
}

/// The other proofs give the search what this reads. A field counts as a claim,
/// and a busy actor is alive.
fn read_one(idle: bool) {
    use crate::arc::actors::graph::State;
    let _right = exclusive();
    let mut actor = Slot::new(idle);
    let obj = actor.ring(false, false);
    let turn = (!idle).then(|| hold_turn(obj.addr()));
    let mut search = Search::begin(|| vec![obj]);
    let graph = search.read_all();
    assert!(
        graph.state(obj) == if idle { State::Read } else { State::Alive },
        "only the fields of an idle actor are known"
    );
    if idle {
        assert!(
            !graph.is_claimed(obj, -1) && graph.is_claimed(obj, -2),
            "its own field explains one claim"
        );
    }
    drop(search);
    drop(turn);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(finch_abi::ObjHeader::desc_ptr, plain_header::desc_ptr)
)]
#[cfg_attr(
    kani,
    kani::stub(finch_abi::ObjHeader::is_buffered, plain_header::is_buffered)
)]
#[cfg_attr(kani, kani::stub(crate::collections::visit::visit_some, plain::visit))]
#[cfg_attr(kani, kani::stub(crate::sync::mutex::note_if_free, plain::no_mutex))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::note_if_idle, turns::note_if_idle)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_search_read() {
    #[cfg(kani)]
    {
        let idle = kani::any();
        if idle {
            read_one(true);
        } else {
            read_one(false);
        }
        kani::cover!(idle, "read an idle actor");
        kani::cover!(!idle, "keep a busy actor");
    }
    #[cfg(not(kani))]
    for idle in [false, true] {
        read_one(idle);
    }
}

// A retain can come after the first comparison and before the announcement.
// Nobody reports it, so the last comparison must look at every count.
fn compare_pair(retained: bool) {
    let _right = exclusive();
    let mut first = Slot::new(true);
    let mut second = Slot::new(true);
    let a = first.ring(false, false);
    let b = second.ring(false, false);
    let fields: [(Object, &[Object]); 2] = [(a, &[a]), (b, &[b])];
    let retired = Search::begin(|| vec![a, b]).run(&fields, |phase| {
        if retained && phase == Phase::Confirm {
            // SAFETY: The pair outlives the search. Change the count as such a
            // retain does, without its report.
            unsafe {
                (*b).count.fetch_sub(1, Ordering::AcqRel);
            }
        }
    });
    let retired = retired.len();
    // A concurrent native test may be holding the retain gate.
    if cfg!(kani) || retired > 0 {
        assert!(
            retired == 2 - usize::from(retained),
            "compare the count of every candidate"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, unobserved))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::registry::forget_note, turns::forget_note)
)]
pub(super) fn proof_actor_search_pair() {
    #[cfg(kani)]
    {
        let retained = kani::any();
        if retained {
            compare_pair(true);
        } else {
            compare_pair(false);
        }
        kani::cover!(retained, "second candidate gained a client");
        kani::cover!(!retained, "stable pair");
    }
    #[cfg(not(kani))]
    for retained in [false, true] {
        compare_pair(retained);
    }
}

// A task takes and returns a reference after the counts were read. Only its
// report tells the search about it.
fn report_one(member: bool, retained: bool) {
    use crate::arc::{actors::desk::Session, actors::gate, rt_rc_inc};
    let _right = exclusive();
    let mut actor = Slot::new(true);
    let obj = actor.ring(false, false);
    let session = Session::open();
    let mut members = gate::Set::default();
    if member {
        members.insert(obj.addr());
    }
    let Some(_check) = gate::Check::begin(members) else {
        // A retain in another native test was in the way.
        #[cfg(kani)]
        panic!("no retain is going on");
        #[cfg(not(kani))]
        return;
    };
    if retained {
        // SAFETY: The slot outlives this. Return the new claim.
        unsafe {
            rt_rc_inc(obj);
            assert!((*obj).raw_count_word(Ordering::Acquire) == -2);
            (*obj).count.fetch_add(1, Ordering::Release);
        }
    }
    let mut alive = gate::Set::default();
    // Reports can come in several batches.
    let desk = session.listen(|reports| {
        if reports.contains(&obj.addr()) {
            alive.insert(obj.addr());
        }
        true
    });
    let Some(desk) = desk else {
        return;
    };
    assert!(
        alive.contains(&obj.addr()) == (member && retained),
        "a member with a new reference is alive"
    );
    desk.decide(alive);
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
    let _right = exclusive();
    let actor = Slot::new(true);
    let obj = ptr::from_ref(&actor).addr();
    let begin = || {
        let mut members = gate::Set::default();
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

// This actor has no weak observers. At the registry boundary check both the
// teardown reservation and that a weak load would still ask the desk.
#[cfg(kani)]
pub(super) unsafe fn unobserved(obj: Object) {
    // SAFETY: The actor of the fixture is still on the stack.
    let word = unsafe { (*obj).raw_count_word(Ordering::Acquire) };
    assert!(word < -1, "retirement reserves a claim of its own");
    assert!(
        crate::arc::actors::gate::announced(),
        "tasks ask the desk until the weak references are gone"
    );
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_actor_edges_count_contract();
    proof_actor_edges_alias_accounting();
    proof_actor_edges_mutex();
    proof_actor_search_group();
    proof_actor_search_read();
    proof_actor_search_retain();
    proof_actor_search_call();
    proof_actor_search_pair();
    proof_actor_edges_report();
    proof_actor_edges_member_list();
}
