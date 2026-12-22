//! Select a storage-only operation by the layout's stable buffer ID.
//! A collector has already consumed the edges. Running a normal field
//! destructor again would release those claims twice.

use super::{array, dict, set, string};

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(crate) enum Storage {
    Array,
    Dictionary,
    Set,
    String,
    #[cfg(all(feature = "kani-check", not(kani)))]
    Probe,
}

/// Ownership flags can change while the backing allocation stays the
/// same. All descriptors for a given layout share its storage operation.
#[cfg_attr(kani, kani::ensures(|result: &Option<Storage>| crate::kani_proofs::storage::matches_descriptor(desc.type_id, *result)))]
pub(crate) fn for_descriptor(desc: &finch_abi::TypeDesc) -> Option<Storage> {
    match desc.type_id {
        array::ARRAY_ACYCLIC_TYPE_ID | array::ARRAY_CYCLIC_TYPE_ID => Some(Storage::Array),
        dict::DICT_TYPE_ID => Some(Storage::Dictionary),
        set::SET_TYPE_ID => Some(Storage::Set),
        string::STRING_TYPE_ID => Some(Storage::String),
        #[cfg(all(feature = "kani-check", not(kani)))]
        crate::kani_proofs::retire::PROBE_STORAGE_ID => Some(Storage::Probe),
        _ => None,
    }
}
