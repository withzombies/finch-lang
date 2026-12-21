//! Borrowed input buffers and owned copies for Finch native calls.

use core::mem::MaybeUninit;
use finch_abi::{BufferHeader, ObjHeader};

use crate::collections::array::{
    ARRAY_ACYCLIC_TYPE_ID, ARRAY_CYCLIC_TYPE_ID, array_elem_ptr, array_meta_ptr,
};
use crate::collections::string::{STRING_TYPE_ID, string_as_str};

/// A borrowed input. Its lifetime is bounded by the local ABI argument slot.
/// The caller guarantees that the underlying buffer stays live.
#[derive(Clone, Copy)]
pub(crate) struct Input<'call>(&'call *const ObjHeader);

enum View<'call> {
    String(&'call str),
    Bytes(&'call [u8]),
}

impl<'call> Input<'call> {
    /// # Safety
    /// For the duration of this borrow a non-null handle must be a live,
    /// immutable Finch string or array. For byte-sized elements every byte
    /// below len must be initialized. Multiple arguments may alias.
    // SAFETY: The caller maintains the backing buffer for the slot's borrow.
    // KANI: proof_battery_input_adapter
    pub(crate) unsafe fn from_slot(slot: &'call *const ObjHeader) -> Self {
        Self(slot)
    }

    #[inline]
    fn view(self) -> View<'call> {
        let bh = (*self.0).cast::<BufferHeader>();
        if bh.is_null() {
            return View::Bytes(&[]);
        }
        // SAFETY: from_slot requires a live buffer header for the entire borrow.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        let (type_id, len) = unsafe { ((*bh).header.desc().type_id, (*bh).len) };
        if type_id == STRING_TYPE_ID {
            // SAFETY: Finch validates strings on construction. The caller keeps
            // the storage immutable and live until the view is no longer used.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            return View::String(unsafe { string_as_str(bh) });
        }
        if len == 0 || !matches!(type_id, ARRAY_ACYCLIC_TYPE_ID | ARRAY_CYCLIC_TYPE_ID) {
            return View::Bytes(&[]);
        }
        // SAFETY: All array descriptors have ArrayMeta following BufferHeader.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        let meta = unsafe { *array_meta_ptr(bh.cast_mut()) };
        if meta.ops.elem_size != 1 {
            return View::Bytes(&[]);
        }
        // SAFETY: This array has len initialized bytes starting at element 0.
        // A shared view cannot outlive the borrow or write to the array.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        View::Bytes(unsafe {
            let data = array_elem_ptr(bh.cast_mut(), &meta, 0).cast_const();
            core::slice::from_raw_parts(data, len)
        })
    }

    #[inline]
    pub(crate) fn bytes(self) -> &'call [u8] {
        match self.view() {
            View::String(s) => s.as_bytes(),
            View::Bytes(b) => b,
        }
    }

    #[inline]
    pub(crate) fn text(self) -> Result<&'call str, core::str::Utf8Error> {
        match self.view() {
            View::String(s) => Ok(s),
            View::Bytes(b) => core::str::from_utf8(b),
        }
    }

    pub(crate) fn checked_text(self) -> Result<&'call str, &'static str> {
        self.text().map_err(|_| "invalid UTF-8 in string handle")
    }

    pub(crate) fn owned_text(self) -> Result<String, &'static str> {
        self.checked_text().map(str::to_owned)
    }
}

/// Borrow a validated Finch string for this call. The slot is local to
/// the ABI adapter. A detached job must take an owned copy before leaving.
///
/// # Safety
/// `slot` holds null or a live, immutable Finch string for this borrow.
// SAFETY: The adapter limits the returned view to its caller-owned slot.
// KANI: proof_finch_io_string_and_error_encoding
pub(crate) unsafe fn borrow_finch_string(slot: &*const BufferHeader) -> &str {
    // SAFETY: The caller supplies a validated string for the slot's lifetime.
    // KANI: proof_finch_io_string_and_error_encoding
    unsafe { string_as_str(*slot) }
}

/// Borrow an optional ABI destination without reading uninitialized bytes.
/// Tie the borrow to the argument slot, as for [`Input`].
///
/// # Safety
/// A non-null output must be aligned and exclusively writable for one T
/// for this borrow. The local argument slot must not overlap the output.
// KANI: proof_foreign_destination_contract
#[inline]
#[cfg_attr(kani, kani::requires((*out).is_null() || kani::mem::can_write(*out)))]
#[cfg_attr(kani, kani::ensures(|dest| crate::kani_proofs::foreign_slots::same_destination(
    old(*out), dest
)))]
pub(crate) unsafe fn output_slot<T>(out: &mut *mut T) -> Option<&mut MaybeUninit<T>> {
    // SAFETY: The caller lends exclusive storage or null. MaybeUninit
    // permits previously unwritten slots and has the same layout as T.
    // KANI: proof_foreign_destination_contract
    unsafe { (*out).cast::<MaybeUninit<T>>().as_mut() }
}

/// Produce a result only when someone can receive it. Read and validate
/// input first. Only the allocation of the owned result may be skipped.
///
/// # Safety
/// A non-null output must be aligned and exclusively writable for one T
/// throughout this call. The producer must not access that destination.
// KANI: proof_foreign_buffer_delivery
#[inline]
#[cfg_attr(kani, kani::requires(out.is_null() || kani::mem::can_write(out)))]
pub(crate) unsafe fn write_out_slot_with<T: Copy>(mut out: *mut T, produce: impl FnOnce() -> T) {
    // SAFETY: The local argument keeps the output borrow within this call.
    // KANI: proof_foreign_buffer_delivery
    if let Some(slot) = unsafe { output_slot(&mut out) } {
        slot.write(produce());
    }
}

/// Write a scalar or handle to an optional ABI result slot.
/// For a new owned result, check for a receiver first or use
/// [`write_out_slot_with`] to avoid losing its claim.
///
/// # Safety
/// A non-null output must be aligned and writable for one T. The caller
/// is responsible for any handle ownership transferred via the slot.
// KANI: proof_foreign_buffer_delivery
#[inline]
#[cfg_attr(kani, kani::requires(out.is_null() || kani::mem::can_write(out)))]
pub(crate) unsafe fn write_out_slot<T: Copy>(out: *mut T, value: T) {
    // SAFETY: The value is already available and cannot access the slot.
    // KANI: proof_foreign_buffer_delivery
    unsafe { write_out_slot_with(out, || value) };
}
