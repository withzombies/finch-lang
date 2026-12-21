//! Keep the allocator, host maps and scheduler outside the symbolic checks.
//! Prove the physical edge visitor, last count recheck and return of a
//! surviving temporary pin independently. Native and Miri run full graph
//! discovery and retirement on the same actor shape with standard maps.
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
fn inspect(idle: bool, repeat: bool) {
    let mut actor = Slot::new(idle);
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
        inspect(idle, repeat);
        kani::cover!(idle && repeat, "two self fields");
        kani::cover!(idle && !repeat, "one nullable field");
        kani::cover!(!idle, "opaque busy actor");
    }
    #[cfg(not(kani))]
    for idle in [true, false] {
        for repeat in [true, false] {
            inspect(idle, repeat);
            for client in [true, false] {
                run(idle, client, repeat);
            }
        }
    }
}

// Return admission and immediate retry separately. A refused scan
// cannot retain the validation gate after it exits.
fn validate_pair(retained: bool, ongoing: bool) -> (bool, bool) {
    use crate::arc::actors::{retain_guard, validate_candidates};
    let mut first = Slot::new(true);
    let mut second = Slot::new(true);
    let a = first.pin(false, false);
    let b = second.pin(true, false);
    // A retain may complete between the snapshot and the final check.
    if retained {
        // SAFETY: Retain through the still-live pin without reborrowing the slot.
        unsafe {
            (*b).count.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let guard = ongoing.then(retain_guard);
    // SAFETY: Both self groups are retained by private stack fixtures.
    // Every field and the root pins remain live throughout validation.
    let valid = unsafe { validate_candidates([(a, 1, true), (b, 2, true)]) };
    let accepted = valid.is_some();
    drop(valid);
    drop(guard);
    // An unsuccessful validation must also release its gate.
    // SAFETY: The same two pins are live. Only the first is checked.
    let retry = unsafe { validate_candidates([(a, 1, true)]) };
    (accepted, retry.is_some())
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_actor_edges_recheck() {
    #[cfg(kani)]
    {
        let retained = kani::any::<bool>();
        let ongoing = kani::any::<bool>();
        let (accepted, retry) = validate_pair(retained, ongoing);
        assert!(
            accepted == (!retained && !ongoing),
            "recheck all candidates under the retain gate"
        );
        assert!(retry, "release validation gate on every return");
        kani::cover!(!retained && !ongoing, "stable paired candidates");
        kani::cover!(retained && !ongoing, "second candidate gained a client");
        kani::cover!(ongoing, "retain in progress defers collection");
    }
    #[cfg(not(kani))]
    {
        // A simultaneous retain in another test may defer a valid retry,
        // but can never make either of these invalid scans succeed.
        assert!(!validate_pair(true, false).0);
        assert!(!validate_pair(false, true).0);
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
        idle: &dyn Fn(usize) -> bool,
    ) -> Vec<Retired> {
        assert!(REGISTRY.locked.load(Ordering::Relaxed));
        assert!(pins.len() == 1 && !idle(pins[0].addr()));
        Vec::new()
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
// registry. A simultaneous retain elsewhere may defer validation. Retry
// the scan with the same owned pin, as the next safe point would.
#[cfg(not(kani))]
unsafe fn native_scan(obj: Object, idle: bool, eligible: bool) -> usize {
    use crate::arc::{actors::identify, retire::release_group, rt_rc_dec};
    let mut pins = vec![obj];
    let mut retries = 0;
    loop {
        // SAFETY: The sole pin protects a stable, isolated and fully
        // initialized graph. No other thread can access this actor.
        let retired = unsafe { identify(&mut pins, &|_| idle) };
        if eligible && retired.is_empty() && retries < 99 {
            retries += 1;
            std::thread::yield_now();
            continue;
        }
        let count = retired.len();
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
    proof_actor_edges_pin_return();
}
