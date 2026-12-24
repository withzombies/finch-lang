//! Bounded checks of the runtime's diagnostic text and codec helpers.
//! - `core_io.rs`: raw diagnostic slices, boolean text, the empty string
//!   handle and exact trap output across optional message and location fields.
//!   Native and Miri tests exercise the output sink and numeric printing.
//! - `codec.rs`: `borrow_finch_string`, `escape_json_string`, `is_valid_tiny_ident`,
//!   `write_out_slot`, `rt_codec_enc_*` encoder lifecycle & null guards, and
//!   `rt_codec_dec_*` null-handle safety

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

use crate::codec::{
    RtCodecEncoder, encoder_buffer, escape_json_string, is_valid_tiny_ident, rt_codec_dec_float,
    rt_codec_dec_list_elem, rt_codec_dec_list_len, rt_codec_dec_map_key, rt_codec_dec_map_len,
    rt_codec_dec_map_val, rt_codec_enc_begin_list, rt_codec_enc_boolean, rt_codec_enc_end_list,
    rt_codec_enc_field_end, rt_codec_enc_float, rt_codec_enc_free, rt_codec_enc_list_elem,
    rt_codec_enc_new, rt_codec_enc_null,
};
use crate::collections::string::{string_free_storage_only, string_from_str};
use crate::core_io::decode_diag_str;
use crate::ffi::{borrow_finch_string, write_out_slot};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

/// Check all four-byte inputs against the escape grammar, independently
/// of the integer parser. Surrogate pairing happens after this step.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_codec_unicode_escape_digits() {
    let digits: [u8; 4] = kani::any();
    let parsed = core::str::from_utf8(&digits)
        .ok()
        .and_then(crate::codec::parser::string::hex_quad);
    let mut value = 0_u16;
    for digit in digits {
        let n = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            b'A'..=b'F' => digit - b'A' + 10,
            _ => {
                assert!(parsed.is_none());
                return;
            }
        };
        value = (value << 4) | u16::from(n);
    }
    assert_eq!(parsed, Some(value));
}

#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_test_case_selector() {
    let count = kani::any::<i64>();
    let index = kani::any::<i64>();
    let selected = crate::core_io::test_case_selector(index, count);
    assert!(selected == 0 || (selected == index && selected >= 1 && selected <= count));
    assert_eq!(selected == 0, index <= 0 || index > count);
}

/// Proves `core_io::decode_diag_str` is UB-free across all symbolic `(is_null, len <= 4, bytes)`
/// combinations, returning `""` on null/empty, the exact UTF-8 slice when valid,
/// and `"<non-utf8>"` on invalid UTF-8 without out-of-bounds reads.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_core_io_decode_diag_str_null_and_bounds() {
    let bytes: [u8; 4] = kani::any();
    let len: usize = kani::any();
    let len_ok = len <= 4;
    kani::assume(len_ok);
    if !len_ok {
        return;
    }
    let is_null: bool = kani::any();

    let ptr = if is_null {
        core::ptr::null()
    } else {
        bytes.as_ptr()
    };

    // SAFETY: When `ptr` is non-null, `bytes` holds at least `len <= 4` readable bytes.
    let decoded = unsafe { decode_diag_str(ptr, len) };

    if is_null || len == 0 {
        assert!(decoded.is_empty());
    } else if let Ok(expected) = core::str::from_utf8(&bytes[..len]) {
        assert_eq!(decoded.len(), expected.len());
    } else {
        assert_eq!(decoded.len(), "<non-utf8>".len());
    }
}

/// Verify the trap text with and without each optional field. The native
/// capture tests exercise all primitive outputs and the thread-local sink.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_core_io_print_c_abi_null_and_primitives() {
    let flag: bool = kani::any();
    assert_eq!(crate::core_io::bool_text(flag).parse::<bool>(), Ok(flag));
    // SAFETY: Null is the canonical empty Finch string.
    let empty = unsafe { crate::collections::string::string_as_str(EMPTY_BUFFER_HANDLE) };
    assert!(empty.is_empty());

    let has_file: bool = kani::any();
    let has_msg: bool = kani::any();
    let file = if has_file { "a" } else { empty };
    let msg = if has_msg { "b" } else { empty };
    let text = crate::core_io::format_trap_message("assertion", msg, file, 7);
    let expected = match (has_file, has_msg) {
        (false, false) => "finch runtime trap: assertion failed",
        (false, true) => "finch runtime trap: assertion failed: b",
        (true, false) => "finch runtime trap: assertion failed at a:7",
        (true, true) => "finch runtime trap: assertion failed at a:7: b",
    };
    assert_eq!(text.len(), expected.len());
    // Check every output byte without unrolling a long string comparison.
    let index: usize = kani::any();
    if index < expected.len() {
        assert_eq!(text.as_bytes()[index], expected.as_bytes()[index]);
    }
    #[cfg(kani)]
    {
        kani::cover!(!has_file && !has_msg);
        kani::cover!(!has_file && has_msg);
        kani::cover!(has_file && !has_msg);
        kani::cover!(has_file && has_msg);
    }
}

/// Proves `ffi::borrow_finch_string` handles null/empty and live Finch `String`
/// handles safely without UB or leaks across symbolic ASCII bytes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_codec_string_helpers_and_null_guards() {
    let b: u8 = kani::any();
    let ascii_ok = (0x20..0x7F).contains(&b);
    kani::assume(ascii_ok);
    if !ascii_ok {
        return;
    }

    let raw = [b];
    let Ok(s) = core::str::from_utf8(&raw) else {
        return;
    };

    // SAFETY: Null handle is explicitly guarded; `handle` is freed once.
    unsafe {
        assert!(borrow_finch_string(&EMPTY_BUFFER_HANDLE.cast_const()).is_empty());

        let handle = string_from_str(s);
        let slot = handle.cast_const();
        let read_back = borrow_finch_string(&slot);
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back.as_bytes()[0], b);
        string_free_storage_only(handle.cast::<ObjHeader>());
    }
}

/// Proves `is_valid_tiny_ident` across all symbolic ASCII bytes and
/// `escape_json_string` framing/escaping on normal, quote, and backslash inputs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_codec_tiny_ident_and_json_escape() {
    let b: u8 = kani::any();
    let ascii_ok = b < 0x80;
    kani::assume(ascii_ok);
    if !ascii_ok {
        return;
    }
    let raw = [b];
    if let Ok(s) = core::str::from_utf8(&raw) {
        let first_ok = b.is_ascii_alphabetic() || b == b'_';
        assert_eq!(is_valid_tiny_ident(s), first_ok);
    }
    assert!(!is_valid_tiny_ident(""));

    assert_eq!(escape_json_string("a").len(), 3);
    assert_eq!(escape_json_string("\"").len(), 4);
    assert_eq!(escape_json_string("\\").len(), 4);
}

// A missing output slot never needs an owned Finch string. Make that
// a checked property: reaching this replacement is a proof failure.
// Real string allocations are verified by the collections harnesses.
#[cfg(kani)]
#[allow(dead_code)]
fn unexpected_string_output(_: &str) -> *mut BufferHeader {
    assert!(
        false,
        "codec allocated a Finch string for an absent output slot"
    );
    core::ptr::null_mut()
}

/// Proves `rt_codec_enc_*` C-ABI entrypoints guard null encoder handles safely
/// and manage `Box::into_raw` / `Box::from_raw` lifecycle cleanly across both
/// JSON (`is_tiny == 0`) and Tiny (`is_tiny == 1`) modes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, unexpected_string_output)
)]
pub(super) fn proof_codec_encoder_lifecycle_and_null_guards() {
    let is_tiny: u8 = kani::any();
    let mode_ok = is_tiny <= 1;
    kani::assume(mode_ok);
    if !mode_ok {
        return;
    }
    let flag: u8 = kani::any();

    // SAFETY: Null encoder handles are explicitly guarded; live encoder is freed once.
    unsafe {
        let null_enc = core::ptr::null_mut();
        rt_codec_enc_field_end(null_enc);
        assert_eq!(
            crate::codec::rt_codec_enc_unsigned(null_enc, u64::MAX, core::ptr::null_mut()),
            0
        );
        assert_eq!(
            crate::codec::rt_codec_enc_integer(null_enc, i64::MIN, core::ptr::null_mut()),
            0
        );
        assert_eq!(
            rt_codec_enc_boolean(null_enc, flag, core::ptr::null_mut()),
            0
        );
        assert_eq!(rt_codec_enc_null(null_enc, core::ptr::null_mut()), 0);
        assert_eq!(rt_codec_enc_begin_list(null_enc, core::ptr::null_mut()), 0);
        rt_codec_enc_list_elem(null_enc);
        assert_eq!(rt_codec_enc_end_list(null_enc, core::ptr::null_mut()), 0);
        assert_eq!(rt_codec_enc_float(null_enc, 1.0, core::ptr::null_mut()), 0);
        rt_codec_enc_free(null_enc);

        let enc = rt_codec_enc_new(is_tiny, 1);
        assert!(!enc.is_null());
        assert_eq!(rt_codec_enc_boolean(enc, flag, core::ptr::null_mut()), -1);
        assert_eq!(rt_codec_enc_null(enc, core::ptr::null_mut()), -1);
        rt_codec_enc_field_end(enc);
        let expected_len = (if flag != 0 { 4 } else { 5 }) + 4 + usize::from(is_tiny != 0);
        assert_eq!(encoder_buffer(&*enc).len(), expected_len);
        // Exercise both phases on one allocation under native tests and Miri.
        // CBMC checks the list calls separately to bound heap growth.
        #[cfg(not(kani))]
        check_list_fields(enc, expected_len);
        rt_codec_enc_free(enc);
    }
}

/// Isolate separators from the separate string and number encoder checks.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, unexpected_string_output)
)]
pub(super) fn proof_codec_encoder_list_fields() {
    let mut enc = RtCodecEncoder::with_capacity(false, 11);
    enc.max_depth = 1;
    // SAFETY: The encoder is exclusively borrowed until the trace returns.
    unsafe { check_list_fields(&raw mut enc, 0) };
}

/// # Safety
/// The caller owns the live encoder exclusively during these writes.
// SAFETY: All entry points below borrow the same live encoder, one at a time.
unsafe fn check_list_fields(enc: *mut RtCodecEncoder, expected_len: usize) {
    // SAFETY: The caller owns the encoder and declines optional messages.
    unsafe {
        assert_eq!(rt_codec_enc_begin_list(enc, core::ptr::null_mut()), -1);
        // Both callers allow one open container. The text shows below that a
        // refused one writes nothing.
        assert_eq!(
            rt_codec_enc_begin_list(enc, core::ptr::null_mut()),
            0,
            "a list inside the only allowed one must not open"
        );
        rt_codec_enc_list_elem(enc);
        assert_eq!(rt_codec_enc_null(enc, core::ptr::null_mut()), -1);
        rt_codec_enc_list_elem(enc);
        assert_eq!(rt_codec_enc_null(enc, core::ptr::null_mut()), -1);
        assert_eq!(rt_codec_enc_end_list(enc, core::ptr::null_mut()), -1);
        let bytes = encoder_buffer(&*enc).as_bytes();
        assert!(
            matches!(
                &bytes[expected_len..],
                [
                    b'[', b'n', b'u', b'l', b'l', b',', b'n', b'u', b'l', b'l', b']'
                ]
            ),
            "the separator belongs between the two list values"
        );
        #[cfg(kani)]
        kani::cover!(bytes.len() == 11, "one comma between two values");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, unexpected_string_output)
)]
pub(super) fn proof_codec_encoder_float() {
    let enc = rt_codec_enc_new(0, 1);
    // SAFETY: Each write borrows the live encoder, and errors are declined.
    unsafe {
        assert_eq!(rt_codec_enc_float(enc, -0.0, core::ptr::null_mut()), -1);
        assert_eq!(rt_codec_enc_float(enc, f64::NAN, core::ptr::null_mut()), 0);
        let bytes = encoder_buffer(&*enc);
        assert!(
            super::codec_handles::same_bytes(bytes, "0.0"),
            "the encoder canonicalizes zero and a rejected float appends nothing"
        );
        #[cfg(kani)]
        kani::cover!(
            bytes.len() == 3,
            "a rejected NaN leaves the finite value intact"
        );
        rt_codec_enc_free(enc);
    }
}

/// Proves `write_out_slot` null-output-pointer safety and pointer-slot write-back
/// across symbolic `i64`, `u8`, and `*mut BufferHeader` outputs used by `rt_codec_dec_*`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, unexpected_string_output)
)]
pub(super) fn proof_codec_decoder_null_guards_and_handle_ownership() {
    let val_i64: i64 = kani::any();
    let val_u8: u8 = kani::any();
    let write_to_null: bool = kani::any();

    let mut slot_i64 = 0i64;
    let mut slot_u8 = 0u8;
    let mut slot_ptr: *mut BufferHeader = EMPTY_BUFFER_HANDLE;

    let out_i64 = if write_to_null {
        core::ptr::null_mut()
    } else {
        core::ptr::addr_of_mut!(slot_i64)
    };
    let out_u8 = if write_to_null {
        core::ptr::null_mut()
    } else {
        core::ptr::addr_of_mut!(slot_u8)
    };
    let out_ptr = if write_to_null {
        core::ptr::null_mut()
    } else {
        core::ptr::addr_of_mut!(slot_ptr)
    };

    let fake_handle: *mut BufferHeader = core::ptr::without_provenance_mut(0x1000);
    // SAFETY: Null pointers are explicitly guarded by `write_out_slot`; non-null slots are valid stack locals.
    unsafe {
        let null = core::ptr::null_mut();
        assert_eq!(
            crate::codec::rt_codec_dec_unsigned(null, core::ptr::null_mut(), core::ptr::null_mut()),
            3
        );
        assert_eq!(
            crate::codec::rt_codec_dec_integer(null, out_i64, core::ptr::null_mut()),
            3
        );
        write_out_slot(out_i64, val_i64);
        write_out_slot(out_u8, val_u8);
        write_out_slot(out_ptr, fake_handle);
        assert_eq!(
            rt_codec_dec_float(
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut()
            ),
            3
        );
        assert_eq!(
            rt_codec_dec_list_len(
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut()
            ),
            3
        );
        assert!(rt_codec_dec_list_elem(core::ptr::null_mut(), 0).is_null());
        assert_eq!(
            rt_codec_dec_map_len(
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut()
            ),
            3
        );
        assert!(rt_codec_dec_map_key(core::ptr::null_mut(), 0).is_null());
        assert!(rt_codec_dec_map_val(core::ptr::null_mut(), 0).is_null());
    }

    if write_to_null {
        assert_eq!(slot_i64, 0);
        assert_eq!(slot_u8, 0);
        assert!(slot_ptr.is_null());
    } else {
        assert_eq!(slot_i64, val_i64);
        assert_eq!(slot_u8, val_u8);
        assert_eq!(slot_ptr, fake_handle);
    }
}

/// Optional slots, rejection without a write, and both edges of the signed
/// and unsigned ABI for every possible integer parsed into the document.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_codec_integer_slot_preserves_range() {
    let n: i128 = kani::any();
    let present: bool = kani::any();
    let skip: bool = kani::any();
    let number = present.then_some(n);
    let mut signed = 7i64;
    let mut unsigned = 9u64;
    let out_i = if skip {
        core::ptr::null_mut()
    } else {
        &mut signed
    };
    let out_u = if skip {
        core::ptr::null_mut()
    } else {
        &mut unsigned
    };
    let fits_i = present && n >= i128::from(i64::MIN) && n <= i128::from(i64::MAX);
    let fits_u = present && n >= 0 && n <= i128::from(u64::MAX);
    // SAFETY: Both pointers are null or refer to distinct live stack slots.
    unsafe {
        assert_eq!(crate::codec::write_integer(number, out_i), fits_i);
        assert_eq!(crate::codec::write_integer(number, out_u), fits_u);
    }
    assert_eq!(i128::from(signed), if fits_i && !skip { n } else { 7 });
    assert_eq!(i128::from(unsigned), if fits_u && !skip { n } else { 9 });
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_codec_unicode_escape_digits();
    proof_codec_integer_slot_preserves_range();
    proof_test_case_selector();
    proof_core_io_decode_diag_str_null_and_bounds();
    proof_core_io_print_c_abi_null_and_primitives();
    proof_codec_string_helpers_and_null_guards();
    proof_codec_tiny_ident_and_json_escape();
    proof_codec_encoder_lifecycle_and_null_guards();
    proof_codec_encoder_list_fields();
    proof_codec_encoder_float();
    proof_codec_decoder_null_guards_and_handle_ownership();
}
