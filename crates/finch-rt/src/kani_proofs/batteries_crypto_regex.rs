//! Bounded Kani model-checking proofs covering every `unsafe` kernel, wire
//! layout, buffer provenance invariant, and parameter bounds guard in
//! `crates/finch-rt/src/batteries/**`:
//! - Input borrows and validation through the production ABI adapter.
//! - `wire.rs`: `alloc_u8_array_parts`,
//!   `alloc_u8_array_parts`, `alloc_u8_array_from_parts`, `wire_ok`,
//!   `wire_err`, `validate_random_bytes_count`, `validate_hkdf_out_len`,
//!   `validate_aead_inputs`, `validate_argon2_params`, `is_all_zero_32`,
//!   `validate_compress_alg`, `validate_compress_level`, `validate_decompress_max_out`,
//!   `exceeds_max_out`, `parse_regex_flags`, `validate_non_negative_limit`,
//!   and big-endian regex wire payload encoders.

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

use crate::batteries::input::Input;
use crate::batteries::mem_rt::{rt_mem_ct_eq, rt_mem_secret_bytes, rt_mem_wipe_handle, wipe_byte};
use crate::batteries::wire::{
    MAX_BIGNUM_POW_EXP, MAX_BIGNUM_SHIFT, MAX_DECOMPRESS_LIMIT, MAX_HKDF_SHA256_LEN,
    MAX_RANDOM_BYTES, MIN_ARGON2_SALT_LEN, alloc_u8_array_from_parts, ct_eq_slices,
    encode_len_prefixed_pair, encode_regex_captures_matched_payload, encode_regex_find_all_payload,
    encode_regex_split_payload, encode_regex_validate_payload, encode_tls_io_step_payload,
    encode_tls_session_info_payload, exceeds_max_out, is_all_zero_32, parse_regex_flags,
    parse_tls_alpn_wire, parse_tls_client_config_wire, validate_aead_inputs,
    validate_argon2_params, validate_bignum_pow_exp, validate_bignum_radix, validate_bignum_shift,
    validate_compress_alg, validate_compress_level, validate_decompress_max_out,
    validate_hkdf_out_len, validate_non_negative_limit, validate_random_bytes_count,
    volatile_zero_bytes, wipe_u8_array_in_place_if_unique, wire_err, wire_ok,
};
use crate::collections::array::{
    ElemReleaseFn, alloc_array_buffer, array_elem_ops_copy, array_elem_ptr,
    array_free_storage_only, read_array_meta, rt_array_len,
};
use crate::collections::string::{string_free_storage_only, string_from_str};

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

// Use the production adapter itself for all four input kinds. The mixed entry
// only exists under Kani or kani-check. Its return code describes decoded inputs.
crate::batteries::input::buffer_export! {
    fn finch_proof_buffer_inputs(
        first: bytes,
        number: i64,
        second: input,
        third: text,
        fourth: bytes,
    ) -> i64 => inspect_inputs;
}

fn inspect_inputs(
    first: &[u8],
    number: i64,
    second: Input<'_>,
    third: Result<&str, core::str::Utf8Error>,
    fourth: &[u8],
) -> i64 {
    assert_eq!(first.len(), 1);
    assert_eq!(second.bytes(), first);
    assert!(core::ptr::eq(first, second.bytes()));
    assert!(fourth.is_empty());
    assert_eq!(third, Ok("é"));
    let byte = first[0];
    match second.text() {
        Ok(s) => {
            assert!(byte < 128);
            assert_eq!(s.as_bytes(), first);
        }
        Err(_) => {
            assert!(byte >= 128);
        }
    }
    number ^ i64::from(byte)
}

crate::batteries::input::buffer_export! {
    fn finch_proof_buffer_outputs(number: i64, present: u8, buffer: bytes)
        out(result: *mut finch_abi::ObjHeader, sign: i64, found: u8) -> u8 => inspect_outputs, 2;
}

fn inspect_outputs(
    number: i64,
    present: u8,
    buffer: &[u8],
    result: &mut *mut finch_abi::ObjHeader,
    sign: &mut i64,
    found: &mut u8,
) -> u8 {
    assert!(buffer.is_empty());
    assert!(result.is_null());
    assert_eq!(*sign, 0);
    assert_eq!(*found, 0);
    if present == 0 {
        return 1;
    }
    *sign = number;
    *found = 1;
    0
}

/// Initialization and all-or-nothing transfer for typed output slots,
/// including an optional empty handle distinct from a missing result.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_battery_output_adapter() {
    let number: i64 = kani::any();
    let present: u8 = kani::any();
    let mut result = core::ptr::dangling_mut();
    let mut sign = 9;
    let mut found = 9;
    // SAFETY: Inputs are null, output pointers are distinct live local slots.
    let status = unsafe {
        finch_proof_buffer_outputs(
            number,
            present,
            core::ptr::null(),
            &mut result,
            &mut sign,
            &mut found,
        )
    };
    assert!(result.is_null());
    if present == 0 {
        assert_eq!((status, sign, found), (1, 0, 0));
    } else {
        assert_eq!((status, sign, found), (0, number, 1));
    }
    result = core::ptr::dangling_mut();
    found = 9;
    // SAFETY: Null slots are supported and stop the handler before allocation.
    let status = unsafe {
        finch_proof_buffer_outputs(
            number,
            1,
            core::ptr::null(),
            &mut result,
            core::ptr::null_mut(),
            &mut found,
        )
    };
    assert_eq!(status, 2);
    assert!(result.is_null());
    assert_eq!(found, 0);
}

/// The real ABI adapter preserves argument order, aliasing and scalar bits.
/// A one-byte array is valid text exactly for ASCII, including NUL.
/// A null handle denotes empty bytes. The caller keeps both allocations.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_battery_input_adapter() {
    let byte: u8 = kani::any();
    let scalar: i64 = kani::any();
    let data = alloc_u8_array_from_parts(&[], &[byte]);
    let text = string_from_str("é").cast::<ObjHeader>();
    assert!(!data.is_null() && !text.is_null());
    // SAFETY: The two inputs stay live and immutable through the call. Both
    // aliases borrow the same array. Each allocation is freed exactly once.
    unsafe {
        let got = finch_proof_buffer_inputs(data, scalar, data, text, core::ptr::null());
        assert_eq!(got, scalar ^ i64::from(byte));
        let live_text = text.cast_const();
        let bytes = Input::from_slot(&live_text).bytes();
        let expected = match scalar {
            0 => Some(0xc3),
            1 => Some(0xa9),
            _ => None,
        };
        assert_eq!(
            crate::collections::string::checked_byte_at(bytes, scalar),
            expected
        );
        assert_eq!(crate::collections::string::rt_string_byte_at(text, 1), 0xa9);
        assert!((*data.cast::<BufferHeader>()).is_uniquely_owned());
        assert!((*text.cast::<BufferHeader>()).is_uniquely_owned());
        assert_eq!(Input::from_slot(&data.cast_const()).bytes(), &[byte]);
        array_free_storage_only(data);
        string_free_storage_only(text);
    }
}

/// Check the production load with every signed offset, including both
/// unaligned starts and offsets too large for offset + width.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_endian_word_offset() {
    let data: [u8; 10] = kani::any();
    let at: i64 = kani::any();
    // DNS lengths, TTLs and other fixed-width wire values all use this kernel.
    check_word_at::<2>(&data, at);
    check_word_at::<4>(&data, at);
    check_word_at::<8>(&data, at);
    // The raw load above checks every width on the full frame. Check the
    // typed operations on a variable-length prefix as well. No alignment
    // assumption is needed and a failed read leaves the private slot alone.
    let len = usize::from(kani::any::<u8>() % 11);
    let input = &data[..len];
    let little: bool = kani::any();
    let value: u64 = kani::any();
    let width = match kani::any::<u8>() % 3 {
        0 => check_wire_word::<u16>(input, at, little, value),
        1 => check_wire_word::<u32>(input, at, little, value),
        _ => check_wire_word::<u64>(input, at, little, value),
    };
    #[cfg(kani)]
    {
        kani::cover!(at == i64::MIN && len == 0);
        kani::cover!(at == i64::MAX && len == 10);
        kani::cover!(width == 2 && at == 0 && len == 2 && little);
        kani::cover!(width == 4 && at == 1 && len == 4);
        kani::cover!(width == 4 && at == 1 && len == 5 && !little);
        kani::cover!(width == 8 && at == 1 && len == 10 && little);
        kani::cover!(width == 8 && at == 1 && len == 9 && !little);
    }
    #[cfg(not(kani))]
    let _ = width;
}

/// Check both directions against positional arithmetic. A round trip alone
/// would accept a reader and a writer that both used the wrong byte order.
fn check_wire_word<T: crate::batteries::endian_rt::Word>(
    input: &[u8],
    at: i64,
    little: bool,
    value: u64,
) -> usize {
    use crate::batteries::endian_rt::replacement_parts;
    let width = size_of::<T>();
    let fits = at >= 0 && i128::from(at) + width as i128 <= input.len() as i128;
    let mut result = u64::MAX;
    let read = T::read(input, at, u8::from(little), &mut result);
    assert!(
        read == u8::from(fits),
        "word read accepts exactly a complete range"
    );
    let encoded = T::encode(value, u8::from(little));
    let word = encoded.as_ref();
    assert!(word.len() == width, "encoding uses the requested width");
    let parts = replacement_parts(input, at, word);
    assert!(
        parts.is_some() == fits,
        "replacement accepts exactly a complete range"
    );
    let mut expected = 0_u64;
    for i in 0..width {
        let shift = if little { i } else { width - 1 - i } * 8;
        assert!(
            word[i] == (value >> shift) as u8,
            "encoded byte at selected significance"
        );
        if fits {
            expected |= u64::from(input[at as usize + i]) << shift;
        }
    }
    if let Some([prefix, replacement, suffix]) = parts {
        let start = at as usize;
        assert!(
            result == expected,
            "word read uses requested order and offset"
        );
        assert!(
            prefix == &input[..start],
            "replacement preserves leading bytes"
        );
        assert!(replacement == word, "replacement inserts the encoded word");
        assert!(
            suffix == &input[start + width..],
            "replacement skips the original word"
        );
    } else {
        assert!(
            result == u64::MAX,
            "failed typed read preserves the private slot"
        );
    }
    width
}

fn check_word_at<const N: usize>(data: &[u8; 10], at: i64) {
    let word = crate::batteries::endian_rt::word_at::<N>(data, at);
    assert_eq!(word.is_some(), (0..=(data.len() - N) as i64).contains(&at));
    if let Some(word) = word {
        for i in 0..N {
            assert_eq!(word[i], data[at as usize + i]);
        }
    }
}

/// Proves `Input::bytes`, `Input::text`, `alloc_u8_array_parts`, and
/// `alloc_u8_array_from_parts` handle null handles, live `Array<UInt8>` buffers,
/// live `String` buffers, and non-`u8` `Array<i64>` buffers with strict provenance
/// and exact byte preservation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_batteries_wire_read_and_alloc_u8_array() {
    let b0: u8 = kani::any();
    let b1: u8 = kani::any();
    let p0: u8 = kani::any();
    let prefix = [p0];
    let payload = [b0, b1];

    // SAFETY: All handles are either null or live freshly allocated buffers freed once below.
    unsafe {
        // 1. Null handle safely yields empty slice / empty string.
        let empty = EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
        assert!(Input::from_slot(&empty.cast_const()).bytes().is_empty());
        assert_eq!(Input::from_slot(&empty.cast_const()).text(), Ok(""));

        // 2. Empty prefix + empty payload allocates null empty array handle.
        assert!(alloc_u8_array_from_parts(&[], &[]).is_null());

        // 3. Allocate RC=1 `[UInt8]` with prefix || payload and verify exact contents.
        let arr_obj = alloc_u8_array_from_parts(&prefix, &payload);
        assert!(!arr_obj.is_null());
        let bh = arr_obj.cast::<BufferHeader>();
        assert_eq!(rt_array_len(bh), 3);
        assert!((*bh).is_uniquely_owned());
        let slot = arr_obj.cast_const();
        let got = Input::from_slot(&slot).bytes();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], p0);
        assert_eq!(got[1], b0);
        assert_eq!(got[2], b1);
        array_free_storage_only(arr_obj);

        let replacement =
            crate::batteries::wire::alloc_u8_array_parts([&prefix, &payload[..1], &payload[1..]]);
        assert!(!replacement.is_null());
        let slot = replacement.cast_const();
        let result = Input::from_slot(&slot).bytes();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0], p0);
        assert_eq!(result[1], b0);
        assert_eq!(result[2], b1);
        array_free_storage_only(replacement);

        // 3b. Exercise `alloc_u8_array_slices`, `try_alloc_u8_array_with`,
        // `try_alloc_u8_array_truncating`, `wire_ok_try_with`, and `U8ArrayBuilder`.
        let sliced =
            crate::batteries::wire::alloc_u8_array_slices(&[&prefix, &payload[..1], &payload[1..]]);
        assert!(!sliced.is_null());
        assert_eq!(
            Input::from_slot(&sliced.cast_const()).bytes(),
            &[p0, b0, b1]
        );
        array_free_storage_only(sliced);

        let filled = crate::batteries::wire::try_alloc_u8_array_with::<()>(2, |buf| {
            buf[0] = b0;
            buf[1] = b1;
            Ok(())
        });
        assert!(filled.is_ok());
        if let Ok(obj) = filled {
            assert_eq!(Input::from_slot(&obj.cast_const()).bytes(), &[b0, b1]);
            array_free_storage_only(obj);
        }

        let err_alloc = crate::batteries::wire::try_alloc_u8_array_truncating::<u8>(2, |_| Err(7));
        assert_eq!(err_alloc, Err(7));

        let ok_empty = crate::batteries::wire::try_alloc_u8_array_truncating::<()>(2, |_| Ok(0));
        assert!(matches!(ok_empty, Ok(p) if p.is_null()));

        let wire = crate::batteries::wire::wire_ok_try_with::<()>(2, |buf| {
            buf[0] = b0;
            buf[1] = b1;
            Ok(())
        });
        if let Ok(obj) = wire {
            assert_eq!(Input::from_slot(&obj.cast_const()).bytes(), &[1, b0, b1]);
            array_free_storage_only(obj);
        }

        let mut builder = crate::batteries::wire::U8ArrayBuilder::with_capacity(2);
        builder.extend_from_slice(&prefix);
        builder.extend_from_slice(&payload);
        assert_eq!(builder.len(), 3);
        let built = builder.finish();
        assert_eq!(Input::from_slot(&built.cast_const()).bytes(), &[p0, b0, b1]);
        array_free_storage_only(built);
        let mut dropped = crate::batteries::wire::U8ArrayBuilder::with_capacity(2);
        dropped.extend_from_slice(&prefix);
        drop(dropped);

        // 4. Non-u8 array (`elem_size == 8`) must safely return empty slice, never OOB.
        let i64_ops = array_elem_ops_copy::<i64>();
        let i64_arr = alloc_array_buffer(2, i64_ops);
        assert!(!i64_arr.is_null());
        (*i64_arr).len = 1;
        assert!(
            Input::from_slot(&i64_arr.cast::<ObjHeader>().cast_const())
                .bytes()
                .is_empty()
        );
        array_free_storage_only(i64_arr.cast::<ObjHeader>());

        // 5. Finch `String` handle is read accurately by both `Input::bytes` and `Input::text`.
        let s_hdr = string_from_str("hi");
        assert!(!s_hdr.is_null());
        let s_obj = s_hdr.cast::<ObjHeader>();
        assert_eq!(Input::from_slot(&s_obj.cast_const()).bytes(), b"hi");
        assert_eq!(Input::from_slot(&s_obj.cast_const()).text(), Ok("hi"));
        string_free_storage_only(s_obj);
    }
}

/// Proves wire success (`[1u8, ..payload]`) and wire error (`[0u8, code, ..utf8_msg]`)
/// response layout invariants across symbolic payloads and error codes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_batteries_wire_ok_and_err_encoding() {
    let x: u8 = kani::any();
    let y: u8 = kani::any();
    let err_code: u8 = kani::any();

    // SAFETY: Buffers allocated via `wire_ok` / `wire_err` are freed once below.
    unsafe {
        // Empty ok response -> `[1u8]`.
        let ok_empty = wire_ok(&[]);
        assert!(!ok_empty.is_null());
        assert_eq!(Input::from_slot(&ok_empty.cast_const()).bytes(), &[1u8]);
        array_free_storage_only(ok_empty);

        // Non-empty ok response -> `[1u8, x, y]`.
        let ok_obj = wire_ok(&[x, y]);
        assert!(!ok_obj.is_null());
        let slot = ok_obj.cast_const();
        let ok_bytes = Input::from_slot(&slot).bytes();
        assert_eq!(ok_bytes.len(), 3);
        assert_eq!(ok_bytes[0], 1u8);
        assert_eq!(ok_bytes[1], x);
        assert_eq!(ok_bytes[2], y);
        array_free_storage_only(ok_obj);

        // Error response -> `[0u8, err_code, .."err"]`.
        let err_obj = wire_err(err_code, "err");
        assert!(!err_obj.is_null());
        let slot = err_obj.cast_const();
        let err_bytes = Input::from_slot(&slot).bytes();
        assert_eq!(err_bytes.len(), 5);
        assert_eq!(err_bytes[0], 0u8);
        assert_eq!(err_bytes[1], err_code);
        assert_eq!(&err_bytes[2..], b"err");
        array_free_storage_only(err_obj);
    }
}

/// Proves all crypto/hash/HKDF/AEAD/X25519/Argon2 parameter validation kernels
/// are total, overflow-free, and enforce exact security bounds across all `i64` inputs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(36))]
pub(super) fn proof_batteries_crypto_param_and_bounds_guards() {
    let count: i64 = kani::any();
    match validate_random_bytes_count(count) {
        Ok(n) => {
            assert!((0..=MAX_RANDOM_BYTES).contains(&count));
            assert_eq!(n as i64, count);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=MAX_RANDOM_BYTES).contains(&count));
        }
    }

    let hkdf_len: i64 = kani::any();
    match validate_hkdf_out_len(hkdf_len) {
        Ok(n) => {
            assert!((1..=MAX_HKDF_SHA256_LEN).contains(&hkdf_len));
            assert_eq!(n as i64, hkdf_len);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(1..=MAX_HKDF_SHA256_LEN).contains(&hkdf_len));
        }
    }

    let alg: i64 = kani::any();
    let key_len: usize = kani::any();
    let nonce_len: usize = kani::any();
    match validate_aead_inputs(alg, key_len, nonce_len) {
        Ok(id) => {
            assert!(id == 0 || id == 1);
            assert_eq!(id as i64, alg);
            assert_eq!(key_len, 32);
            assert_eq!(nonce_len, 12);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!((alg != 0 && alg != 1) || key_len != 32 || nonce_len != 12);
        }
    }

    let salt_len: usize = kani::any();
    let m: i64 = kani::any();
    let t: i64 = kani::any();
    let p: i64 = kani::any();
    match validate_argon2_params(salt_len, m, t, p) {
        Ok((mu, tu, pu)) => {
            assert!(salt_len >= MIN_ARGON2_SALT_LEN);
            assert!(mu > 0 && tu > 0 && pu > 0);
            assert_eq!(i64::from(mu), m);
            assert_eq!(i64::from(tu), t);
            assert_eq!(i64::from(pu), p);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(
                salt_len < MIN_ARGON2_SALT_LEN
                    || m <= 0
                    || m > i64::from(u32::MAX)
                    || t <= 0
                    || t > i64::from(u32::MAX)
                    || p <= 0
                    || p > i64::from(u32::MAX)
            );
        }
    }

    // X25519 low-order all-zero detector.
    let zeros = [0u8; 32];
    assert!(is_all_zero_32(&zeros));
    let mut non_zero = [0u8; 32];
    let idx: usize = kani::any();
    let val: u8 = kani::any();
    let valid_idx = idx < 32;
    kani::assume(valid_idx);
    if valid_idx {
        non_zero[idx] = val;
        assert_eq!(is_all_zero_32(&non_zero), val == 0);
    }
}

/// Proves compression algorithm, level (`0..=9`), and decompression `max_out`
/// zip-bomb guard arithmetic (`take_limit == max_out + 1`, no overflow).
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_batteries_compress_param_and_limit_guards() {
    let alg: i64 = kani::any();
    match validate_compress_alg(alg) {
        Ok(id) => {
            assert!(id <= 2);
            assert_eq!(i64::from(id), alg);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=2).contains(&alg));
        }
    }

    let level: i64 = kani::any();
    match validate_compress_level(level) {
        Ok(l) => {
            assert!(l <= 9);
            assert_eq!(i64::from(l), level);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=9).contains(&level));
        }
    }

    let max_out: i64 = kani::any();
    assert_eq!(MAX_DECOMPRESS_LIMIT, i64::MAX);
    assert_eq!(
        validate_decompress_max_out(i64::MAX),
        Ok((i64::MAX as u64, 1_u64 << 63))
    );
    match validate_decompress_max_out(max_out) {
        Ok((limit, take_limit)) => {
            assert!(max_out >= 0);
            assert_eq!(limit, max_out as u64);
            assert_eq!(take_limit, limit + 1);
            assert!(take_limit > limit);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(max_out < 0);
        }
    }

    let out_len: usize = kani::any();
    let cap: u64 = kani::any();
    assert_eq!(exceeds_max_out(out_len, cap), (out_len as u64) > cap);
}

/// Proves regex flag decoding, non-negative limit validation, and exact big-endian
/// wire payload encoding for `validate`, `find_all`, `captures`, and `split`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(20))]
pub(super) fn proof_batteries_regex_flags_and_wire_payloads() {
    let flags: i64 = kani::any();
    match parse_regex_flags(flags) {
        Ok(f) => {
            assert!((0..=7).contains(&flags));
            assert_eq!(i64::from(f.bits()), flags);
            assert_eq!(f.case_insensitive, (flags & 1) != 0);
            assert_eq!(f.multi_line, (flags & 2) != 0);
            assert_eq!(f.dot_matches_newline, (flags & 4) != 0);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=7).contains(&flags));
        }
    }

    let limit: i64 = kani::any();
    match validate_non_negative_limit(limit) {
        Ok(l) => {
            assert!(limit >= 0);
            assert_eq!(l as i64, limit);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(limit < 0);
        }
    }

    // Validate wire encoding for `rt_regex_validate`:
    // `[group_count_u32_be, (0, 0u16_be), (1, 1u16_be, 'a')]`.
    let val_payload = encode_regex_validate_payload([None, Some("a")]);
    assert!(val_payload.is_ok());
    if let Ok(buf) = val_payload {
        assert_eq!(buf, &[0, 0, 0, 2, 0, 0, 0, 1, 0, 1, b'a']);
    }

    // Validate wire encoding for `rt_regex_find_all`:
    let s: usize = kani::any();
    let e: usize = kani::any();
    let find_payload = encode_regex_find_all_payload([(s, e)]);
    assert!(find_payload.is_ok());
    if let Ok(buf) = find_payload {
        assert_eq!(buf.len(), 4 + 16);
        assert_eq!(&buf[0..4], &1u32.to_be_bytes());
        assert_eq!(&buf[4..12], &(s as u64).to_be_bytes());
        assert_eq!(&buf[12..20], &(e as u64).to_be_bytes());
    }

    // Validate wire encoding for `rt_regex_captures` (matched):
    let cap_payload =
        encode_regex_captures_matched_payload([(Some((1, 3)), None), (None, Some("k"))]);
    assert!(cap_payload.is_ok());
    if let Ok(buf) = cap_payload {
        // 1 (matched) + 4 (count=2) + (1+8+8+2) + (1+8+8+2+1) = 44 bytes
        assert_eq!(buf.len(), 1 + 4 + 19 + 20);
        assert_eq!(buf[0], 1);
        assert_eq!(&buf[1..5], &2u32.to_be_bytes());
        assert_eq!(buf[5], 1); // group 0 present
        assert_eq!(&buf[6..14], &1u64.to_be_bytes());
        assert_eq!(&buf[14..22], &3u64.to_be_bytes());
        assert_eq!(&buf[22..24], &0u16.to_be_bytes());
        assert_eq!(buf[24], 0); // group 1 absent
        assert_eq!(&buf[41..43], &1u16.to_be_bytes());
        assert_eq!(buf[43], b'k');
    }

    // Validate wire encoding for `rt_regex_split`:
    let split_payload = encode_regex_split_payload(["ab", ""]);
    assert!(split_payload.is_ok());
    if let Ok(buf) = split_payload {
        assert_eq!(buf, &[0, 0, 0, 2, 0, 0, 0, 2, b'a', b'b', 0, 0, 0, 0]);
    }
}

/// Proves `ct_eq_slices`, `rt_mem_ct_eq`, `volatile_zero_bytes`,
/// `wipe_u8_array_in_place_if_unique`, and `rt_mem_wipe_handle` preserve
/// constant-time equality semantics, strict provenance, and CoW uniqueness safety
/// (scrubbing in place iff `strong == 1`, never mutating shared buffers).
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_batteries_mem_ct_eq_and_volatile_wipe() {
    let a0: u8 = kani::any();
    let a1: u8 = kani::any();
    let b0: u8 = kani::any();
    let b1: u8 = kani::any();

    assert_eq!(ct_eq_slices(&[a0, a1], &[b0, b1]), a0 == b0 && a1 == b1);
    assert!(!ct_eq_slices(&[a0], &[a0, a1]));

    let mut raw_buf = [a0, a1];
    // SAFETY: `raw_buf` is a live 2-byte mutable stack array.
    unsafe {
        volatile_zero_bytes(raw_buf.as_mut_ptr(), raw_buf.len());
    }
    assert_eq!(raw_buf, [0u8, 0u8]);

    // SAFETY: All Finch buffer handles are null or live RC=1 allocations freed once below.
    unsafe {
        let empty = EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
        assert_eq!(rt_mem_ct_eq(empty, empty), 1);
        assert_eq!(rt_mem_wipe_handle(empty), 1);

        let h_a = alloc_u8_array_from_parts(&[], &[a0, a1]);
        let h_b = alloc_u8_array_from_parts(&[], &[b0, b1]);
        assert!(!h_a.is_null() && !h_b.is_null());

        let expected = i64::from(a0 == b0 && a1 == b1);
        assert_eq!(rt_mem_ct_eq(h_a, h_b), expected);

        // Shared buffer (`strong == 2`) must NOT be mutated in place.
        let bh_b = h_b.cast::<BufferHeader>();
        (*bh_b)
            .header
            .count
            .store(-2, core::sync::atomic::Ordering::Release);
        assert_eq!(wipe_u8_array_in_place_if_unique(h_b), 0);
        assert_eq!(Input::from_slot(&h_b.cast_const()).bytes(), &[b0, b1]);
        (*bh_b)
            .header
            .count
            .store(-1, core::sync::atomic::Ordering::Release);

        // Unique buffer (`strong == 1`) MUST be volatile-scrubbed to all zeros.
        assert_eq!(rt_mem_wipe_handle(h_a), 1);
        assert_eq!(Input::from_slot(&h_a.cast_const()).bytes(), &[0u8, 0u8]);

        array_free_storage_only(h_a);
        array_free_storage_only(h_b);
    }
}

/// Proves that `rt_mem_secret_bytes` marks an array with one owner in place, and
/// that the callback it installs overwrites every byte.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_batteries_mem_secret_bytes() {
    let bytes: [u8; 2] = [kani::any(), kani::any()];
    // SAFETY: The handles are null or a live array that is freed once.
    unsafe {
        assert!(rt_mem_secret_bytes(EMPTY_BUFFER_HANDLE.cast()).is_null());
        let given = alloc_u8_array_from_parts(&[], &bytes);
        let secret = rt_mem_secret_bytes(given);
        assert_eq!(secret, given, "an array with one owner is not copied");
        let claims = (*given).count.load(core::sync::atomic::Ordering::Acquire);
        assert_eq!(claims, 2, "the result owns its own claim");
        assert_wiped_by_release(secret, &bytes);
        #[cfg(kani)]
        kani::cover!(bytes[0] != 0 && bytes[1] != 0, "both bytes held a value");
        array_free_storage_only(given);
    }
}

/// Proves that `rt_mem_secret_bytes` copies an array with another owner, who
/// keeps its bytes and its own callback.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_batteries_mem_secret_bytes_copy() {
    let bytes: [u8; 2] = [kani::any(), kani::any()];
    // SAFETY: Both arrays are live until each is freed once. The count says
    // that the first has two owners.
    unsafe {
        let given = alloc_u8_array_from_parts(&[], &bytes);
        (*given)
            .count
            .store(2, core::sync::atomic::Ordering::Release);
        let secret = rt_mem_secret_bytes(given);
        assert_ne!(secret, given, "a shared array is copied");
        assert_wiped_by_release(secret, &bytes);
        assert!(
            read_array_meta(given.cast()).ops.release.is_none(),
            "another owner keeps an ordinary array"
        );
        assert_eq!(
            Input::from_slot(&given.cast_const()).bytes(),
            &bytes,
            "another owner keeps its bytes"
        );
        #[cfg(kani)]
        kani::cover!(bytes[0] != 0 && bytes[1] != 0, "both bytes held a value");
        array_free_storage_only(secret);
        array_free_storage_only(given);
    }
}

/// Checks the bytes and the callback of a secret array, then runs that
/// callback for each element. The direct call keeps the solver from trying
/// every callback with the same signature.
///
/// # Safety
/// `secret` must be a live byte array that nobody else reads.
// KANI: proof_batteries_mem_secret_bytes
unsafe fn assert_wiped_by_release(secret: *mut ObjHeader, bytes: &[u8; 2]) {
    let slot = secret.cast_const();
    // SAFETY: The caller keeps the array live and exclusive. Both indexes are
    // within its two elements.
    // KANI: proof_batteries_mem_secret_bytes
    unsafe {
        assert_eq!(
            Input::from_slot(&slot).bytes(),
            bytes,
            "marking keeps the bytes"
        );
        let array = secret.cast::<BufferHeader>();
        let meta = read_array_meta(array);
        assert!(meta.ops.release.is_some(), "the secret array is marked");
        let Some(release) = meta.ops.release else {
            return;
        };
        // Miri gives one function several addresses, so there the stored callback
        // itself has to wipe the bytes.
        #[cfg(not(miri))]
        assert!(
            core::ptr::fn_addr_eq(release, wipe_byte as ElemReleaseFn),
            "the secret array is marked"
        );
        #[cfg(not(miri))]
        let release: ElemReleaseFn = wipe_byte;
        for index in 0..bytes.len() {
            release(array_elem_ptr(array, &meta, index));
        }
        assert_eq!(
            Input::from_slot(&slot).bytes(),
            &[0u8, 0u8],
            "the last release overwrites every byte"
        );
    }
}

/// Proves TLS wire parsing (`parse_tls_client_config_wire`, `parse_tls_alpn_wire`)
/// and response encoders (`encode_tls_io_step_payload`, `encode_tls_session_info_payload`,
/// `encode_len_prefixed_pair`) are panic-free, bounds-checked, and exact.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_batteries_tls_wire_parsing_and_encoding() {
    let flags: u8 = kani::any();
    let state: u8 = kani::any();
    let proto: u8 = kani::any();

    // Valid client config wire: flags + 1 ALPN ("h2") + 0-byte CA + 0-byte cert + 0-byte key.
    let mut wire = [0u8; 19];
    wire[0] = flags;
    wire[1] = 0;
    wire[2] = 1; // alpn_count = 1
    wire[3] = 0;
    wire[4] = 2; // len = 2
    wire[5] = b'h';
    wire[6] = b'2';
    // Remaining 12 bytes are 3 u32_be zeros for ca, cert, key.
    let parsed = parse_tls_client_config_wire(&wire);
    assert!(parsed.is_ok());
    if let Ok(cfg) = parsed {
        assert_eq!(cfg.use_webpki_roots, (flags & 1) != 0);
        assert_eq!(cfg.danger_accept_invalid_certs, (flags & 2) != 0);
        assert_eq!(cfg.alpn_protocols.len(), 1);
        assert_eq!(cfg.alpn_protocols[0].as_slice(), b"h2");
        assert!(cfg.ca_pem.is_empty());
        assert!(cfg.client_cert_pem.is_empty());
        assert!(cfg.client_key_pem.is_empty());
    }

    // Truncated client config wire must return Err, never panic.
    assert!(parse_tls_client_config_wire(&[]).is_err());
    assert!(parse_tls_client_config_wire(&wire[..10]).is_err());

    // ALPN wire parsing (empty and single-entry).
    assert!(parse_tls_alpn_wire(&[]).is_ok());
    let alpn_wire = [0u8, 1, 0, 2, b'h', b'2'];
    let parsed_alpn = parse_tls_alpn_wire(&alpn_wire);
    assert!(parsed_alpn.is_ok());
    assert!(parse_tls_alpn_wire(&alpn_wire[..5]).is_err());

    // Step payload encoder `[state, c_len(4), ..c, p_len(4), ..p]`.
    let step = encode_tls_io_step_payload(state, &[0xAA], &[0xBB, 0xCC]);
    assert!(step.is_ok());
    if let Ok(buf) = step {
        assert_eq!(buf.len(), 1 + 4 + 1 + 4 + 2);
        assert_eq!(buf[0], state);
        assert_eq!(buf[5], 0xAA);
        assert_eq!(buf[10], 0xBB);
        assert_eq!(buf[11], 0xCC);
    }

    // Session info encoder `[state, proto, alpn_len(2), ..alpn]`.
    let info = encode_tls_session_info_payload(state, proto, b"h2");
    assert!(info.is_ok());
    if let Ok(buf) = info {
        assert_eq!(buf, &[state, proto, 0, 2, b'h', b'2']);
    }

    // Pair encoder `[a_len(4), ..a, b_len(4), ..b]`.
    let pair = encode_len_prefixed_pair(b"ab", b"c");
    assert!(pair.is_ok());
    if let Ok(buf) = pair {
        assert_eq!(buf, &[0, 0, 0, 2, b'a', b'b', 0, 0, 0, 1, b'c']);
    }
}

/// Proves bignum parameter bounds guards (`validate_bignum_radix`,
/// `validate_bignum_shift`, `validate_bignum_pow_exp`) are total and exact.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(20))]
pub(super) fn proof_batteries_bignum_validation_and_encoding() {
    let radix: i64 = kani::any();
    match validate_bignum_radix(radix) {
        Ok(r) => {
            assert!((2..=36).contains(&radix));
            assert_eq!(i64::from(r), radix);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(2..=36).contains(&radix));
        }
    }

    let shift: i64 = kani::any();
    match validate_bignum_shift(shift) {
        Ok(s) => {
            assert!((0..=MAX_BIGNUM_SHIFT).contains(&shift));
            assert_eq!(s as i64, shift);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=MAX_BIGNUM_SHIFT).contains(&shift));
        }
    }

    let exp: i64 = kani::any();
    match validate_bignum_pow_exp(exp) {
        Ok(e) => {
            assert!((0..=MAX_BIGNUM_POW_EXP).contains(&exp));
            assert_eq!(i64::from(e), exp);
        }
        Err((code, _)) => {
            assert!(code != 0);
            assert!(!(0..=MAX_BIGNUM_POW_EXP).contains(&exp));
        }
    }
}

/// Runs all battery Kani harnesses with default inputs for `--features kani-check`
/// Clippy/Miri smoke coverage.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_endian_word_offset();
    proof_battery_input_adapter();
    proof_battery_output_adapter();
    proof_batteries_wire_read_and_alloc_u8_array();
    proof_batteries_wire_ok_and_err_encoding();
    proof_batteries_crypto_param_and_bounds_guards();
    proof_batteries_compress_param_and_limit_guards();
    proof_batteries_regex_flags_and_wire_payloads();
    proof_batteries_mem_ct_eq_and_volatile_wipe();
    proof_batteries_mem_secret_bytes();
    proof_batteries_mem_secret_bytes_copy();
    proof_batteries_tls_wire_parsing_and_encoding();
    proof_batteries_bignum_validation_and_encoding();
}
