//! A buffer can itself be part of a cycle through any stored element.
//! Whether a transferred buffer must be promoted is a separate decision.

use finch_abi::collections::ElementOwnership;
use finch_abi::{TypeDesc, TypeFlags};

pub(super) const CYCLIC_FLAGS: TypeFlags = TypeFlags::VARIABLE_SIZE
    .union(TypeFlags::CAN_CYCLE)
    .union(TypeFlags::REACHES_CYCLE);

/// Ownership variants of a buffer have the same layout and storage-only
/// cleanup hook. Keep the storage IDs used by the native buffer adapters.
pub(super) struct BufferDescriptors {
    shared: &'static TypeDesc,
    private: TypeDesc,
    cyclic: &'static TypeDesc,
    shared_cyclic: TypeDesc,
}

impl BufferDescriptors {
    pub(super) const fn new(shared: &'static TypeDesc, cyclic: &'static TypeDesc) -> Self {
        Self {
            shared,
            private: TypeDesc {
                flags: TypeFlags::VARIABLE_SIZE,
                ..*shared
            },
            cyclic,
            shared_cyclic: TypeDesc {
                flags: CYCLIC_FLAGS.union(TypeFlags::SHAREABLE),
                ..*cyclic
            },
        }
    }

    pub(super) fn select(&'static self, ownership: ElementOwnership) -> &'static TypeDesc {
        match (ownership.is_send, ownership.reaches_cycle) {
            (true, false) => self.shared,
            (false, false) => &self.private,
            (false, true) => self.cyclic,
            (true, true) => &self.shared_cyclic,
        }
    }
}
