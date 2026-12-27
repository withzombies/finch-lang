//! C entry points that borrow Finch buffers for one call.
//!
//! Each argument slot lives on the adapter's stack. Safe handlers cannot
//! return a borrow of a slot, extend it to 'static, or mutate the buffer.
//! A handler that hands work off to the OS takes an owned copy first.

pub(crate) use crate::ffi::Input;
use finch_abi::ObjHeader;

// What a native function receives and returns, in the words of the compiler.
// C sees an integer or a pointer. The generator of the compiler's table reads
// these names, so a native function has to use them for every such value.

/// A `Bool`, 0 or 1.
pub type Flag = u8;
/// 1 if the values that follow are there. A function that returns it has an
/// optional result in its output slots. As an argument or as the first slot
/// it makes an optional of what follows it.
pub type Present = u8;
/// 0 if the output slots hold the result, or else the code of the failure.
pub type Failed = u8;
/// An owned `String` for the caller.
pub type NewText = *mut ObjHeader;
/// An owned `[UInt8]` for the caller.
pub type NewBytes = *mut ObjHeader;
/// An owned `[UInt16]` for the caller.
pub type NewUtf16Units = *mut ObjHeader;
/// A `[UInt8]` of the caller that the function may change if it has one owner.
pub type ExclusiveBytes = *mut ObjHeader;

/// Initialize one caller-provided C output before validation. A null slot
/// causes the entire operation to stop before allocating any result.
///
/// # Safety
/// A non-null slot must be aligned, writable, and exclusively owned by the
/// caller for the duration of this call. It must not overlap any input.
// SAFETY: The output macro enforces the per-call lifetime and the generated
// caller supplies one disjoint, type-correct slot per result.
// KANI: proof_battery_output_adapter
pub(crate) unsafe fn prepare_slot<T: Copy + Default>(slot: &mut *mut T) -> Option<&mut T> {
    if slot.is_null() {
        return None;
    }
    // SAFETY: The non-null slot is exclusive, writable and correctly aligned.
    // Initialize even when validation of another output fails.
    // KANI: proof_battery_output_adapter
    unsafe {
        slot.write(T::default());
        Some(&mut **slot)
    }
}

// A single raw boundary for the read-only buffer ABIs. Only argument identifiers
// enter the unsafe expression. The handler call is always checked as safe Rust.
// The kind of an argument says its type in Finch and what the handler gets:
//
//   String    text: &str or an error    text_bytes: &[u8]    raw_text: Input
//   [UInt8]   bytes: &[u8]    bytes_text: &str or an error   raw_bytes: Input
//   [UInt16]  units16    [UInt32]  units32    [UnicodeScalar]  scalars
//   Bool      flag       an optional of the next argument  present
//
// An Input lets a handler validate scalars or select a branch before decoding
// or copying a potentially large argument. A semicolon between output slots
// starts the next tuple of a result made of tuples.
// Mark a synchronous, stack-heavy handler with `, worker`. Do not use this
// for any handler that can suspend, call Finch, or invoke user callbacks.
macro_rules! buffer_export {
    ($(#[$doc:meta])* fn $export:ident($($name:ident: $kind:ident),+ $(,)?)
        out($($($out:ident: $out_ty:ty),+);+) -> $ret:ty => $handler:path, $missing:expr;) => {
        $(#[$doc])*
        ///
        /// # Safety
        /// Inputs are null or live Finch buffers or opaque handles of the
        /// declared type. Buffers must remain immutable through this call.
        /// Non-null outputs are exclusive, aligned, writable and disjoint
        /// from one another and the inputs. The caller owns each result.
        // SAFETY: The compiler generates one typed slot per payload field.
        #[unsafe(no_mangle)]
        // KANI: proof_battery_output_adapter
        pub unsafe extern "C" fn $export(
            $($name: $crate::batteries::input::buffer_export!(@raw $kind),)+
            $($(mut $out: *mut $out_ty),+),+
        ) -> $ret {
            // Do this for every slot before checking any of them.
            $($(
                // SAFETY: The caller guarantees a disjoint writable slot or null.
                // KANI: proof_battery_output_adapter
                let $out = unsafe { $crate::batteries::input::prepare_slot(&mut $out) };
            )+)+
            let ($($(Some($out),)+)+) = ($($($out,)+)+) else { return $missing; };
            $handler($($crate::batteries::input::buffer_export!(@get $kind $name),)+ $($($out),+),+)
        }
    };
    ($(#[$doc:meta])* fn $export:ident($($name:ident: $kind:ident),* $(,)?) -> $ret:ty => $handler:path $(, $stack:ident)?;) => {
        $(#[$doc])*
        ///
        /// # Safety
        /// Each pointer must be null or a live Finch string, opaque handle,
        /// or array of the declared unpadded integer or Unicode scalar type.
        /// The caller keeps all objects alive and buffers immutable until return.
        // SAFETY: Each invocation defines one unique C entry point. Its caller
        // maintains the live immutable buffer contract documented above.
        #[unsafe(no_mangle)]
        // KANI: proof_battery_input_adapter
        pub unsafe extern "C" fn $export(
            $($name: $crate::batteries::input::buffer_export!(@raw $kind)),*
        ) -> $ret {
            $crate::batteries::input::buffer_export!(@run $($stack)?;
                $handler($($crate::batteries::input::buffer_export!(@get $kind $name)),*)
            )
        }
    };
    (@run ; $work:expr) => { $work };
    (@run worker; $work:expr) => { $crate::sched::native::on_worker(|| $work) };
    (@raw u8) => { u8 };
    (@raw u64) => { u64 };
    (@raw i64) => { i64 };
    (@raw f64) => { f64 };
    (@raw flag) => { $crate::batteries::input::Flag };
    (@raw present) => { $crate::batteries::input::Present };
    (@raw $kind:ident) => { *const finch_abi::ObjHeader };
    (@get udp $arg:ident) => {{
        // SAFETY: The caller holds a live socket claim through this call.
        // The reference borrows the stack slot and cannot escape.
        // KANI: proof_rt_handle_payload_roundtrip
        unsafe { $crate::arc::rt_handle::borrow_from_slot::<$crate::io::UdpSocket>(
            &$arg, &$crate::io::udp_bridge::UDP,
        ) }
    }};
    (@get u8 $arg:ident) => { $arg };
    (@get u64 $arg:ident) => { $arg };
    (@get i64 $arg:ident) => { $arg };
    (@get f64 $arg:ident) => { $arg };
    (@get flag $arg:ident) => { $arg };
    (@get present $arg:ident) => { $arg };
    (@get bytes $arg:ident) => { $crate::batteries::input::buffer_export!(@get input $arg).bytes() };
    (@get text $arg:ident) => { $crate::batteries::input::buffer_export!(@get input $arg).text() };
    (@get text_bytes $arg:ident) => { $crate::batteries::input::buffer_export!(@get bytes $arg) };
    (@get bytes_text $arg:ident) => { $crate::batteries::input::buffer_export!(@get text $arg) };
    (@get raw_text $arg:ident) => { $crate::batteries::input::buffer_export!(@get input $arg) };
    (@get raw_bytes $arg:ident) => { $crate::batteries::input::buffer_export!(@get input $arg) };
    (@get units16 $arg:ident) => {{
        // SAFETY: The declaration requires an immutable array of UInt16.
        // KANI: proof_unicode_units_adapter
        unsafe { $crate::collections::array::array_bytes(&$arg, 2) }
    }};
    (@get units32 $arg:ident) => {{
        // SAFETY: The declaration requires an immutable array of UInt32
        // or UnicodeScalar, both initialized 32-bit words with no padding.
        // KANI: proof_unicode_units_adapter
        unsafe { $crate::collections::array::array_bytes(&$arg, 4) }
    }};
    (@get scalars $arg:ident) => { $crate::batteries::input::buffer_export!(@get units32 $arg) };
    (@get input $arg:ident) => {{
        // SAFETY: The exported function's caller owns the immutable input for this
        // call. Borrowing the stack slot keeps the view within this function.
        // KANI: proof_battery_input_adapter
        unsafe { $crate::batteries::input::Input::from_slot(&$arg) }
    }};
}

pub(crate) use buffer_export;

#[cfg(test)]
mod tests {
    use super::Input;
    use crate::arc::header::rt_rc_dec;
    use crate::batteries::mem_rt::rt_mem_ct_eq;
    use crate::batteries::wire::alloc_u8_array;
    use crate::batteries_sys::wire_sys::{
        alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle, read_bytes_handle, read_string_handle,
    };
    use crate::collections::string::string_from_str;
    use finch_abi::ObjHeader;

    #[test]
    fn miri_udp_receive_checks_handles_and_initializes_both_return_words() {
        use crate::io::finch_io::{IOERR_CLOSED, IOERR_OTHER};
        use crate::io::{
            rt_finch_udp_buffer, rt_finch_udp_close, rt_finch_udp_dropped, rt_finch_udp_receive,
            rt_finch_udp_receive_many, rt_finch_udp_set_buffer,
        };
        let other = string_from_str("wrong handle").cast::<ObjHeader>();
        // SAFETY: Each input is null or an owned live ARC object. The
        // checked descriptor rejects the string before payload access.
        // Both output words and the error pointer have disjoint storage.
        unsafe {
            for socket in [core::ptr::null(), other.cast_const()] {
                let mut pair = [core::ptr::dangling_mut(); 2];
                let mut err = core::ptr::dangling_mut();
                let status = rt_finch_udp_receive(socket, 1, &mut pair, &mut err);
                assert_eq!(status, IOERR_CLOSED);
                assert!(pair[0].is_null() && pair[1].is_null() && err.is_null());
                let status = rt_finch_udp_receive(socket, 1, &mut pair, core::ptr::null_mut());
                assert_eq!(status, IOERR_OTHER);
                rt_finch_udp_close(socket);
                pair = [core::ptr::dangling_mut(); 2];
                let status = rt_finch_udp_receive_many(socket, 1, &mut pair, &mut err);
                assert_eq!(status, IOERR_CLOSED);
                assert!(pair[0].is_null() && pair[1].is_null() && err.is_null());
                let mut size = 7;
                assert_eq!(
                    rt_finch_udp_dropped(socket, &mut size, &mut err),
                    IOERR_CLOSED
                );
                assert_eq!(
                    rt_finch_udp_buffer(socket, 0, &mut size, &mut err),
                    IOERR_CLOSED
                );
                assert_eq!(
                    rt_finch_udp_set_buffer(socket, 1, 9, &mut size, &mut err),
                    IOERR_CLOSED
                );
                assert!(size == 0 && err.is_null());
                // A size that makes no sense is refused before the socket is used.
                assert_eq!(
                    rt_finch_udp_set_buffer(socket, 1, 0, &mut size, &mut err),
                    IOERR_OTHER
                );
                let why = crate::collections::string::string_as_str(err);
                assert_eq!(
                    why,
                    "a send buffer needs a size from 1 to 2147483647 bytes, not 0"
                );
                rt_rc_dec(err.cast());
            }
            rt_rc_dec(other);
        }
    }

    #[test]
    fn miri_input_borrows_and_owned_copies() {
        let bytes = "A\0é🐦".as_bytes();
        let array = alloc_u8_array_handle(bytes).cast_const();
        let string = string_from_str("A\0é🐦").cast::<ObjHeader>().cast_const();
        let bad = alloc_u8_array(&[0xf0, 0x9f]).cast_const();
        let empty = alloc_u8_array_handle(&[]).cast_const();
        assert!(empty.is_null());
        // SAFETY: The input buffers are immutable and live through all reads.
        // Their independent copies are used after the last reference is released.
        let (copy, text) = unsafe {
            let view = Input::from_slot(&array);
            assert_eq!(view.bytes(), bytes);
            assert_eq!(view.text(), Ok("A\0é🐦"));
            assert_eq!(rt_mem_ct_eq(array, string), 1);
            assert_eq!(rt_mem_ct_eq(array, array), 1);
            assert_eq!(rt_mem_ct_eq(empty, array), 0);
            assert_eq!(rt_mem_ct_eq(empty, empty), 1);
            assert_eq!(Input::from_slot(&empty).text(), Ok(""));
            assert!(Input::from_slot(&bad).text().is_err());
            assert!(read_string_handle(bad).is_err());
            let copy = read_bytes_handle(array);
            let text = read_string_handle(string);
            rt_rc_dec(array.cast_mut());
            rt_rc_dec(string.cast_mut());
            rt_rc_dec(bad.cast_mut());
            (copy, text)
        };
        assert_eq!(copy, bytes);
        assert_eq!(text.as_deref(), Ok("A\0é🐦"));
    }

    #[test]
    fn miri_system_results_share_the_buffer_layout() {
        let cases: [(*mut ObjHeader, &[u8]); 4] = [
            (alloc_ok_wire(&[]), &[1]),
            (alloc_ok_wire(&[0, 0xff]), &[1, 0, 0xff]),
            (alloc_err_wire(7, ""), &[0, 7]),
            (alloc_err_wire(4, "é"), &[0, 4, 0xc3, 0xa9]),
        ];
        for (ptr, expected) in cases {
            assert!(!ptr.is_null());
            // SAFETY: Each call returned one live owned buffer. Read it
            // before consuming its only reference.
            unsafe {
                assert_eq!(read_bytes_handle(ptr), expected);
                rt_rc_dec(ptr);
            }
        }
    }
}
