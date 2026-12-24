//! The caller keeps one reference. Any path that consumes it is a proof
//! failure, even if the allocation would otherwise still look valid.

use core::sync::atomic::Ordering;
use finch_abi::{BufferHeader, ObjHeader, TypeDesc, TypeFlags};

use crate::arc::obj_claim::Claim;
use crate::collections::string::{STRING_TYPE_DESC, StringGraphemeCursor};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

static PLAIN: TypeDesc = TypeDesc {
    type_id: 0x434c_4149_4d00_0001,
    size: core::mem::size_of::<ObjHeader>(),
    align: core::mem::align_of::<ObjHeader>(),
    payload_offset: core::mem::size_of::<ObjHeader>(),
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

#[cfg(kani)]
unsafe fn unexpected_final(_: *mut ObjHeader) {
    assert!(false, "an independent caller claim is still live");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_arc_claim_handoffs() {
    let shared = kani::any::<bool>();
    let present = kani::any::<bool>();
    let leaf = kani::any::<bool>();
    let transfer_first = kani::any::<bool>();
    if leaf {
        round_trip::<true>(present, shared, transfer_first);
    } else {
        round_trip::<false>(present, shared, transfer_first);
    }
    #[cfg(kani)]
    {
        kani::cover!(!present, "empty environment");
        kani::cover!(present && !shared && leaf, "local acyclic object");
        kani::cover!(present && shared && leaf, "shared acyclic object");
        kani::cover!(present && !shared && !leaf, "general local release");
        kani::cover!(present && shared && !leaf, "general shared release");
        kani::cover!(present && transfer_first, "transfer the original");
        kani::cover!(present && !transfer_first, "transfer the clone");
    }
}

fn round_trip<const LEAF: bool>(present: bool, shared: bool, transfer_first: bool) {
    let header = if shared {
        ObjHeader::new_shared(&PLAIN)
    } else {
        ObjHeader::new_local(&PLAIN)
    };
    let raw = if present {
        (&raw const header).cast_mut()
    } else {
        core::ptr::null_mut()
    };
    let sign = if shared { -1 } else { 1 };
    let extra = isize::from(present);

    // SAFETY: The header remains live under the caller's independent claim.
    // PLAIN has no outgoing references, so either destructor policy is valid.
    let original = unsafe { Claim::<LEAF>::retain(raw) };
    assert_eq!(original.as_ptr(), raw);
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign * (1 + extra),
        "retaining a borrowed claim must add exactly one"
    );
    let second = original.clone();
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign * (1 + 2 * extra),
        "cloning a guard must create an independent claim"
    );

    let (send, stay) = if transfer_first {
        (original, second)
    } else {
        (second, original)
    };
    let sent = send.into_raw();
    assert_eq!(sent, raw);
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign * (1 + 2 * extra),
        "export must transfer without releasing"
    );
    drop(stay);
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign * (1 + extra),
        "dropping the sibling must preserve the exported claim"
    );
    // SAFETY: `sent` was transferred by this exact guard and has not been adopted.
    let received = unsafe { Claim::<LEAF>::take(sent) };
    assert_eq!(received.as_ptr(), raw);
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign * (1 + extra),
        "adoption must preserve the number of claims"
    );
    drop(received);
    assert!(
        header.raw_count_word(Ordering::Relaxed) == sign,
        "the independent caller claim must be the only survivor"
    );
}

/// A cursor over a nonempty string keeps a separate reference even before
/// the first pull. Native tests also execute Unicode segmentation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_cursor_claim() {
    let present = kani::any::<bool>();
    // The cursors only borrow and retain. Keep the caller's storage live
    // on the stack so the result is independent of the allocation model.
    #[repr(C)]
    struct OneByte {
        header: BufferHeader,
        bytes: [u8; 2],
    }
    let storage = OneByte {
        header: BufferHeader::new_local(&STRING_TYPE_DESC, 1, 1),
        bytes: [b'x', 0],
    };
    let raw = if present {
        (&raw const storage).cast::<BufferHeader>().cast_mut()
    } else {
        core::ptr::null_mut()
    };
    assert_eq!(raw.is_null(), !present);
    // SAFETY: The original string remains live until both cursors drop.
    unsafe {
        let first = StringGraphemeCursor::new(raw);
        let second = StringGraphemeCursor::new(raw);
        if present {
            assert!(
                (*raw).header.raw_count_word(Ordering::Relaxed) == 3,
                "two string cursors must hold their own claims"
            );
        }
        drop(first);
        if present {
            assert!(
                (*raw).header.raw_count_word(Ordering::Relaxed) == 2,
                "dropping one string cursor must keep the other alive"
            );
        }
        drop(second);
        if present {
            assert!(
                (*raw).header.raw_count_word(Ordering::Relaxed) == 1,
                "dropping both cursors must preserve the caller's claim"
            );
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(present, "both cursors released");
        kani::cover!(!present, "empty string cursor");
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_arc_claim_handoffs();
    proof_string_cursor_claim();
    for shared in [true, false] {
        for transfer_first in [true, false] {
            round_trip::<true>(true, shared, transfer_first);
            round_trip::<false>(true, shared, transfer_first);
        }
    }
}
