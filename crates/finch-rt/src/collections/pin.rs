//! Pin a copy-on-write buffer while another language can see its bytes.
//! Pinning rules out reallocation and in-place mutation. The caller
//! separately owns the strong reference that keeps the buffer alive.

use core::marker::PhantomData;
use finch_abi::BufferHeader;

/// A scoped buffer pin. Borrowing a Rust header ties the guard's lifetime
/// to its owner. The guard stays on the thread that created it.
#[must_use = "dropping this guard immediately releases the buffer pin"]
pub struct FfiBorrowGuard<'owner> {
    header: Option<&'owner BufferHeader>,
    local: PhantomData<*const ()>,
}

impl<'owner> FfiBorrowGuard<'owner> {
    /// Hold a pin until this guard is dropped, including on early return.
    ///
    /// ```compile_fail
    /// use finch_abi::BufferHeader;
    /// use finch_rt::ffi::FfiBorrowGuard;
    /// fn escape(header: &BufferHeader) -> FfiBorrowGuard<'static> {
    ///     FfiBorrowGuard::borrow(header)
    /// }
    /// ```
    #[inline]
    pub fn borrow(header: &'owner BufferHeader) -> Self {
        // Acquire before constructing the guard. If an overflowing acquire
        // panics, cleanup must not release somebody else's pin.
        header.acquire_foreign_borrow();
        Self {
            header: Some(header),
            local: PhantomData,
        }
    }

    /// Pin a raw ABI buffer. Null denotes the empty buffer.
    ///
    /// # Safety
    /// A non-null header must be live and readable for `'owner`. Keep
    /// its strong reference and this guard until the foreign call ends.
    #[inline]
    #[cfg_attr(kani, kani::requires(crate::kani_proofs::ffi_and_io::can_pin(header)))]
    // KANI: proof_ffi_borrow_guard_pin_and_release
    pub unsafe fn pin(header: *const BufferHeader) -> Self {
        // SAFETY: The caller lends the live, aligned header for 'owner.
        // KANI: proof_ffi_borrow_guard_pin_and_release
        match unsafe { header.as_ref() } {
            Some(header) => Self::borrow(header),
            None => Self {
                header: None,
                local: PhantomData,
            },
        }
    }
}

#[inline]
fn release(header: Option<&BufferHeader>) {
    if let Some(header) = header {
        header.release_foreign_borrow();
    }
}

impl Drop for FfiBorrowGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        release(self.header);
    }
}

/// Pin a CoW buffer across a foreign call. Null is a no-op.
///
/// # Safety
/// Keep the buffer alive from this call through its matching
/// [`rt_buffer_borrow_unpin`]. A pin does not retain the buffer.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::ffi_and_io::can_pin(buf)))]
// KANI: proof_collections_buffer_borrow_pin_conservation
pub unsafe extern "C" fn rt_buffer_borrow_pin(buf: *mut BufferHeader) {
    // SAFETY: The ABI caller keeps the header live through unpin.
    // KANI: proof_collections_buffer_borrow_pin_conservation
    let pin = unsafe { FfiBorrowGuard::pin(buf) };
    // Transfer this one pin to the caller. Generated code balances it
    // on every exit from the foreign call, including cancellation.
    core::mem::forget(pin);
}

/// Release one caller-owned foreign pin. Null is a no-op.
///
/// # Safety
/// A non-null buffer must still be live. The caller must own one
/// outstanding pin from [`rt_buffer_borrow_pin`] on this exact buffer.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::ffi_and_io::can_unpin(buf)))]
// KANI: proof_collections_buffer_borrow_pin_conservation
pub unsafe extern "C" fn rt_buffer_borrow_unpin(buf: *mut BufferHeader) {
    // SAFETY: The ABI caller still owns both the buffer and the pin.
    // KANI: proof_collections_buffer_borrow_pin_conservation
    release(unsafe { buf.as_ref() });
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::array::ARRAY_ACYCLIC_DESC;
    use core::sync::atomic::Ordering::Acquire;
    use std::sync::Barrier;

    #[test]
    fn readers_pin_concurrently_without_transferring_the_buffer() {
        let header = BufferHeader::new_shared(&ARRAY_ACYCLIC_DESC, 0, 0);
        let entered = Barrier::new(3);
        let leave = Barrier::new(3);
        let snapshot = std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _guard = FfiBorrowGuard::borrow(&header);
                    entered.wait();
                    leave.wait();
                });
            }
            entered.wait();
            let snapshot = (
                header.foreign_borrows.load(Acquire),
                header.is_uniquely_owned(),
                header.header.raw_count_word(Acquire),
            );
            leave.wait();
            snapshot
        });
        assert_eq!(snapshot, (2, false, -1));
        assert_eq!(header.foreign_borrows.load(Acquire), 0);
        assert!(header.is_uniquely_owned());
    }

    #[test]
    fn unwinding_releases_only_a_successfully_acquired_pin() {
        let header = BufferHeader::new_local(&ARRAY_ACYCLIC_DESC, 0, 0);
        {
            let _outer = FfiBorrowGuard::borrow(&header);
            let failed = std::panic::catch_unwind(|| {
                let _inner = FfiBorrowGuard::borrow(&header);
                panic!("foreign adapter failed");
            });
            assert!(failed.is_err());
            assert_eq!(header.foreign_borrows.load(Acquire), 1);
        }
        assert!(header.is_uniquely_owned());
        header
            .foreign_borrows
            .store(usize::MAX, core::sync::atomic::Ordering::Release);
        let overflow = std::panic::catch_unwind(|| FfiBorrowGuard::borrow(&header));
        assert!(overflow.is_err());
        assert_eq!(header.foreign_borrows.load(Acquire), usize::MAX);
    }
}
