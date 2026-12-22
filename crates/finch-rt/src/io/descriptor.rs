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

/// For a raw poller request the caller owns the descriptor during submission.
/// F_DUPFD_CLOEXEC checks it in the kernel without manufacturing a Rust
/// borrow from an arbitrary (possibly invalid) integer.
#[cfg(target_os = "linux")]
pub(crate) fn duplicate(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC takes an integer minimum and no pointers.
    // KANI: proof_descriptor_ownership
    let result = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    // SAFETY: A successful duplication gives us a new owned descriptor.
    // KANI: proof_descriptor_ownership
    unsafe { take_new(result) }.ok_or_else(std::io::Error::last_os_error)
}
