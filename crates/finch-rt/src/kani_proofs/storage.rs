//! Check the layout selected by the deallocator against the descriptors
//! the allocators install. One layout can have several ownership variants.
use crate::collections::{
    array::{ARRAY_ACYCLIC_DESC, ARRAY_CYCLIC_DESC},
    dict::DICT_TYPE_DESC,
    set::SET_TYPE_DESC,
    storage::{Storage, for_descriptor},
    string::STRING_TYPE_DESC,
};

pub(crate) fn matches_descriptor(id: u64, result: Option<Storage>) -> bool {
    let array = id == ARRAY_ACYCLIC_DESC.type_id || id == ARRAY_CYCLIC_DESC.type_id;
    (result == Some(Storage::Array)) == array
        && (result == Some(Storage::Dictionary)) == (id == DICT_TYPE_DESC.type_id)
        && (result == Some(Storage::Set)) == (id == SET_TYPE_DESC.type_id)
        && (result == Some(Storage::String)) == (id == STRING_TYPE_DESC.type_id)
}

fn check(desc: &finch_abi::TypeDesc) {
    let id = desc.type_id;
    let selected = for_descriptor(desc);
    assert!(
        matches_descriptor(id, selected),
        "dispatch by allocation layout"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            selected == Some(Storage::Array) && id == ARRAY_CYCLIC_DESC.type_id,
            "cyclic array"
        );
        kani::cover!(
            selected == Some(Storage::Array) && id == ARRAY_ACYCLIC_DESC.type_id,
            "acyclic array"
        );
        kani::cover!(selected == Some(Storage::Dictionary), "dictionary");
        kani::cover!(selected == Some(Storage::Set), "set");
        kani::cover!(selected == Some(Storage::String), "string");
        kani::cover!(selected.is_none(), "unknown descriptor");
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::storage::for_descriptor)
)]
pub(super) fn proof_buffer_storage_contract() {
    #[cfg(kani)]
    // Vary the storage key independently from ownership metadata. There
    // are no payload reads or calls through descriptor hooks in selection.
    check(&finch_abi::TypeDesc {
        type_id: kani::any(),
        flags: if kani::any() {
            ARRAY_CYCLIC_DESC.flags
        } else {
            SET_TYPE_DESC.flags
        },
        ..STRING_TYPE_DESC
    });
    #[cfg(not(kani))]
    for desc in [
        ARRAY_ACYCLIC_DESC,
        ARRAY_CYCLIC_DESC,
        DICT_TYPE_DESC,
        SET_TYPE_DESC,
        STRING_TYPE_DESC,
        finch_abi::TypeDesc {
            type_id: 0,
            ..STRING_TYPE_DESC
        },
        finch_abi::TypeDesc {
            type_id: u64::MAX,
            ..STRING_TYPE_DESC
        },
    ] {
        check(&desc);
    }
}
