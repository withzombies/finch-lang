//! Crate-dependency-free C-ABI wire format, buffer reading/allocation kernels,
//! and pure parameter validation helpers for `finch-rt` batteries (`crypto`,
//! `hash`, `compress`, `regex`).
//!
//! Compiled unconditionally (even when `--no-default-features` disables the
//! third-party battery crates under Miri/Kani) so every `unsafe` pointer/buffer
//! operation and wire encoding invariant is verified directly by Kani (CBMC)
//! and Miri (Stacked + Tree Borrows).

use finch_abi::{BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};

#[cfg(any(feature = "batteries", kani, feature = "kani-check", test))]
use crate::collections::array::array_elem_ops_copy;
#[cfg(any(feature = "batteries", test))]
use crate::collections::array::rt_array_new;
#[cfg(any(kani, feature = "kani-check"))]
use crate::collections::array::{ARRAY_ACYCLIC_DESC, alloc_array_buffer_raw};
use crate::collections::array::{
    ARRAY_ACYCLIC_TYPE_ID, ARRAY_CYCLIC_TYPE_ID, array_elem_ptr, array_meta_ptr,
};
use crate::collections::string::{STRING_TYPE_ID, string_as_bytes, string_as_str};

/// Error code for AEAD authentication failure (`[0, 1, .."authentication failed"]`).
pub const ERR_AUTH_FAILED: u8 = 1;
/// Error code for invalid argument, algorithm, key/nonce/salt length, UTF-8, or low-order DH output.
pub const ERR_INVALID_INPUT: u8 = 2;
/// Error code for size or output limit exceeded (e.g., `random_bytes > 64 MiB`, `max_out` zip bomb).
pub const ERR_LIMIT_EXCEEDED: u8 = 3;
/// Error code for internal / OS CSPRNG / codec I/O failure.
pub const ERR_INTERNAL: u8 = 4;
/// Error code for invalid regular expression syntax or compile limit failure.
pub const ERR_REGEX_SYNTAX: u8 = 5;

/// Maximum byte count accepted by `rt_batt_crypto_random_bytes` (64 MiB).
pub const MAX_RANDOM_BYTES: i64 = 64 * 1024 * 1024;

/// Maximum output byte length accepted by `rt_batt_crypto_hkdf_sha256` (`255 * 32`).
pub const MAX_HKDF_SHA256_LEN: i64 = 255 * 32;

/// Minimum raw salt length in bytes accepted by `rt_batt_crypto_argon2id_hash`.
pub const MIN_ARGON2_SALT_LEN: usize = 8;

/// Maximum decompressed output cap accepted by `rt_batt_decompress` (avoid `u64::MAX` overflow on `+ 1`).
pub const MAX_DECOMPRESS_LIMIT: i64 = i64::MAX - 1;

/// Decoded regex option flags (`bit0=case_insensitive, bit1=multi_line, bit2=dot_matches_newline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegexFlags {
    /// Bit 0 (`0x1`): ASCII/Unicode case-insensitive matching.
    pub case_insensitive: bool,
    /// Bit 1 (`0x2`): `^` and `$` match line boundaries.
    pub multi_line: bool,
    /// Bit 2 (`0x4`): `.` matches `\n`.
    pub dot_matches_newline: bool,
}

impl RegexFlags {
    /// Canonical packed bitmask (`0..=7`) suitable for regex cache keys.
    #[inline]
    pub const fn bits(self) -> u8 {
        (self.case_insensitive as u8)
            | ((self.multi_line as u8) << 1)
            | ((self.dot_matches_newline as u8) << 2)
    }
}

// ---------------------------------------------------------------------------
// Unsafe Buffer Read & Allocation Kernels (Verified Directly by Kani & Miri)
// ---------------------------------------------------------------------------

/// Borrows the raw byte slice from a Finch `Array<UInt8>` or `String` handle.
///
/// - `null` (`EMPTY_BUFFER_HANDLE`) safely returns `&[]`.
/// - Dispatches on `TypeDesc::type_id` so both Finch `[UInt8]` and `String`
///   buffers are read safely without ever crossing layout boundaries.
/// - For `Array` buffers whose element size is not `1`, returns `&[]` instead of
///   reading out of bounds.
///
/// # Safety
/// If `obj` is non-null, it must point to a valid, live Finch `BufferHeader`
/// (`String` or `Array`) for the duration of `'a`.
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub(crate) unsafe fn read_bytes_obj<'a>(obj: *const ObjHeader) -> &'a [u8] {
    if obj.is_null() {
        return &[];
    }
    let bh = obj.cast::<BufferHeader>();
    // SAFETY: Caller guarantees non-null `obj` points to a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (type_id, len) = unsafe { ((*bh).header.desc().type_id, (*bh).len) };
    if len == 0 {
        return &[];
    }
    if type_id == STRING_TYPE_ID {
        // SAFETY: `type_id == STRING_TYPE_ID` confirms `bh` is a live Finch `String`.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        return unsafe { string_as_bytes(bh) };
    }
    if type_id == ARRAY_ACYCLIC_TYPE_ID || type_id == ARRAY_CYCLIC_TYPE_ID {
        // SAFETY: `bh` is a live `Array` buffer with `ArrayMeta` at `BUFFER_HEADER_SIZE`.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        let meta = unsafe { *array_meta_ptr(bh.cast_mut()) };
        if meta.ops.elem_size != 1 {
            return &[];
        }
        // SAFETY: `meta.ops.elem_size == 1` and `len <= (*bh).cap`, so `len` bytes
        // starting at `meta.data_offset` are initialized and valid for `'a`.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        return unsafe {
            let data = array_elem_ptr(bh.cast_mut(), &meta, 0).cast_const();
            core::slice::from_raw_parts(data, len)
        };
    }
    // Defensive fallback: unknown non-buffer `ObjHeader` returns empty slice.
    let _ = BUFFER_HEADER_SIZE;
    &[]
}

/// Borrows a Finch `String` or UTF-8 `Array<UInt8>` handle as `&str`.
///
/// - `null` (`EMPTY_BUFFER_HANDLE`) safely returns `Ok("")`.
/// - `String` handles are already UTF-8 validated on creation.
/// - `Array<UInt8>` handles are validated with `core::str::from_utf8`.
///
/// # Safety
/// If `obj` is non-null, it must point to a valid, live Finch `BufferHeader`
/// (`String` or `Array<UInt8>`) for the duration of `'a`.
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub(crate) unsafe fn read_str_obj<'a>(
    obj: *const ObjHeader,
) -> Result<&'a str, core::str::Utf8Error> {
    if obj.is_null() {
        return Ok("");
    }
    let bh = obj.cast::<BufferHeader>();
    // SAFETY: Caller guarantees non-null `obj` points to a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let type_id = unsafe { (*bh).header.desc().type_id };
    if type_id == STRING_TYPE_ID {
        // SAFETY: `bh` is a live validated Finch `String` buffer.
        // KANI: proof_batteries_wire_read_and_alloc_u8_array
        return Ok(unsafe { string_as_str(bh) });
    }
    // SAFETY: Caller guarantees `obj` is a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let bytes = unsafe { read_bytes_obj(obj) };
    core::str::from_utf8(bytes)
}

/// Copies `prefix` followed by `payload` into a freshly allocated, uniquely owned
/// `Array<UInt8>` buffer and sets `(*bh).len = prefix.len() + payload.len()`.
///
/// # Safety
/// - `bh` must be a freshly allocated, non-null, uniquely owned `Array<UInt8>`
///   (`elem_size == 1`) with `(*bh).cap >= prefix.len() + payload.len()`.
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub(crate) unsafe fn fill_u8_array_from_parts(
    bh: *mut BufferHeader,
    prefix: &[u8],
    payload: &[u8],
) {
    let total = prefix.len() + payload.len();
    // SAFETY: Caller guarantees `bh` is a valid `Array<UInt8>` with capacity `>= total`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    unsafe {
        let meta = *array_meta_ptr(bh);
        let dst = array_elem_ptr(bh, &meta, 0);
        if !prefix.is_empty() {
            core::ptr::copy_nonoverlapping(prefix.as_ptr(), dst, prefix.len());
        }
        if !payload.is_empty() {
            core::ptr::copy_nonoverlapping(payload.as_ptr(), dst.add(prefix.len()), payload.len());
        }
        (*bh).len = total;
    }
}

/// Pure `Once`-free allocation kernel for an RC=1 `Array<UInt8>` holding `prefix || payload`.
///
/// Used directly by Kani proofs (avoiding global `std::sync::Once` hook registries)
/// and shares `fill_u8_array_from_parts` with production [`alloc_u8_array_from_parts`].
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn alloc_u8_array_raw_from_parts(prefix: &[u8], payload: &[u8]) -> *mut ObjHeader {
    let Some(total) = prefix.len().checked_add(payload.len()) else {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    };
    if total == 0 {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    }
    let ops = array_elem_ops_copy::<u8>();
    let bh = alloc_array_buffer_raw(total, ops, &ARRAY_ACYCLIC_DESC);
    if bh.is_null() {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    }
    // SAFETY: `bh` was just allocated with capacity `total` and `u8` element layout.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    unsafe {
        fill_u8_array_from_parts(bh, prefix, payload);
    }
    bh.cast::<ObjHeader>()
}

/// Allocates a production RC=1 Finch `[UInt8]` (`BufferHeader`, `elem_size = 1`,
/// variable-storage free hook registered) containing `prefix || payload`.
///
/// Returns `EMPTY_BUFFER_HANDLE` (`null`) when `prefix.len() + payload.len() == 0`.
#[cfg(any(feature = "batteries", test))]
pub(crate) fn alloc_u8_array_from_parts(prefix: &[u8], payload: &[u8]) -> *mut ObjHeader {
    let Some(total) = prefix.len().checked_add(payload.len()) else {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    };
    if total == 0 {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    }
    let ops = array_elem_ops_copy::<u8>();
    // SAFETY: `&ops` points to a valid `ElemOps` table for `u8`.
    // KANI: proof_batteries_wire_ok_and_err_encoding
    let bh = unsafe { rt_array_new(total, &ops) };
    if bh.is_null() {
        return EMPTY_BUFFER_HANDLE.cast::<ObjHeader>();
    }
    // SAFETY: `bh` was freshly allocated with capacity `total` and `u8` element layout.
    // KANI: proof_batteries_wire_ok_and_err_encoding
    unsafe {
        fill_u8_array_from_parts(bh, prefix, payload);
    }
    bh.cast::<ObjHeader>()
}

/// Allocates a raw Finch `[UInt8]` buffer containing `bytes` (no wire tag).
#[cfg(any(feature = "batteries", test))]
pub(crate) fn alloc_u8_array(bytes: &[u8]) -> *mut ObjHeader {
    alloc_u8_array_from_parts(&[], bytes)
}

/// Allocates a wire success response `[1u8, ..payload]` as an RC=1 Finch `[UInt8]`.
#[cfg(any(feature = "batteries", test))]
pub(crate) fn wire_ok(payload: &[u8]) -> *mut ObjHeader {
    alloc_u8_array_from_parts(&[1u8], payload)
}

/// Allocates a wire error response `[0u8, err_code, ..utf8_msg]` as an RC=1 Finch `[UInt8]`.
#[cfg(any(feature = "batteries", test))]
pub(crate) fn wire_err(err_code: u8, msg: &str) -> *mut ObjHeader {
    alloc_u8_array_from_parts(&[0u8, err_code], msg.as_bytes())
}

/// `Once`-free raw wire success builder `[1u8, ..payload]` for Kani/Miri verification.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn wire_ok_raw(payload: &[u8]) -> *mut ObjHeader {
    alloc_u8_array_raw_from_parts(&[1u8], payload)
}

/// `Once`-free raw wire error builder `[0u8, err_code, ..utf8_msg]` for Kani/Miri verification.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn wire_err_raw(err_code: u8, msg: &str) -> *mut ObjHeader {
    alloc_u8_array_raw_from_parts(&[0u8, err_code], msg.as_bytes())
}

// ---------------------------------------------------------------------------
// Pure Parameter Validation & Wire Payload Encoders (Kani-Verified)
// ---------------------------------------------------------------------------

/// Validates `count` for `rt_batt_crypto_random_bytes` (`0 <= count <= 64 MiB`).
#[inline]
pub(crate) fn validate_random_bytes_count(count: i64) -> Result<usize, (u8, &'static str)> {
    if count < 0 {
        return Err((ERR_INVALID_INPUT, "random_bytes count must be non-negative"));
    }
    if count > MAX_RANDOM_BYTES {
        return Err((
            ERR_LIMIT_EXCEEDED,
            "random_bytes count exceeds 64 MiB limit",
        ));
    }
    usize::try_from(count).map_err(|_| (ERR_LIMIT_EXCEEDED, "random_bytes count out of range"))
}

/// Validates `out_len` for `rt_batt_crypto_hkdf_sha256` (`1 <= out_len <= 255 * 32`).
#[inline]
pub(crate) fn validate_hkdf_out_len(out_len: i64) -> Result<usize, (u8, &'static str)> {
    if !(1..=MAX_HKDF_SHA256_LEN).contains(&out_len) {
        return Err((ERR_INVALID_INPUT, "hkdf output length must be in 1..=8160"));
    }
    usize::try_from(out_len).map_err(|_| (ERR_INVALID_INPUT, "hkdf output length out of range"))
}

/// Validates AEAD algorithm (`0=chacha20poly1305`, `1=aes256gcm`), 32-byte key, and 12-byte nonce.
#[inline]
pub(crate) fn validate_aead_inputs(
    alg: i64,
    key_len: usize,
    nonce_len: usize,
) -> Result<u8, (u8, &'static str)> {
    let alg_id = match alg {
        0 => 0u8,
        1 => 1u8,
        _ => return Err((ERR_INVALID_INPUT, "unknown aead algorithm")),
    };
    if key_len != 32 {
        return Err((ERR_INVALID_INPUT, "aead key must be 32 bytes"));
    }
    if nonce_len != 12 {
        return Err((ERR_INVALID_INPUT, "aead nonce must be 12 bytes"));
    }
    Ok(alg_id)
}

/// Validates Argon2id salt length (`>= 8`) and cost parameters (`m_cost_kib`, `t_cost`, `p_cost`).
#[inline]
pub(crate) fn validate_argon2_params(
    salt_len: usize,
    m_cost_kib: i64,
    t_cost: i64,
    p_cost: i64,
) -> Result<(u32, u32, u32), (u8, &'static str)> {
    if salt_len < MIN_ARGON2_SALT_LEN {
        return Err((ERR_INVALID_INPUT, "argon2id salt must be at least 8 bytes"));
    }
    let m = u32::try_from(m_cost_kib).ok().filter(|&v| v > 0).ok_or((
        ERR_INVALID_INPUT,
        "argon2id m_cost_kib must be a positive u32",
    ))?;
    let t = u32::try_from(t_cost)
        .ok()
        .filter(|&v| v > 0)
        .ok_or((ERR_INVALID_INPUT, "argon2id t_cost must be a positive u32"))?;
    let p = u32::try_from(p_cost)
        .ok()
        .filter(|&v| v > 0)
        .ok_or((ERR_INVALID_INPUT, "argon2id p_cost must be a positive u32"))?;
    Ok((m, t, p))
}

/// Constant-time-friendly check whether a 32-byte shared secret is all zeros.
#[inline]
pub(crate) fn is_all_zero_32(bytes: &[u8; 32]) -> bool {
    let mut acc = 0u8;
    for &b in bytes {
        acc |= b;
    }
    acc == 0
}

/// Validates compression algorithm (`0=gzip`, `1=zlib`, `2=deflate`).
#[inline]
pub(crate) fn validate_compress_alg(alg: i64) -> Result<u8, (u8, &'static str)> {
    match alg {
        0 => Ok(0),
        1 => Ok(1),
        2 => Ok(2),
        _ => Err((ERR_INVALID_INPUT, "unknown compression algorithm")),
    }
}

/// Validates compression level (`0..=9`).
#[inline]
pub(crate) fn validate_compress_level(level: i64) -> Result<u32, (u8, &'static str)> {
    if !(0..=9).contains(&level) {
        return Err((ERR_INVALID_INPUT, "compression level must be in 0..=9"));
    }
    u32::try_from(level).map_err(|_| (ERR_INVALID_INPUT, "compression level out of range"))
}

/// Validates `max_out` for `rt_batt_decompress`, returning `(limit, limit + 1)` without overflow.
#[inline]
pub(crate) fn validate_decompress_max_out(max_out: i64) -> Result<(u64, u64), (u8, &'static str)> {
    if max_out < 0 {
        return Err((ERR_INVALID_INPUT, "decompress max_out must be non-negative"));
    }
    if max_out > MAX_DECOMPRESS_LIMIT {
        return Err((ERR_LIMIT_EXCEEDED, "decompress max_out too large"));
    }
    let limit = max_out as u64;
    let take_limit = limit
        .checked_add(1)
        .ok_or((ERR_LIMIT_EXCEEDED, "decompress max_out overflow"))?;
    Ok((limit, take_limit))
}

/// Returns `true` when `decompressed_len` strictly exceeds `max_out`.
#[inline]
pub(crate) const fn exceeds_max_out(decompressed_len: usize, max_out: u64) -> bool {
    (decompressed_len as u64) > max_out
}

/// Parses regex flag bits (`bit0=case_insensitive`, `bit1=multi_line`, `bit2=dot_matches_newline`).
#[inline]
pub(crate) fn parse_regex_flags(flags: i64) -> Result<RegexFlags, (u8, &'static str)> {
    if flags < 0 || (flags & !0b111) != 0 {
        return Err((ERR_INVALID_INPUT, "invalid regex flags"));
    }
    Ok(RegexFlags {
        case_insensitive: (flags & 0b001) != 0,
        multi_line: (flags & 0b010) != 0,
        dot_matches_newline: (flags & 0b100) != 0,
    })
}

/// Validates a non-negative `limit` / `max_matches` argument (`0` = all/unlimited).
#[inline]
pub(crate) fn validate_non_negative_limit(limit: i64) -> Result<usize, (u8, &'static str)> {
    if limit < 0 {
        return Err((ERR_INVALID_INPUT, "limit must be non-negative"));
    }
    usize::try_from(limit).map_err(|_| (ERR_INVALID_INPUT, "limit out of range"))
}

/// Encodes `rt_batt_regex_validate` payload:
/// `[group_count_u32_be, ...(has_name_u8, name_len_u16_be, name_utf8)...]`.
pub(crate) fn encode_regex_validate_payload<'a>(
    group_names: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<Vec<u8>, (u8, &'static str)> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0u32;
    for opt_name in group_names {
        count = count
            .checked_add(1)
            .ok_or((ERR_LIMIT_EXCEEDED, "regex group count exceeds u32::MAX"))?;
        match opt_name {
            Some(name) => {
                let name_len = u16::try_from(name.len())
                    .map_err(|_| (ERR_LIMIT_EXCEEDED, "regex group name exceeds u16::MAX"))?;
                payload.push(1u8);
                payload.extend_from_slice(&name_len.to_be_bytes());
                payload.extend_from_slice(name.as_bytes());
            }
            None => {
                payload.push(0u8);
                payload.extend_from_slice(&0u16.to_be_bytes());
            }
        }
    }
    let count_bytes = count.to_be_bytes();
    if let Some(header) = payload.get_mut(0..4) {
        header.copy_from_slice(&count_bytes);
    }
    Ok(payload)
}

/// Encodes `rt_batt_regex_find_all` payload:
/// `[count_u32_be, ...(start_u64_be, end_u64_be)...]`.
pub(crate) fn encode_regex_find_all_payload(
    spans: impl IntoIterator<Item = (usize, usize)>,
) -> Result<Vec<u8>, (u8, &'static str)> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0u32;
    for (start, end) in spans {
        count = count
            .checked_add(1)
            .ok_or((ERR_LIMIT_EXCEEDED, "regex match count exceeds u32::MAX"))?;
        payload.extend_from_slice(&(start as u64).to_be_bytes());
        payload.extend_from_slice(&(end as u64).to_be_bytes());
    }
    let count_bytes = count.to_be_bytes();
    if let Some(header) = payload.get_mut(0..4) {
        header.copy_from_slice(&count_bytes);
    }
    Ok(payload)
}

/// Encodes `rt_batt_regex_captures` payload for a matched regex:
/// `[1u8, group_count_u32_be, ...(present_u8, start_u64_be, end_u64_be, name_len_u16_be, name_utf8)...]`.
pub(crate) fn encode_regex_captures_matched_payload<'a>(
    groups: impl IntoIterator<Item = (Option<(usize, usize)>, Option<&'a str>)>,
) -> Result<Vec<u8>, (u8, &'static str)> {
    let mut payload = Vec::new();
    payload.push(1u8); // matched flag
    payload.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0u32;
    for (span, opt_name) in groups {
        count = count
            .checked_add(1)
            .ok_or((ERR_LIMIT_EXCEEDED, "regex group count exceeds u32::MAX"))?;
        match span {
            Some((start, end)) => {
                payload.push(1u8);
                payload.extend_from_slice(&(start as u64).to_be_bytes());
                payload.extend_from_slice(&(end as u64).to_be_bytes());
            }
            None => {
                payload.push(0u8);
                payload.extend_from_slice(&0u64.to_be_bytes());
                payload.extend_from_slice(&0u64.to_be_bytes());
            }
        }
        match opt_name {
            Some(name) => {
                let name_len = u16::try_from(name.len())
                    .map_err(|_| (ERR_LIMIT_EXCEEDED, "regex group name exceeds u16::MAX"))?;
                payload.extend_from_slice(&name_len.to_be_bytes());
                payload.extend_from_slice(name.as_bytes());
            }
            None => {
                payload.extend_from_slice(&0u16.to_be_bytes());
            }
        }
    }
    let count_bytes = count.to_be_bytes();
    if let Some(header) = payload.get_mut(1..5) {
        header.copy_from_slice(&count_bytes);
    }
    Ok(payload)
}

/// Encodes `rt_batt_regex_split` payload:
/// `[count_u32_be, ...(len_u32_be, part_utf8)...]`.
pub(crate) fn encode_regex_split_payload<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<u8>, (u8, &'static str)> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0u32;
    for part in parts {
        count = count
            .checked_add(1)
            .ok_or((ERR_LIMIT_EXCEEDED, "regex split count exceeds u32::MAX"))?;
        let part_len = u32::try_from(part.len())
            .map_err(|_| (ERR_LIMIT_EXCEEDED, "regex split part exceeds u32::MAX"))?;
        payload.extend_from_slice(&part_len.to_be_bytes());
        payload.extend_from_slice(part.as_bytes());
    }
    let count_bytes = count.to_be_bytes();
    if let Some(header) = payload.get_mut(0..4) {
        header.copy_from_slice(&count_bytes);
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_dec;
    use crate::collections::string::string_from_str;

    #[test]
    fn miri_wire_alloc_read_and_rc_release() {
        let raw = alloc_u8_array(b"finch-wire");
        assert!(!raw.is_null());
        let ok = wire_ok(b"payload");
        assert!(!ok.is_null());
        let err = wire_err(ERR_AUTH_FAILED, "authentication failed");
        assert!(!err.is_null());
        let s = string_from_str("utf8-string").cast::<ObjHeader>();
        assert!(!s.is_null());

        // SAFETY: All four handles are live RC=1 buffers and released exactly once below.
        unsafe {
            assert_eq!(read_bytes_obj(raw), b"finch-wire");
            assert_eq!(read_str_obj(raw), Ok("finch-wire"));
            assert_eq!(read_bytes_obj(ok), b"\x01payload");
            assert_eq!(read_bytes_obj(err), b"\x00\x01authentication failed");
            assert_eq!(read_str_obj(s), Ok("utf8-string"));
            assert_eq!(read_bytes_obj(s), b"utf8-string");

            rt_rc_dec(raw);
            rt_rc_dec(ok);
            rt_rc_dec(err);
            rt_rc_dec(s);
        }
    }
}
