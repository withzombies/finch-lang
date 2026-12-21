//! Convert a native descriptor result into one RAII owner. Keep the
//! unchecked conversion here so fd zero and negative errors behave alike
//! in file, socket and ring paths.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};

/// # Safety
/// A nonnegative result must transfer unique close responsibility for a
/// freshly opened descriptor. Never pass a borrowed fd, a byte count or a
/// replay of a completion. This ownership fact is owed by the OS boundary.
/// Kani checks which values acquire ownership and the descriptor identity.
// SAFETY: The caller transfers a fresh descriptor on success.
// KANI: proof_descriptor_ownership
#[inline]
#[cfg_attr(kani, kani::ensures(|out| out.as_ref().map(std::os::fd::AsRawFd::as_raw_fd) == (result >= 0).then_some(result)))]
pub(crate) unsafe fn take_new(result: RawFd) -> Option<OwnedFd> {
    if result < 0 {
        return None;
    }
    // SAFETY: The caller owns this successful result. Transfer it once.
    // KANI: proof_descriptor_ownership
    Some(unsafe { OwnedFd::from_raw_fd(result) })
}
