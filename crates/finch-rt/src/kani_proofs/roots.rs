//! The table of roots, and a reference that moves while the search runs. Kani
//! uses a table with one part and room for two objects.

use core::sync::atomic::Ordering;

use finch_abi::{OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};

use crate::arc::actors::desk::Session;
use crate::arc::actors::search::{Phase, Search};
use crate::arc::actors::{report_note, roots};
use crate::arc::header::unlink_buffered;

type Object = *mut ObjHeader;

#[repr(C)]
struct Slot {
    header: ObjHeader,
    fields: [Object; 2],
}

/// It stands for a mutex as well. `proof_actor_graph_lifetime` checks which
/// types are roots, and `proof_mutex_in_its_object` the number of a mutex.
static ROOT: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_524F_4F01,
    size: size_of::<Slot>(),
    align: align_of::<Slot>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_ACTOR
        .union(TypeFlags::SHAREABLE)
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: Some(visit),
    promote_children: None,
};

static LEAF: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_524F_4F02,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::SHAREABLE),
    ..ROOT
};

extern "C" fn visit(payload: *mut u8, emit: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: Both descriptors have two initialized fields here.
    let [first, second] = unsafe { payload.cast::<[Object; 2]>().read() };
    emit(first, ctx);
    emit(second, ctx);
}

impl Slot {
    fn new(header: ObjHeader) -> Self {
        Self {
            header,
            fields: [core::ptr::null_mut(); 2],
        }
    }
}

/// Keeps the searches of other tests away.
fn exclusive() -> impl Drop {
    struct Alone<T>(#[allow(dead_code)] T);
    impl<T> Drop for Alone<T> {
        fn drop(&mut self) {}
    }
    #[cfg(not(kani))]
    return Alone(crate::arc::actors::scan());
    #[cfg(kani)]
    Alone(())
}

fn is_listed(obj: Object) -> bool {
    (0..)
        .map_while(roots::note_some)
        .any(|found| found.contains(&obj))
}

/// One root, from its first entry to its end.
fn life(noted: bool, by_search: bool) {
    let _right = exclusive();
    let mut slot = Slot::new(ObjHeader::new_shared(&ROOT));
    let obj = (&raw mut slot).cast::<ObjHeader>();
    // SAFETY: The slot outlives its entry, and nobody else has a claim on it.
    unsafe {
        assert!(roots::enter(obj) && roots::enter(obj));
        assert!((*obj).is_buffered(), "a second call finds the first one");
        assert!(
            (*obj).raw_count_word(Ordering::Acquire) == -1,
            "an entry is no claim"
        );
        // A search that began earlier must not hear of a death without a note.
        let session = Session::open();
        if noted {
            assert!(is_listed(obj), "a search finds every root");
            // A second task was about to add it as well. The note must stay.
            assert!(roots::add(obj));
        }
        if by_search {
            assert!(roots::leave(obj) == Some(noted));
        } else {
            (*obj).count.store(0, Ordering::Release);
            unlink_buffered(obj);
        }
        let mut reported = false;
        let desk = session.listen(|reports| {
            reported |= reports.contains(&obj.addr());
            true
        });
        assert!(desk.is_some());
        drop(desk);
        assert!(
            reported == (noted && !by_search),
            "the search hears of the death of a root that it has listed"
        );
        drop(session);
        assert!(!(*obj).is_buffered(), "the bit has its other meaning again");
        assert!(roots::leave(obj).is_none(), "one entry for each root");
    }
    assert!(!is_listed(obj), "a dead root is in no list");
    #[cfg(kani)]
    {
        roots::begin();
        assert!(
            roots::note_some(0).is_some_and(|found| found.is_empty()) && !roots::any(),
            "without roots no search begins"
        );
        kani::cover!(noted && !by_search, "a listed root dies");
        kani::cover!(!noted && !by_search, "a root dies that no search has seen");
        kani::cover!(noted && by_search, "a search retires a root");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
pub(super) fn proof_search_roots() {
    #[cfg(kani)]
    life(kani::any(), kani::any());
    #[cfg(not(kani))]
    for noted in [false, true] {
        for by_search in [false, true] {
            life(noted, by_search);
        }
    }
}

/// The search has read that `owner` leads to `moved`. A task then takes that
/// reference out, and the count of `moved` stays the same. The owner may be
/// gone when the search looks at the report.
fn move_one(gone: bool, at: Phase) {
    let _right = exclusive();
    let mut moved = Slot::new(ObjHeader::new_shared(&LEAF));
    let moved = (&raw mut moved).cast::<ObjHeader>();
    let owner = Box::into_raw(Box::new(Slot::new(ObjHeader::new_shared(&ROOT))));
    let obj = owner.cast::<ObjHeader>();
    // SAFETY: The owner is initialized, and only this function frees it. Its
    // one claim is its own field. A task gets to it through a weak reference.
    unsafe { (*owner).fields = [moved, obj] };
    let mut left = false;
    let retired = Search::begin(|| vec![obj]).run(&[(obj, &[moved, obj]), (moved, &[])], |phase| {
        if phase != at {
            return;
        }
        // This is what an upgrade, the start of a turn, and a lock do before
        // the task can use a field.
        report_note(obj.addr());
        left = true;
        // SAFETY: Nobody else uses the owner. Its claims move to this task.
        unsafe {
            (*owner).fields[0] = core::ptr::null_mut();
            if gone {
                drop(Box::from_raw(owner));
            }
        }
    });
    assert!(left, "the search has this phase");
    assert!(
        retired.is_empty(),
        "a reference that moves keeps its object alive"
    );
    // SAFETY: The slot of the object is still here.
    let word = unsafe { (*moved).raw_count_word(Ordering::Acquire) };
    assert!(word == -1, "the task has the only claim");
    if !gone {
        // SAFETY: The owner was not freed above.
        drop(unsafe { Box::from_raw(owner) });
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, never_dead))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::sync::actor::registry::forget_note,
        super::actor_edges::turns::forget_note
    )
)]
pub(super) fn proof_search_moved() {
    #[cfg(kani)]
    {
        let gone = kani::any();
        let late = kani::any();
        match (gone, late) {
            (false, false) => move_one(false, Phase::Compare),
            (false, true) => move_one(false, Phase::Detach),
            (true, false) => move_one(true, Phase::Compare),
            (true, true) => move_one(true, Phase::Detach),
        }
        kani::cover!(gone && !late, "its owner is freed before the comparison");
        kani::cover!(gone && late, "its owner is freed before the decision");
        kani::cover!(!gone, "its owner lives on");
    }
    #[cfg(not(kani))]
    for gone in [false, true] {
        for phase in [Phase::Compare, Phase::Confirm] {
            move_one(gone, phase);
        }
    }
}

/// Ends the proof at the wrong decision. The teardown is another subject.
#[cfg(kani)]
unsafe fn never_dead(_: Object) {
    panic!("a reference that moves keeps its object alive");
}

#[cfg(kani)]
unsafe fn never_buffered(_: Object) {
    panic!("a fixture was released or entered the suspect list");
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_search_roots();
    proof_search_moved();
}
