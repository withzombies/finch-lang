//! Decide where a `par let` initializer runs before asking a pool.

use finch_abi::tbb::SiblingAdmission;

/// What the parent knows at the launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    /// The parent has a cancellation it has not handled yet.
    pub(crate) cancelled: bool,
    /// Cleanup is running. Its children keep their own cancellation state.
    pub(crate) masked: bool,
    /// An ambient pool has a finite number of slots.
    pub(crate) bounded: bool,
    /// The compiler proved that the parent waits for this child at once.
    pub(crate) parent_waits: bool,
}

/// `None` leaves the decision to the pool, which may have to wait for a slot.
#[cfg_attr(kani, kani::ensures(|out: &Option<SiblingAdmission>| {
    let inline = *out == Some(SiblingAdmission::Inline);
    (*out == Some(SiblingAdmission::Cancelled)) == at.cancelled
        && out.is_none() == (at.bounded && !at.cancelled)
        && inline == (at.parent_waits && !at.masked && !at.bounded && !at.cancelled)
}))]
pub(crate) fn admit(at: Launch) -> Option<SiblingAdmission> {
    if at.cancelled {
        Some(SiblingAdmission::Cancelled)
    } else if at.bounded {
        None
    } else if at.parent_waits && !at.masked {
        Some(SiblingAdmission::Inline)
    } else {
        Some(SiblingAdmission::Spawn)
    }
}
