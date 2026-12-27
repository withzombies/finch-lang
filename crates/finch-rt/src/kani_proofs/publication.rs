//! Exercise the same traversal as a native transfer. Stack fixtures own
//! every claim until the checks finish. No storage can be retired here.

use std::sync::atomic::Ordering;

use finch_abi::{BufferHeader, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};

use crate::arc::header::{
    admits_child, keep_mode, rt_make_shared, rt_make_shared_leaves, share_child,
    try_edit_unique_cow_buffer,
};
use crate::collections::array::array_elem_ops_rc;

#[repr(C)]
struct Link {
    header: ObjHeader,
    child: *mut ObjHeader,
}

const fn descriptor(id: u64, flags: TypeFlags) -> TypeDesc {
    TypeDesc {
        type_id: 0x4B41_4E49_5055_4200 + id,
        size: size_of::<Link>(),
        align: align_of::<Link>(),
        payload_offset: OBJ_HEADER_SIZE,
        flags,
        drop_hook: None,
        destroy_fields: None,
        visit_strong: Some(visit),
        promote_children: None,
    }
}

extern "C" fn visit(payload: *mut u8, report: VisitCallbackFn, context: *mut u8) {
    // SAFETY: The three fixture descriptors all name this initialized slot.
    let child = unsafe { *payload.cast::<*mut ObjHeader>() };
    report(child, context);
}

static CONTAINER: TypeDesc = descriptor(1, TypeFlags::NONE);
static PRIVATE: TypeDesc = descriptor(2, TypeFlags::IS_CLASS);
static PUBLIC: TypeDesc = descriptor(3, TypeFlags::IS_CLASS.union(TypeFlags::SHAREABLE));

static LEAF: TypeDesc = TypeDesc {
    visit_strong: None,
    ..PUBLIC
};

impl Link {
    fn new(desc: &'static TypeDesc, child: *mut ObjHeader) -> Self {
        Self {
            header: ObjHeader::new_local(desc),
            child,
        }
    }

    fn word(&self) -> isize {
        self.header.raw_count_word(Ordering::Acquire)
    }
}

#[cfg(kani)]
unsafe fn never_buffered(_: *mut ObjHeader) {
    panic!("a fixture was released or entered the suspect list");
}

fn publish_pair(already_shared: bool) {
    let mut leaf = Link::new(&PUBLIC, core::ptr::null_mut());
    if already_shared {
        leaf.header.count.store(-2, Ordering::Relaxed);
    }
    let mut parent = Link::new(&CONTAINER, (&raw mut leaf).cast());
    // A second client holds the container. The one physical child field
    // still accounts for exactly one incoming edge.
    parent.header.count.store(2, Ordering::Relaxed);
    // SAFETY: All local objects are held here and the one shared leaf,
    // if present, stays alive. Neither descriptor reads other storage.
    unsafe { rt_make_shared((&raw mut parent).cast()) };
    assert!(parent.word() == -2, "publish every claim on the root");
    assert!(
        leaf.word() == if already_shared { -2 } else { -1 },
        "publish a local child and preserve an already shared count"
    );
    #[cfg(kani)]
    {
        kani::cover!(!already_shared && leaf.word() == -1, "publish a child");
        kani::cover!(already_shared && leaf.word() == -2, "skip a shared child");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
pub(super) fn proof_publication_graph() {
    #[cfg(kani)]
    publish_pair(kani::any());
    #[cfg(not(kani))]
    {
        publish_pair(false);
        publish_pair(true);
    }
}

static ROOT: TypeDesc = descriptor(
    4,
    TypeFlags::IS_ACTOR
        .union(TypeFlags::SHAREABLE)
        .union(TypeFlags::CAN_CYCLE),
);

#[cfg(kani)]
static ENTERED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(kani)]
unsafe fn enter_after_all(obj: *mut ObjHeader) -> bool {
    // SAFETY: The fixture keeps both objects and the field.
    let child = unsafe { (*obj.cast::<Link>()).child };
    if !child.is_null() {
        // SAFETY: As above.
        let word = unsafe { (*child).raw_count_word(Ordering::Acquire) };
        assert!(
            word < 0,
            "a root enters after all that it leads to is shared"
        );
    }
    ENTERED.fetch_add(1, Ordering::Relaxed);
    true
}

/// A root that leads to another object. Publication meets the owner first, so
/// that must not enter at once.
fn publish_roots(child_is_root: bool) {
    // No search may look at these objects on the stack.
    #[cfg(not(kani))]
    let _right = crate::arc::actors::scan();
    let mut child = Link::new(
        if child_is_root { &ROOT } else { &PUBLIC },
        core::ptr::null_mut(),
    );
    let mut owner = Link::new(&ROOT, (&raw mut child).cast());
    // SAFETY: Both objects are held here, and outlive their entries.
    unsafe { rt_make_shared((&raw mut owner).cast()) };
    assert!(owner.word() == -1 && child.word() == -1);
    #[cfg(kani)]
    {
        assert!(
            ENTERED.load(Ordering::Relaxed) == 1 + usize::from(child_is_root),
            "publication lists every root once"
        );
        kani::cover!(child_is_root, "two roots in one graph");
        kani::cover!(!child_is_root, "a root that leads to a class");
    }
    #[cfg(not(kani))]
    for (link, is_root) in [(&mut owner, true), (&mut child, child_is_root)] {
        // SAFETY: Nobody uses these objects any more.
        let entry = unsafe { crate::arc::actors::roots::leave((&raw mut *link).cast()) };
        assert!(entry.is_some() == is_root);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::arc::actors::roots::enter, enter_after_all))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
pub(super) fn proof_publication_roots() {
    #[cfg(kani)]
    if kani::any() {
        publish_roots(true);
    } else {
        publish_roots(false);
    }
    #[cfg(not(kani))]
    for child_is_root in [false, true] {
        publish_roots(child_is_root);
    }
}

#[cfg(not(kani))]
fn transfer_pair(private_child: bool) {
    let mut leaf = Link::new(
        if private_child { &PRIVATE } else { &PUBLIC },
        core::ptr::null_mut(),
    );
    let mut parent = Link::new(&CONTAINER, (&raw mut leaf).cast());
    // SAFETY: The transfer covers this entire graph. Both fixtures stay
    // exclusively owned for the duration of the call.
    unsafe { rt_make_shared_leaves((&raw mut parent).cast()) };
    let expected = if private_child { 1 } else { -1 };
    assert!(leaf.word() == expected, "keep only the private class local");
    assert!(
        parent.word() == expected,
        "an anonymous container follows the privacy of its child"
    );
}

fn transfer_class(private: bool) {
    let mut leaf = Link::new(
        if private { &PRIVATE } else { &PUBLIC },
        core::ptr::null_mut(),
    );
    // SAFETY: The caller owns the only claim on an initialized class with
    // no descendants and transfers it without touching another task.
    unsafe { rt_make_shared_leaves((&raw mut leaf).cast()) };
    assert!(
        leaf.word() == if private { 1 } else { -1 },
        "transfer promotes only a shareable class"
    );
    #[cfg(kani)]
    {
        kani::cover!(private && leaf.word() == 1, "retain a private class");
        kani::cover!(!private && leaf.word() == -1, "share an immutable class");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
pub(super) fn proof_publication_transfer() {
    #[cfg(kani)]
    transfer_class(kani::any());
    #[cfg(not(kani))]
    for private in [false, true] {
        transfer_class(private);
        transfer_pair(private);
    }
}

/// The claim that an edit needs, for every state of the header.
fn edit_claim(word: isize, shareable: bool, counted: bool, borrows: usize, buffered: bool) {
    let desc = if shareable { &PUBLIC } else { &CONTAINER };
    let mut buffer = BufferHeader::new_local(desc, 0, 0);
    buffer.header.count.store(word, Ordering::Relaxed);
    buffer.header.set_buffered(buffered);
    buffer.foreign_borrows.store(borrows, Ordering::Relaxed);
    // SAFETY: This frame owns the buffer, which holds nothing.
    let edits = unsafe { try_edit_unique_cow_buffer(&raw mut buffer, counted) };
    let after = buffer.header.raw_count_word(Ordering::Acquire);
    assert!(
        edits == ((word == 1 || word == -1) && borrows == 0 && !buffered),
        "edit only with the one claim, without a mark or a borrow"
    );
    if edits && !(word == -1 && shareable && counted) {
        assert!(
            after == 1,
            "an edited buffer that does not stay shared is local"
        );
    } else {
        assert!(after == word, "leave every other count as it is");
    }
    #[cfg(kani)]
    {
        kani::cover!(edits && after == -1, "edit a shared buffer");
        kani::cover!(
            edits && word == -1 && after == 1,
            "demote a buffer without children"
        );
        kani::cover!(!edits && word < -1, "refuse several claims or a mark");
        kani::cover!(
            !edits && word == -1 && borrows > 0,
            "refuse a borrowed buffer"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_shared_edit_claim() {
    #[cfg(kani)]
    {
        let word: isize = kani::any();
        kani::assume(word != 0);
        edit_claim(word, kani::any(), kani::any(), kani::any(), kani::any());
    }
    #[cfg(not(kani))]
    for word in [1, 2, -1, -2, -1 - (1 << 62)] {
        for bits in 0..16 {
            let bit = |at: usize| bits >> at & 1 == 1;
            edit_claim(word, bit(0), bit(1), usize::from(bit(2)), bit(3));
        }
    }
}

/// A new child of a shared buffer is shared before the write, and a buffer
/// that takes over the children of a shared one becomes shared itself.
fn share_before_write(buffer_word: isize, child_word: isize) {
    let mut leaf = Link::new(&LEAF, core::ptr::null_mut());
    leaf.header.count.store(child_word, Ordering::Relaxed);
    let child: *mut ObjHeader = (&raw mut leaf).cast();
    let mut old = BufferHeader::new_local(&PUBLIC, 0, 0);
    old.header.count.store(buffer_word, Ordering::Relaxed);
    let mut next = BufferHeader::new_local(&PUBLIC, 0, 0);
    let ops = array_elem_ops_rc();
    let slot = (&raw const child).cast::<u8>();
    // SAFETY: This frame owns both buffers and the child, and `slot` holds
    // the pointer to it.
    unsafe {
        share_child(&raw mut old, slot, &ops);
        assert!(
            admits_child(&raw const old, slot, &ops),
            "the child is ready"
        );
        keep_mode(&raw const old, &raw mut next);
    }
    let shares = buffer_word < 0 && child_word > 0;
    let expected = if shares { -child_word } else { child_word };
    assert!(
        leaf.word() == expected,
        "share a new child of a shared buffer"
    );
    let mode = next.header.raw_count_word(Ordering::Acquire);
    assert!(
        mode == if buffer_word < 0 { -1 } else { 1 },
        "a larger buffer keeps the mode"
    );
    #[cfg(kani)]
    {
        kani::cover!(shares && leaf.word() < 0, "share a child");
        kani::cover!(buffer_word > 0 && leaf.word() > 0, "keep a child private");
        kani::cover!(mode == -1, "grow a shared buffer");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, never_buffered)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, never_buffered)
)]
pub(super) fn proof_shared_edit_child() {
    #[cfg(kani)]
    {
        let (buffer, child): (isize, isize) = (kani::any(), kani::any());
        kani::assume(buffer == 1 || buffer == -1);
        // The contract of `publish` allows live counts only.
        kani::assume(child != 0 && child.unsigned_abs() <= finch_abi::MAX_STRONG_COUNT);
        share_before_write(buffer, child);
    }
    #[cfg(not(kani))]
    for buffer in [1, -1] {
        for child in [1, 3, -1, -3] {
            share_before_write(buffer, child);
        }
    }
}

// Exercise the same reverse edges as the traversal independently of the
// raw-pointer walk. A class can be reached before or after its container.
fn check_ancestor(private: bool, owner_first: bool) {
    use crate::arc::publication::Privacy;

    let mut plan = Privacy::new();
    // Addresses are opaque keys to the reverse lookup. No dereference
    // takes place here. Discovery separately checks real pointers.
    let child = 1;
    let owner = 2;
    let flags = if private { PRIVATE.flags } else { PUBLIC.flags };
    if owner_first {
        plan.record(owner, CONTAINER.flags, [child]);
    }
    plan.record(child, flags, []);
    if !owner_first {
        plan.record(owner, CONTAINER.flags, [child]);
    }
    let local = plan.ancestors();
    assert!(
        local.contains(&child) == private,
        "preserve exactly the private classes"
    );
    assert!(
        local.contains(&owner) == private,
        "containers inherit privacy through their child"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            local.contains(&owner) == private,
            "the container follows its child"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_publication_ancestors() {
    check_ancestor(true, true);
}

#[cfg_attr(kani, kani::proof)]
// The seeded private-class regression walks both links. Bound that path
// too so a failure must reach the privacy assertion.
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_publication_shared_leaves() {
    check_ancestor(false, false);
}

#[cfg(kani)]
static ENDED: core::sync::atomic::AtomicPtr<ObjHeader> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[cfg(kani)]
unsafe fn end_on_stack(obj: *mut ObjHeader) {
    assert!(ENDED.load(Ordering::Relaxed).is_null(), "end one copy once");
    ENDED.store(obj, Ordering::Relaxed);
}

/// A constant with one part. The part can be a constant itself, and another
/// task can have filled the slot.
fn keep_constant(part_is_kept: bool, overtaken: bool) {
    use crate::arc::constant::rt_constant_keep;
    use core::sync::atomic::AtomicPtr;
    use finch_abi::UNCOUNTED;

    let mut part = Link::new(&LEAF, core::ptr::null_mut());
    if part_is_kept {
        part.header.count.store(UNCOUNTED, Ordering::Relaxed);
    }
    let mut whole = Link::new(&CONTAINER, (&raw mut part).cast());
    let whole_ptr = (&raw mut whole).cast::<ObjHeader>();
    let mut other = Link::new(&LEAF, core::ptr::null_mut());
    other.header.count.store(UNCOUNTED, Ordering::Relaxed);
    let other_ptr = (&raw mut other).cast::<ObjHeader>();
    let slot = AtomicPtr::new(if overtaken {
        other_ptr
    } else {
        core::ptr::null_mut()
    });
    // SAFETY: This passes the only claim on `whole`. The objects and the slot
    // stay on this stack frame until the checks end.
    unsafe { rt_constant_keep(&slot, whole_ptr) };
    let kept = slot.load(Ordering::Acquire);
    if overtaken {
        assert!(kept == other_ptr, "the first constant stays");
        assert!(
            part.word() == if part_is_kept { UNCOUNTED } else { -1 },
            "the second copy gets its counts back"
        );
    } else {
        assert!(kept == whole_ptr, "everybody finds the constant");
        assert!(whole.word() == UNCOUNTED, "nobody counts a constant");
        assert!(part.word() == UNCOUNTED, "nobody counts its parts");
    }
    assert!(other.word() == UNCOUNTED);
    #[cfg(kani)]
    {
        let ended = ENDED.load(Ordering::Relaxed);
        assert!(
            ended
                == if overtaken {
                    whole_ptr
                } else {
                    core::ptr::null_mut()
                },
            "only a second copy ends"
        );
        kani::cover!(overtaken && !part_is_kept, "a second copy goes away");
        kani::cover!(
            overtaken && part_is_kept,
            "a second copy with a constant in it"
        );
        kani::cover!(!overtaken && !part_is_kept, "a new constant");
        kani::cover!(
            !overtaken && part_is_kept,
            "a constant with a constant in it"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
// Two objects, so each walk ends in its third round. One round more takes
// 27 GB of memory instead of 6, which the machines of CI do not have.
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, end_on_stack)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, never_buffered)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, never_buffered)
)]
pub(super) fn proof_constant_publication() {
    #[cfg(kani)]
    keep_constant(kani::any(), kani::any());
    // The tests of `arc::constant` end a second copy on the heap.
    #[cfg(not(kani))]
    for part_is_kept in [false, true] {
        keep_constant(part_is_kept, false);
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_constant_publication();
    proof_publication_graph();
    proof_publication_roots();
    proof_publication_transfer();
    proof_shared_edit_claim();
    proof_shared_edit_child();
    proof_publication_ancestors();
    proof_publication_shared_leaves();
    check_ancestor(true, false);
    check_ancestor(false, true);
}
