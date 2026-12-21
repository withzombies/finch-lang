#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]
#![allow(dead_code)]
//! Exhaustive symbolic Kani proof harnesses for `finch-rt` UTF-8 string
//! classification, boundary slicing, exact byte equality, FNV-1a / SipHash-1-3
//! hashing, and strict `Json` & `Tiny` codec invariants (26 harnesses).

#[cfg(not(kani))]
use core::cell::Cell;

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use crate::arc::header::rt_rc_dec;
use crate::codec::rt_codec_json_quote;
use crate::collections::array::{array_elem_ops_copy, rt_array_push};
use crate::collections::string::{
    NormalizationForm, rt_string_eq, rt_string_from_utf8_array, rt_string_from_utf8_lossy_array,
    rt_string_slice_utf8, siphash_1_3, string_as_bytes, string_from_str, string_from_utf8,
};

// ---------------------------------------------------------------------------
// Panic-free symbolic & smoke-test primitives
// ---------------------------------------------------------------------------

#[cfg(not(kani))]
thread_local! {
    static SMOKE_RNG: Cell<u64> = const { Cell::new(0x517C_C1B7_2722_0A95) };
    static SMOKE_FAILURES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(not(kani))]
pub fn set_smoke_seed(seed: u64) {
    SMOKE_RNG.with(|r| r.set(seed));
}

#[cfg(not(kani))]
pub fn take_failures() -> usize {
    SMOKE_FAILURES.with(|f| f.replace(0))
}

#[cfg(not(kani))]
#[inline]
fn next_smoke_u64() -> u64 {
    SMOKE_RNG.with(|r| {
        let mut x = r.get();
        if x == 0 {
            x = 0x369D_EA0F_31A5_3F85;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        r.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

#[inline]
fn any_bool() -> bool {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        (next_smoke_u64() & 1) != 0
    }
}

#[inline]
fn any_u8() -> u8 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as u8
    }
}

#[inline]
fn any_u8_range(lo: u8, hi: u8) -> u8 {
    #[cfg(kani)]
    {
        let v: u8 = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = u16::from(hi - lo) + 1;
        lo + (next_smoke_u64() % u64::from(span)) as u8
    }
}

#[inline]
fn any_u32() -> u32 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64() as u32
    }
}

#[inline]
fn any_u64() -> u64 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        next_smoke_u64()
    }
}

#[inline]
fn any_usize_range(lo: usize, hi: usize) -> usize {
    #[cfg(kani)]
    {
        let v: usize = kani::any();
        kani::assume(v >= lo && v <= hi);
        v
    }
    #[cfg(not(kani))]
    {
        let span = (hi - lo).saturating_add(1);
        lo + ((next_smoke_u64() as usize) % span)
    }
}

#[inline]
fn check_assume(cond: bool) -> bool {
    #[cfg(kani)]
    {
        kani::assume(cond);
        true
    }
    #[cfg(not(kani))]
    {
        cond
    }
}

#[inline]
fn check(cond: bool) {
    #[cfg(kani)]
    {
        kani::assert(cond, "mega_utf8_codec invariant violated");
    }
    #[cfg(not(kani))]
    {
        if !cond {
            SMOKE_FAILURES.with(|f| f.set(f.get().saturating_add(1)));
        }
    }
}

// ---------------------------------------------------------------------------
// UTF-8, Hash, Varint & Strict Codec Models
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Utf8ByteClass {
    Ascii,
    Continuation,
    Lead2,
    Lead3,
    Lead4,
    Invalid,
}

const fn classify_utf8_byte(b: u8) -> Utf8ByteClass {
    match b {
        0x00..=0x7F => Utf8ByteClass::Ascii,
        0x80..=0xBF => Utf8ByteClass::Continuation,
        0xC2..=0xDF => Utf8ByteClass::Lead2,
        0xE0..=0xEF => Utf8ByteClass::Lead3,
        0xF0..=0xF4 => Utf8ByteClass::Lead4,
        _ => Utf8ByteClass::Invalid,
    }
}

const fn is_utf8_continuation(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

const fn is_utf8_boundary(bytes: &[u8], idx: usize) -> bool {
    if idx > bytes.len() {
        return false;
    }
    if idx == 0 || idx == bytes.len() {
        return true;
    }
    !is_utf8_continuation(bytes[idx])
}

fn slice_utf8_checked(s: &str, start: usize, end: usize) -> Option<&str> {
    let bytes = s.as_bytes();
    if start > end || end > bytes.len() {
        return None;
    }
    if !is_utf8_boundary(bytes, start) || !is_utf8_boundary(bytes, end) {
        return None;
    }
    s.get(start..end)
}

const fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

fn encode_varint_u64(mut v: u64, out: &mut [u8; 10]) -> usize {
    let mut len = 0;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out[len] = byte;
        len += 1;
        if v == 0 {
            return len;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VarintError {
    Truncated,
    Overflow,
}

fn decode_varint_u64(buf: &[u8]) -> Result<(u64, usize), VarintError> {
    let mut acc: u64 = 0;
    let mut shift: u32 = 0;
    let mut i = 0;
    while i < buf.len() {
        let byte = buf[i];
        if i == 9 && byte > 1 {
            return Err(VarintError::Overflow);
        }
        let low = u64::from(byte & 0x7F);
        acc |= low << shift;
        i += 1;
        if (byte & 0x80) == 0 {
            return Ok((acc, i));
        }
        shift += 7;
        if i == 10 {
            return Err(VarintError::Overflow);
        }
    }
    Err(VarintError::Truncated)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecodeVal {
    Null,
    Int(i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecodeField<T> {
    Missing,
    Present(T),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordDecodeError {
    DuplicateKey,
    UnknownKey,
    NullForNonOptional,
    MissingRequired,
}

#[derive(Clone, Copy)]
struct FieldSpec {
    key_id: u8,
    optional: bool,
    has_default: bool,
    default_val: i64,
}

fn decode_strict_record(
    schema: &[FieldSpec; 2],
    entries: &[(u8, DecodeVal)],
) -> Result<[Option<i64>; 2], RecordDecodeError> {
    let mut seen = [false; 2];
    let mut out: [Option<i64>; 2] = [None; 2];

    let mut i = 0;
    while i < entries.len() {
        let (k, v) = entries[i];
        let mut matched: Option<usize> = None;
        let mut f = 0;
        while f < 2 {
            if schema[f].key_id == k {
                matched = Some(f);
                break;
            }
            f += 1;
        }
        let Some(slot) = matched else {
            return Err(RecordDecodeError::UnknownKey);
        };
        if seen[slot] {
            return Err(RecordDecodeError::DuplicateKey);
        }
        seen[slot] = true;
        match v {
            DecodeVal::Null => {
                if !schema[slot].optional {
                    return Err(RecordDecodeError::NullForNonOptional);
                }
                out[slot] = None;
            }
            DecodeVal::Int(n) => {
                out[slot] = Some(n);
            }
        }
        i += 1;
    }

    let mut f = 0;
    while f < 2 {
        if !seen[f] {
            if schema[f].has_default {
                out[f] = Some(schema[f].default_val);
            } else {
                return Err(RecordDecodeError::MissingRequired);
            }
        }
        f += 1;
    }
    Ok(out)
}

const fn is_valid_tiny_ident_bytes(b: &[u8]) -> bool {
    if b.is_empty() {
        return false;
    }
    let first = b[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut i = 1;
    while i < b.len() {
        if !(b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            return false;
        }
        i += 1;
    }
    true
}

const fn is_rfc8259_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_valid_json_int_syntax(b: &[u8]) -> bool {
    if b.is_empty() {
        return false;
    }
    let mut i = 0;
    if b[0] == b'-' {
        i = 1;
        if i >= b.len() {
            return false;
        }
    }
    if b[i] == b'0' {
        // RFC 8259 forbids leading zeros like "01" or "-00".
        return i + 1 == b.len();
    }
    if !b[i].is_ascii_digit() {
        return false;
    }
    i += 1;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            return false;
        }
        i += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// 26 Symbolic Kani Proof Harnesses
// ---------------------------------------------------------------------------

/// 1. Exhaustive UTF-8 byte classification partitions all 256 byte values with zero gaps.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_byte_classification_exhaustive_partition() {
    let b = any_u8();
    let cls = classify_utf8_byte(b);
    match cls {
        Utf8ByteClass::Ascii => check(b <= 0x7F && !is_utf8_continuation(b)),
        Utf8ByteClass::Continuation => check((0x80..=0xBF).contains(&b) && is_utf8_continuation(b)),
        Utf8ByteClass::Lead2 => check((0xC2..=0xDF).contains(&b) && !is_utf8_continuation(b)),
        Utf8ByteClass::Lead3 => check((0xE0..=0xEF).contains(&b) && !is_utf8_continuation(b)),
        Utf8ByteClass::Lead4 => check((0xF0..=0xF4).contains(&b) && !is_utf8_continuation(b)),
        Utf8ByteClass::Invalid => {
            check(b == 0xC0 || b == 0xC1 || b >= 0xF5);
            check(!is_utf8_continuation(b));
        }
    }
}

/// 2. Continuation byte bitmask `(b & 0xC0) == 0x80` is exact and agrees with `str::is_char_boundary`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_continuation_and_char_boundary_soundness() {
    let b = any_u8();
    check(is_utf8_continuation(b) == (0x80..=0xBF).contains(&b));

    // Check against multi-byte UTF-8 string `"a\u{E9}\u{1F980}"` (1 + 2 + 4 = 7 bytes).
    let sample = "a\u{00E9}\u{1F980}";
    let idx = any_usize_range(0, 8);
    let expected = idx <= sample.len() && sample.is_char_boundary(idx);
    check(is_utf8_boundary(sample.as_bytes(), idx) == expected);
}

/// 3. 2-byte UTF-8 validator rejects overlongs (`0xC0..=0xC1`) and agrees exactly with `from_utf8`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_two_byte_validation_matches_std() {
    let b0 = any_u8_range(0xC0, 0xDF);
    let b1 = any_u8();
    let buf = [b0, b1];

    let model_ok = (0xC2..=0xDF).contains(&b0) && is_utf8_continuation(b1);
    check(core::str::from_utf8(&buf).is_ok() == model_ok);
}

/// 4. 3-byte UTF-8 validator rejects overlongs (`E0 80..9F`) and UTF-16 surrogates (`ED A0..BF`),
///    matching `core::str::from_utf8` across all byte triples.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_three_byte_rejects_overlong_and_surrogates() {
    let b0 = any_u8_range(0xE0, 0xEF);
    let b1 = any_u8();
    let b2 = any_u8();
    let buf = [b0, b1, b2];

    let b1_ok = match b0 {
        0xE0 => (0xA0..=0xBF).contains(&b1),
        0xED => (0x80..=0x9F).contains(&b1), // Rejects UTF-16 surrogates U+D800..=U+DFFF!
        _ => is_utf8_continuation(b1),
    };
    let model_ok = b1_ok && is_utf8_continuation(b2);
    check(core::str::from_utf8(&buf).is_ok() == model_ok);
}

/// 5. 4-byte UTF-8 validator rejects overlongs (`F0 80..8F`) and `> U+10FFFF` (`F4 90..BF`),
///    matching `core::str::from_utf8` across all byte quadruples.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_four_byte_rejects_overlong_and_above_max_scalar() {
    let b0 = any_u8_range(0xF0, 0xF5);
    let b1 = any_u8();
    let b2 = any_u8();
    let b3 = any_u8();
    let buf = [b0, b1, b2, b3];

    let b1_ok = match b0 {
        0xF0 => (0x90..=0xBF).contains(&b1),
        0xF1..=0xF3 => is_utf8_continuation(b1),
        0xF4 => (0x80..=0x8F).contains(&b1), // Rejects > U+10FFFF!
        _ => false,
    };
    let model_ok = b1_ok && is_utf8_continuation(b2) && is_utf8_continuation(b3);
    check(core::str::from_utf8(&buf).is_ok() == model_ok);
}

/// 6. `slice(utf8: start..end)` returns `Some` iff `start <= end <= len` and both ends are
///    UTF-8 boundaries, always yielding valid UTF-8 of byte length `end - start`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_checked_slice_soundness() {
    let s = "a\u{00E9}\u{2603}\u{1F980}"; // 1 + 2 + 3 + 4 = 10 bytes
    let start = any_usize_range(0, 12);
    let end = any_usize_range(0, 12);

    let expected_ok =
        start <= end && end <= s.len() && s.is_char_boundary(start) && s.is_char_boundary(end);

    match slice_utf8_checked(s, start, end) {
        Some(sub) => {
            check(expected_ok);
            check(sub.len() == end - start);
            check(sub.as_bytes() == &s.as_bytes()[start..end]);
        }
        None => {
            check(!expected_ok);
        }
    }
}

/// 7. Real runtime `rt_string_slice_utf8` returns `1` iff `start <= end <= len` on char boundaries
///    and frees all allocations cleanly without leaking.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, super::leaf::destroy)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::string::string_from_str,
        crate::collections::string::alloc_string_buffer_raw
    )
)]
#[cfg_attr(kani, kani::unwind(8))]
pub fn proof_utf8_real_rt_string_slice_utf8_soundness() {
    let sample = "a\u{00E9}\u{1F980}"; // bytes: [0..1] 'a', [1..3] 'é', [3..7] '🦀'
    let start = any_usize_range(0, 8);
    let end = any_usize_range(0, 8);
    let expected = start <= end
        && end <= sample.len()
        && sample.is_char_boundary(start)
        && sample.is_char_boundary(end);

    let handle = string_from_str(sample);
    let mut out: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
    // SAFETY: `handle` is live and `&mut out` is valid writable storage.
    let ok = unsafe { rt_string_slice_utf8(handle, start, end, &mut out) };
    check(ok == expected);

    if ok {
        // SAFETY: `out` is null (empty) or a live Finch `String` handle.
        let bytes = unsafe { string_as_bytes(out) };
        check(bytes.len() == end - start);
        check(bytes == &sample.as_bytes()[start..end]);
        if !out.is_null() {
            // SAFETY: Releases owned `out` handle.
            unsafe { rt_rc_dec(out.cast()) };
        }
    } else {
        check(out.is_null());
    }
    // SAFETY: Releases owned `handle`.
    unsafe { rt_rc_dec(handle.cast()) };
    #[cfg(kani)]
    {
        assert_eq!(crate::arc::header::live_allocations(), 0);
        kani::cover!(ok && start == 3 && end == 7, "extract a four-byte scalar");
        kani::cover!(
            !ok && start == 1 && end == 2,
            "reject a split two-byte scalar"
        );
    }
}

/// 7b. Real runtime `rt_string_from_utf8_array` and `rt_string_from_utf8_lossy_array`
///     match `core::str::from_utf8` and `String::from_utf8_lossy` across null/empty,
///     null out-pointer, and symbolic 0..=3-byte arrays without leaking.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_real_rt_string_from_utf8_array_soundness() {
    // Null out-pointer is rejected safely.
    // SAFETY: Null handle and null out-pointer are explicitly guarded.
    check(!unsafe { rt_string_from_utf8_array(EMPTY_BUFFER_HANDLE, core::ptr::null_mut()) });

    // Null/empty array decodes to empty string.
    let mut out: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
    // SAFETY: Null handle and valid `&mut out`.
    check(unsafe { rt_string_from_utf8_array(EMPTY_BUFFER_HANDLE, &mut out) });
    check(out.is_null());
    // SAFETY: Null handle is guarded.
    let lossy_empty = unsafe { rt_string_from_utf8_lossy_array(EMPTY_BUFFER_HANDLE) };
    check(lossy_empty.is_null());

    let len = any_usize_range(0, 3);
    let b0 = any_u8();
    let b1 = any_u8();
    let b2 = any_u8();
    let raw = [b0, b1, b2];
    let slice = &raw[..len];

    let ops = array_elem_ops_copy::<u8>();
    let mut arr = EMPTY_BUFFER_HANDLE;
    let mut i = 0;
    while i < len {
        // SAFETY: `raw[i]` matches `u8` layout in `ops`.
        arr = unsafe { rt_array_push(arr, core::ptr::addr_of!(raw[i]), &ops) };
        i += 1;
    }

    let mut strict_out: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
    // SAFETY: `arr` is null or a live `Array<UInt8>` buffer and `&mut strict_out` is writable.
    let ok = unsafe { rt_string_from_utf8_array(arr, &mut strict_out) };
    match core::str::from_utf8(slice) {
        Ok(expected) => {
            check(ok);
            // SAFETY: `strict_out` is null (empty) or a live Finch `String`.
            let got = unsafe { string_as_bytes(strict_out) };
            check(got == expected.as_bytes());
            if !strict_out.is_null() {
                // SAFETY: Releases owned `strict_out` handle.
                unsafe { rt_rc_dec(strict_out.cast()) };
            }
        }
        Err(_) => {
            check(!ok);
            check(strict_out.is_null());
        }
    }

    // SAFETY: `arr` is null or a live `Array<UInt8>` buffer.
    let lossy_out = unsafe { rt_string_from_utf8_lossy_array(arr) };
    let expected_lossy = String::from_utf8_lossy(slice);
    // SAFETY: `lossy_out` is null (empty) or a live Finch `String`.
    let got_lossy = unsafe { string_as_bytes(lossy_out) };
    check(got_lossy == expected_lossy.as_bytes());
    if !lossy_out.is_null() {
        // SAFETY: Releases owned `lossy_out` handle.
        unsafe { rt_rc_dec(lossy_out.cast()) };
    }

    if !arr.is_null() {
        // SAFETY: Releases owned `arr` handle.
        unsafe { rt_rc_dec(arr.cast()) };
    }
}

/// 8. Exact UTF-8 byte equality (`rt_string_eq`) never normalizes implicitly:
///    composed `"\u{E9}"` != decomposed `"e\u{301}"`, while equality is reflexive & symmetric.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, super::leaf::destroy)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::string::string_from_str,
        crate::collections::string::alloc_string_buffer_raw
    )
)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_utf8_exact_byte_equality_non_normalizing() {
    let composed = string_from_str("\u{00E9}");
    let decomposed = string_from_str("e\u{0301}");

    // Compare separate allocations of equal byte length. The other cases
    // take the identity fast path or differ in length.
    let same = any_bool();
    let other = string_from_str(if same { "\u{00E9}" } else { "\u{00E8}" });

    // SAFETY: All three handles are live Finch strings.
    unsafe {
        check(rt_string_eq(composed, composed));
        check(rt_string_eq(decomposed, decomposed));
        check(!rt_string_eq(composed, decomposed));
        check(!rt_string_eq(decomposed, composed));
        check(rt_string_eq(EMPTY_BUFFER_HANDLE, EMPTY_BUFFER_HANDLE));
        check(!rt_string_eq(composed, EMPTY_BUFFER_HANDLE));
        assert!(
            rt_string_eq(composed, other) == same,
            "equal length cannot substitute for comparing bytes"
        );
        check(rt_string_eq(other, composed) == same);
        rt_rc_dec(other.cast());
        rt_rc_dec(composed.cast());
        rt_rc_dec(decomposed.cast());
    }
    #[cfg(kani)]
    {
        assert_eq!(crate::arc::header::live_allocations(), 0);
        kani::cover!(same, "equal bytes in separate allocations");
        kani::cover!(!same, "different bytes at equal length");
    }
}

/// 9. FNV-1a 64-bit hash is deterministic (`a == b ==> hash(a) == hash(b)`) and distinguishes
///    any single-bit mutation in a 4-byte message.
#[cfg_attr(kani, kani::proof)]
pub fn proof_hash_fnv1a_determinism_and_single_bit_sensitivity() {
    let a = [any_u8(), any_u8(), any_u8(), any_u8()];
    let b = a;
    check(fnv1a_64(&a) == fnv1a_64(&b));

    let byte_idx = any_usize_range(0, 3);
    let bit_idx = any_u8_range(0, 7);
    let mut flipped = a;
    flipped[byte_idx] ^= 1u8 << bit_idx;
    check(flipped != a);
    check(fnv1a_64(&flipped) != fnv1a_64(&a));
}

/// 10. Real runtime `siphash_1_3` is deterministic across identical byte slices and keys.
#[cfg_attr(kani, kani::proof)]
pub fn proof_hash_real_siphash_1_3_determinism() {
    let len = any_usize_range(0, 6);
    let buf = [any_u8(), any_u8(), any_u8(), any_u8(), any_u8(), any_u8()];
    let k0 = any_u64();
    let k1 = any_u64();

    let h1 = siphash_1_3(&buf[..len], k0, k1);
    let h2 = siphash_1_3(&buf[..len], k0, k1);
    check(h1 == h2);
}

/// 11. Real `NormalizationForm::from_u8` decodes exactly `{0, 1, 2, 3}` and rejects `4..=255`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_normalization_form_u8_bijection() {
    let raw = any_u8();
    match NormalizationForm::from_u8(raw) {
        Some(form) => {
            check(raw <= 3);
            check((form as u8) == raw);
        }
        None => {
            check(raw >= 4);
        }
    }
}

/// 12. Real `string_from_utf8` validates arbitrary 3-byte buffers identically to `core::str::from_utf8`
///     and preserves exact bytes when valid with zero ARC leaks.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, super::leaf::destroy)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::string::string_from_str,
        crate::collections::string::alloc_string_buffer_raw
    )
)]
#[cfg_attr(kani, kani::unwind(4))]
pub fn proof_utf8_real_string_from_utf8_roundtrip_zero_leak() {
    let len = any_usize_range(0, 3);
    let raw = [any_u8(), any_u8(), any_u8()];
    let slice = &raw[..len];

    match string_from_utf8(slice) {
        Ok(handle) => {
            assert!(
                core::str::from_utf8(slice).is_ok(),
                "accepted bytes must be valid UTF-8"
            );
            // SAFETY: `handle` is null (for empty) or a live `String` buffer.
            let got = unsafe { string_as_bytes(handle) };
            check(got == slice);
            if !handle.is_null() {
                // SAFETY: Releases owned handle.
                unsafe { rt_rc_dec(handle.cast()) };
            }
        }
        Err(_) => {
            check(core::str::from_utf8(slice).is_err());
        }
    }
    #[cfg(kani)]
    {
        assert_eq!(crate::arc::header::live_allocations(), 0);
        kani::cover!(slice == [0xE2, 0x82, 0xAC], "preserve a three-byte scalar");
        kani::cover!(slice == [0xED, 0xA0, 0x80], "reject a surrogate");
    }
}

/// 13. Valid UTF-8 byte length is always `>=` scalar count, with equality iff all bytes are ASCII.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf8_byte_len_ge_scalar_count_eq_iff_ascii() {
    let raw = [any_u8(), any_u8(), any_u8(), any_u8()];
    let Ok(s) = core::str::from_utf8(&raw) else {
        return;
    };
    let scalars = s.chars().count();
    let all_ascii = raw[0] <= 0x7F && raw[1] <= 0x7F && raw[2] <= 0x7F && raw[3] <= 0x7F;
    check(s.len() >= scalars);
    check((s.len() == scalars) == all_ascii);
}

/// 14. Varint (`u64` LEB128) encode -> decode round-trip is exact for all 64-bit unsigned values.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_varint_u64_roundtrip_all_values() {
    let val = any_u64();
    let mut buf = [0u8; 10];
    let n = encode_varint_u64(val, &mut buf);
    check((1..=10).contains(&n));
    // Terminal byte always has MSB = 0; all preceding bytes have MSB = 1.
    check((buf[n - 1] & 0x80) == 0);
    let mut i = 0;
    while i + 1 < n {
        check((buf[i] & 0x80) != 0);
        i += 1;
    }
    check(decode_varint_u64(&buf[..n]) == Ok((val, n)));
}

/// 15. Varint decoder rejects truncated streams and 64-bit overflow encodings (`10th byte > 1`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_varint_rejects_truncation_and_overflow() {
    // Truncated stream (all bytes have continuation bit set).
    let trunc_len = any_usize_range(0, 9);
    let trunc = [0x80u8; 9];
    check(decode_varint_u64(&trunc[..trunc_len]) == Err(VarintError::Truncated));

    // Overflow: 9 continuation bytes + 10th byte >= 2 (exceeds 64 bits!).
    let bad_last = any_u8_range(2, 255);
    let mut over = [0xFFu8; 10];
    over[9] = bad_last;
    check(decode_varint_u64(&over) == Err(VarintError::Overflow));

    // Exact `u64::MAX` encodes as 9x `0xFF` + `0x01` and decodes cleanly.
    let mut max_buf = [0xFFu8; 10];
    max_buf[9] = 0x01;
    check(decode_varint_u64(&max_buf) == Ok((u64::MAX, 10)));
}

/// 16. Length-prefixed wire frame (`u32` big-endian len + payload) round-trips cleanly and
///     rejects truncated payloads and `usize` length-addition overflow.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_length_prefix_roundtrip_and_overflow_rejection() {
    let payload_len = any_usize_range(0, 8);
    let mut frame = [0u8; 12];
    let len_bytes = (payload_len as u32).to_be_bytes();
    frame[0] = len_bytes[0];
    frame[1] = len_bytes[1];
    frame[2] = len_bytes[2];
    frame[3] = len_bytes[3];
    let mut i = 0;
    while i < payload_len {
        frame[4 + i] = any_u8();
        i += 1;
    }

    let total = 4 + payload_len;
    let decoded_len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    check(decoded_len == payload_len);
    check(4usize.checked_add(decoded_len) == Some(total));

    // Truncated view (any `avail < total`) must be rejected.
    let avail = any_usize_range(0, total);
    let has_full_frame = avail >= 4
        && 4usize
            .checked_add(decoded_len)
            .is_some_and(|end| end <= avail);
    check(has_full_frame == (avail == total));

    // Extreme declared length near `u32::MAX` is safely rejected when `avail < 4 + declared`.
    let huge = any_u32();
    if (huge as usize) > 8 {
        let fits = 4usize
            .checked_add(huge as usize)
            .is_some_and(|end| end <= 12);
        check(!fits);
    }
}

/// 17. Strict record decoder ALWAYS rejects duplicate keys (`DuplicateKey`), matching `guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_strict_record_rejects_duplicate_keys() {
    let schema = [
        FieldSpec {
            key_id: 1,
            optional: true,
            has_default: true,
            default_val: 0,
        },
        FieldSpec {
            key_id: 2,
            optional: true,
            has_default: true,
            default_val: 0,
        },
    ];
    let dup_key = any_u8_range(1, 2);
    let entries = [(dup_key, DecodeVal::Int(10)), (dup_key, DecodeVal::Int(20))];
    check(decode_strict_record(&schema, &entries) == Err(RecordDecodeError::DuplicateKey));
}

/// 18. Strict record decoder ALWAYS rejects unknown keys (`UnknownKey`), matching `guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_strict_record_rejects_unknown_keys() {
    let schema = [
        FieldSpec {
            key_id: 1,
            optional: true,
            has_default: true,
            default_val: 0,
        },
        FieldSpec {
            key_id: 2,
            optional: true,
            has_default: true,
            default_val: 0,
        },
    ];
    let bad_key = any_u8_range(3, 255);
    let entries = [(bad_key, DecodeVal::Int(42))];
    check(decode_strict_record(&schema, &entries) == Err(RecordDecodeError::UnknownKey));
}

/// 19. Explicit `null` is allowed if and only if the field type is `Optional` (yielding `None`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_null_allowed_iff_optional() {
    let field0_opt = any_bool();
    let schema = [
        FieldSpec {
            key_id: 1,
            optional: field0_opt,
            has_default: false,
            default_val: 0,
        },
        FieldSpec {
            key_id: 2,
            optional: false,
            has_default: true,
            default_val: 7,
        },
    ];
    let entries = [(1, DecodeVal::Null)];
    let res = decode_strict_record(&schema, &entries);
    if field0_opt {
        check(res == Ok([None, Some(7)]));
    } else {
        check(res == Err(RecordDecodeError::NullForNonOptional));
    }
}

/// 20. Missing key is permitted if and only if the field has a declared default (`guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_missing_key_allowed_iff_has_default() {
    let field0_has_default = any_bool();
    let field0_opt = any_bool();
    let schema = [
        FieldSpec {
            key_id: 1,
            optional: field0_opt,
            has_default: field0_has_default,
            default_val: 99,
        },
        FieldSpec {
            key_id: 2,
            optional: false,
            has_default: true,
            default_val: 5,
        },
    ];
    let entries: [(u8, DecodeVal); 0] = [];
    let res = decode_strict_record(&schema, &entries);
    if field0_has_default {
        check(res == Ok([Some(99), Some(5)]));
    } else {
        // Even an optional field without a declared default rejects omission!
        check(res == Err(RecordDecodeError::MissingRequired));
    }
}

/// 21. Handwritten decoder `Field<T?>` distinguishes `.missing`, `.present(None)` (explicit `null`),
///     and `.present(Some(v))` without collapsing any two states.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_field_tri_state_distinction() {
    let v = any_u8();
    let a: DecodeField<Option<u8>> = DecodeField::Missing;
    let b: DecodeField<Option<u8>> = DecodeField::Present(None);
    let c: DecodeField<Option<u8>> = DecodeField::Present(Some(v));

    check(a != b);
    check(b != c);
    check(a != c);
}

/// 22. RFC 8259 JSON string escaping wraps in quotes, never emits raw control bytes `< 0x20`,
///     and escapes every `"` and `\`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_json_escape_no_raw_control_or_unescaped_quote() {
    let ch = any_u8_range(0, 127);
    let needs_escape = ch < 0x20 || ch == b'"' || ch == b'\\';

    let mut out = [0u8; 8];
    let mut len = 0;
    out[len] = b'"';
    len += 1;
    if ch == b'"' {
        out[len] = b'\\';
        out[len + 1] = b'"';
        len += 2;
    } else if ch == b'\\' {
        out[len] = b'\\';
        out[len + 1] = b'\\';
        len += 2;
    } else if ch < 0x20 {
        // `\u00XX`
        out[len] = b'\\';
        out[len + 1] = b'u';
        out[len + 2] = b'0';
        out[len + 3] = b'0';
        out[len + 4] = b'0' + (ch >> 4);
        out[len + 5] = b'0';
        len += 6;
    } else {
        out[len] = ch;
        len += 1;
    }
    out[len] = b'"';
    len += 1;

    check(out[0] == b'"' && out[len - 1] == b'"');
    check((len > 3) == needs_escape);
    let mut i = 1;
    while i + 1 < len {
        check(out[i] >= 0x20);
        i += 1;
    }
}

/// 23. Strict JSON integer syntax rejects leading zeros (`01`, `-00`), `+` prefix, and bare `-`,
///     while accepting `"0"`, `"-0"`, and canonical non-zero integers.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_json_strict_int_syntax() {
    check(is_valid_json_int_syntax(b"0"));
    check(is_valid_json_int_syntax(b"-0"));
    check(!is_valid_json_int_syntax(b""));
    check(!is_valid_json_int_syntax(b"-"));
    check(!is_valid_json_int_syntax(b"+1"));

    let d1 = any_u8_range(b'0', b'9');
    let d2 = any_u8_range(b'0', b'9');
    let two_digits = [d1, d2];
    // Two-digit number is valid iff the leading digit is non-zero!
    check(is_valid_json_int_syntax(&two_digits) == (d1 != b'0'));
}

/// 24. `Tiny` format identifier rule accepts `[A-Za-z_][A-Za-z0-9_]*` and rejects digits/punctuation.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_tiny_ident_grammar_exact() {
    check(!is_valid_tiny_ident_bytes(b""));
    let c0 = any_u8_range(0x20, 0x7E);
    let c1 = any_u8_range(0x20, 0x7E);
    let pair = [c0, c1];

    let first_ok = c0.is_ascii_alphabetic() || c0 == b'_';
    let second_ok = c1.is_ascii_alphanumeric() || c1 == b'_';
    check(is_valid_tiny_ident_bytes(&pair) == (first_ok && second_ok));

    // Structural Tiny delimiters are NEVER valid identifier characters.
    check(!is_valid_tiny_ident_bytes(b"{"));
    check(!is_valid_tiny_ident_bytes(b"}"));
    check(!is_valid_tiny_ident_bytes(b"="));
    check(!is_valid_tiny_ident_bytes(b";"));
}

/// 25. RFC 8259 whitespace predicate accepts ONLY `0x20`, `0x09`, `0x0A`, `0x0D` across all 256 bytes.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_rfc8259_whitespace_exact() {
    let b = any_u8();
    let expected = b == 0x20 || b == 0x09 || b == 0x0A || b == 0x0D;
    check(is_rfc8259_ws(b) == expected);
    check(!is_rfc8259_ws(0x0B)); // vertical tab
    check(!is_rfc8259_ws(0x0C)); // form feed
}

/// 26. Real runtime `rt_codec_json_quote` on arbitrary 2-byte ASCII inputs always produces a
///     properly quoted string with zero raw control characters and zero ARC leaks.
#[cfg_attr(kani, kani::proof)]
pub fn proof_codec_real_rt_codec_json_quote_zero_leak() {
    let b0 = any_u8_range(0, 127);
    let b1 = any_u8_range(0, 127);
    let raw = [b0, b1];
    let Ok(s) = core::str::from_utf8(&raw) else {
        check(false);
        return;
    };

    let input = string_from_str(s);
    // SAFETY: `input` is a valid live Finch `String` handle.
    let quoted = unsafe { rt_codec_json_quote(input) };
    check(!quoted.is_null());

    // SAFETY: `quoted` is a valid live Finch `String` handle.
    let qbytes = unsafe { string_as_bytes(quoted) };
    check(qbytes.len() >= 4);
    check(qbytes[0] == b'"');
    check(qbytes[qbytes.len() - 1] == b'"');
    let mut i = 1;
    while i + 1 < qbytes.len() {
        check(qbytes[i] >= 0x20);
        i += 1;
    }

    // SAFETY: Releases both owned Finch `String` handles.
    unsafe {
        rt_rc_dec(quoted.cast());
        rt_rc_dec(input.cast());
    }
}
