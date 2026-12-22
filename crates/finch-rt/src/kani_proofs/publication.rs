//! Exercise the same traversal as a native transfer. Stack fixtures own
//! every claim until the checks finish. No storage can be retired here.

use std::sync::atomic::Ordering;

use finch_abi::{OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};

use crate::arc::header::{rt_make_shared, rt_make_shared_leaves};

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
    panic!("unbuffered fixture entered the suspect list");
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

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_publication_graph();
    proof_publication_transfer();
    proof_publication_ancestors();
    proof_publication_shared_leaves();
    check_ancestor(true, false);
    check_ancestor(false, true);
}
