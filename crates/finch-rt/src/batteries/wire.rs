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

// ---------------------------------------------------------------------------
// Memory Security Kernels (Constant-Time Compare & Volatile Wipe)
// ---------------------------------------------------------------------------

/// Compares two byte slices in constant time with respect to byte contents
/// using branchless XOR accumulation and `core::hint::black_box`.
#[inline]
pub(crate) fn ct_eq_slices(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= core::hint::black_box(x ^ y);
    }
    core::hint::black_box(diff) == 0
}

/// Overwrites `len` bytes starting at `ptr` with `0u8` using `write_volatile`
/// followed by a `SeqCst` compiler fence so dead-store elimination cannot elide
/// secret erasure.
///
/// # Safety
/// - If `len > 0`, `ptr` must be valid for writes of `len` contiguous bytes.
// KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
pub(crate) unsafe fn volatile_zero_bytes(ptr: *mut u8, len: usize) {
    let mut i = 0usize;
    while i < len {
        // SAFETY: Caller guarantees `ptr.add(i)` is valid for writes for all `i < len`.
        // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
        unsafe {
            core::ptr::write_volatile(ptr.add(i), 0u8);
        }
        i += 1;
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Volatile-scrubs a Finch `Array<UInt8>` buffer in place if and only if it is
/// uniquely owned (`strong == 1`), returning `1` when scrubbed (or empty) and
/// `0` when shared (`strong > 1`) or not a byte array.
///
/// # Safety
/// - If `obj` is non-null, it must point to a valid, live Finch `BufferHeader`.
// KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
pub(crate) unsafe fn wipe_u8_array_in_place_if_unique(obj: *mut ObjHeader) -> i64 {
    if obj.is_null() {
        return 1;
    }
    let bh = obj.cast::<BufferHeader>();
    // SAFETY: Caller guarantees non-null `obj` points to a live `BufferHeader`.
    // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
    let (type_id, len, unique) = unsafe {
        (
            (*bh).header.desc().type_id,
            (*bh).len,
            (*bh).is_uniquely_owned(),
        )
    };
    if type_id != ARRAY_ACYCLIC_TYPE_ID && type_id != ARRAY_CYCLIC_TYPE_ID {
        return 0;
    }
    if len == 0 {
        return 1;
    }
    if !unique {
        return 0;
    }
    // SAFETY: `bh` is a uniquely owned live `Array` buffer with `ArrayMeta` at `BUFFER_HEADER_SIZE`.
    // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
    let meta = unsafe { *array_meta_ptr(bh) };
    if meta.ops.elem_size != 1 {
        return 0;
    }
    // SAFETY: `bh` is uniquely owned (`strong == 1`), `meta.ops.elem_size == 1`,
    // and `len <= (*bh).cap`, so `len` bytes starting at `data` are exclusively
    // writable.
    // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
    unsafe {
        let data = array_elem_ptr(bh, &meta, 0);
        volatile_zero_bytes(data, len);
    }
    1
}

// ---------------------------------------------------------------------------
// Bignum & TLS Wire Validation & Encoding Kernels (Kani-Verified)
// ---------------------------------------------------------------------------

/// Maximum bit shift accepted by `rt_batt_bignum_op` (`1 << 24` = 16M bits).
pub const MAX_BIGNUM_SHIFT: i64 = 16 * 1024 * 1024;

/// Maximum exponent accepted by `BigUint::pow` in `rt_batt_bignum_op`.
pub const MAX_BIGNUM_POW_EXP: i64 = 1_000_000;

/// Maximum ALPN protocol count accepted in TLS config/server wire payloads.
pub const MAX_TLS_ALPN_COUNT: usize = 64;

/// Validates a bignum radix (`2..=36`).
#[inline]
pub(crate) fn validate_bignum_radix(radix: i64) -> Result<u32, (u8, &'static str)> {
    if !(2..=36).contains(&radix) {
        return Err((ERR_INVALID_INPUT, "bignum radix must be in 2..=36"));
    }
    Ok(radix as u32)
}

/// Validates a non-negative bignum shift count (`0..=MAX_BIGNUM_SHIFT`).
#[inline]
pub(crate) fn validate_bignum_shift(bits: i64) -> Result<usize, (u8, &'static str)> {
    if bits < 0 {
        return Err((ERR_INVALID_INPUT, "bignum shift must be non-negative"));
    }
    if bits > MAX_BIGNUM_SHIFT {
        return Err((ERR_LIMIT_EXCEEDED, "bignum shift exceeds limit"));
    }
    usize::try_from(bits).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum shift out of range"))
}

/// Validates a non-negative bignum exponent (`0..=MAX_BIGNUM_POW_EXP`).
#[inline]
pub(crate) fn validate_bignum_pow_exp(exp: i64) -> Result<u32, (u8, &'static str)> {
    if exp < 0 {
        return Err((ERR_INVALID_INPUT, "bignum exponent must be non-negative"));
    }
    if exp > MAX_BIGNUM_POW_EXP {
        return Err((ERR_LIMIT_EXCEEDED, "bignum exponent exceeds limit"));
    }
    Ok(exp as u32)
}

/// Encodes two byte slices as `[a_len_u32_be, ..a, b_len_u32_be, ..b]`.
pub(crate) fn encode_len_prefixed_pair(a: &[u8], b: &[u8]) -> Result<Vec<u8>, (u8, &'static str)> {
    let a_len = u32::try_from(a.len())
        .map_err(|_| (ERR_LIMIT_EXCEEDED, "first payload exceeds u32::MAX"))?;
    let b_len = u32::try_from(b.len())
        .map_err(|_| (ERR_LIMIT_EXCEEDED, "second payload exceeds u32::MAX"))?;
    let total = 8usize
        .checked_add(a.len())
        .and_then(|n| n.checked_add(b.len()))
        .ok_or((ERR_LIMIT_EXCEEDED, "pair payload length overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&a_len.to_be_bytes());
    out.extend_from_slice(a);
    out.extend_from_slice(&b_len.to_be_bytes());
    out.extend_from_slice(b);
    Ok(out)
}

/// Encodes two signed bignum parts as
/// `[s1_u8, b1_len_u32_be, ..b1, s2_u8, b2_len_u32_be, ..b2]`.
pub(crate) fn encode_signed_bignum_pair(
    s1: u8,
    b1: &[u8],
    s2: u8,
    b2: &[u8],
) -> Result<Vec<u8>, (u8, &'static str)> {
    let l1 =
        u32::try_from(b1.len()).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum exceeds u32::MAX"))?;
    let l2 =
        u32::try_from(b2.len()).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum exceeds u32::MAX"))?;
    let total = 10usize
        .checked_add(b1.len())
        .and_then(|n| n.checked_add(b2.len()))
        .ok_or((ERR_LIMIT_EXCEEDED, "bignum pair overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.push(s1);
    out.extend_from_slice(&l1.to_be_bytes());
    out.extend_from_slice(b1);
    out.push(s2);
    out.extend_from_slice(&l2.to_be_bytes());
    out.extend_from_slice(b2);
    Ok(out)
}

/// Encodes three signed bignum parts as
/// `[s1_u8, l1_u32_be, ..b1, s2_u8, l2_u32_be, ..b2, s3_u8, l3_u32_be, ..b3]`.
pub(crate) fn encode_signed_bignum_triple(
    s1: u8,
    b1: &[u8],
    s2: u8,
    b2: &[u8],
    s3: u8,
    b3: &[u8],
) -> Result<Vec<u8>, (u8, &'static str)> {
    let l1 =
        u32::try_from(b1.len()).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum exceeds u32::MAX"))?;
    let l2 =
        u32::try_from(b2.len()).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum exceeds u32::MAX"))?;
    let l3 =
        u32::try_from(b3.len()).map_err(|_| (ERR_LIMIT_EXCEEDED, "bignum exceeds u32::MAX"))?;
    let total = 15usize
        .checked_add(b1.len())
        .and_then(|n| n.checked_add(b2.len()))
        .and_then(|n| n.checked_add(b3.len()))
        .ok_or((ERR_LIMIT_EXCEEDED, "bignum triple overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.push(s1);
    out.extend_from_slice(&l1.to_be_bytes());
    out.extend_from_slice(b1);
    out.push(s2);
    out.extend_from_slice(&l2.to_be_bytes());
    out.extend_from_slice(b2);
    out.push(s3);
    out.extend_from_slice(&l3.to_be_bytes());
    out.extend_from_slice(b3);
    Ok(out)
}

/// Parsed client TLS configuration decoded from `configWire`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedTlsClientConfig<'a> {
    pub use_webpki_roots: bool,
    pub danger_accept_invalid_certs: bool,
    pub alpn_protocols: Vec<Vec<u8>>,
    pub ca_pem: &'a [u8],
    pub client_cert_pem: &'a [u8],
    pub client_key_pem: &'a [u8],
}

fn read_u16_be_cursor(wire: &[u8], pos: &mut usize) -> Result<u16, (u8, &'static str)> {
    let end = pos
        .checked_add(2)
        .ok_or((ERR_INVALID_INPUT, "tls wire offset overflow"))?;
    let slice = wire
        .get(*pos..end)
        .ok_or((ERR_INVALID_INPUT, "truncated tls wire u16"))?;
    *pos = end;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32_be_cursor(wire: &[u8], pos: &mut usize) -> Result<u32, (u8, &'static str)> {
    let end = pos
        .checked_add(4)
        .ok_or((ERR_INVALID_INPUT, "tls wire offset overflow"))?;
    let slice = wire
        .get(*pos..end)
        .ok_or((ERR_INVALID_INPUT, "truncated tls wire u32"))?;
    *pos = end;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_bytes_cursor<'a>(
    wire: &'a [u8],
    pos: &mut usize,
    len: usize,
) -> Result<&'a [u8], (u8, &'static str)> {
    let end = pos
        .checked_add(len)
        .ok_or((ERR_INVALID_INPUT, "tls wire slice offset overflow"))?;
    let slice = wire
        .get(*pos..end)
        .ok_or((ERR_INVALID_INPUT, "truncated tls wire slice"))?;
    *pos = end;
    Ok(slice)
}

/// Parses an ALPN protocol list wire buffer:
/// `[alpn_count_u16_be, (len_u16_be, alpn_bytes)*]`.
/// An empty buffer is accepted as zero ALPN protocols.
pub(crate) fn parse_tls_alpn_wire(wire: &[u8]) -> Result<Vec<Vec<u8>>, (u8, &'static str)> {
    if wire.is_empty() {
        return Ok(Vec::new());
    }
    let mut pos = 0usize;
    let alpn = parse_tls_alpn_cursor(wire, &mut pos)?;
    if pos != wire.len() {
        return Err((ERR_INVALID_INPUT, "trailing bytes in tls alpn wire"));
    }
    Ok(alpn)
}

fn parse_tls_alpn_cursor(wire: &[u8], pos: &mut usize) -> Result<Vec<Vec<u8>>, (u8, &'static str)> {
    let count = usize::from(read_u16_be_cursor(wire, pos)?);
    if count > MAX_TLS_ALPN_COUNT {
        return Err((ERR_LIMIT_EXCEEDED, "tls alpn protocol count exceeds limit"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let len = usize::from(read_u16_be_cursor(wire, pos)?);
        let proto = read_bytes_cursor(wire, pos, len)?;
        if !proto.is_empty() {
            out.push(proto.to_vec());
        }
    }
    Ok(out)
}

/// Parses `rt_batt_tls_client_new`'s `configWire`:
/// - `flags_u8` (`bit0 = use_webpki_roots`, `bit1 = danger_accept_invalid_certs`)
/// - `alpn_count_u16_be` + `(len_u16_be, alpn_bytes)*`
/// - `ca_pem_len_u32_be` + `ca_pem_utf8`
/// - `client_cert_len_u32_be` + `cert_pem_utf8`
/// - `client_key_len_u32_be` + `key_pem_utf8`
pub(crate) fn parse_tls_client_config_wire(
    wire: &[u8],
) -> Result<ParsedTlsClientConfig<'_>, (u8, &'static str)> {
    let Some(&flags) = wire.first() else {
        return Err((ERR_INVALID_INPUT, "empty tls client config wire"));
    };
    let mut pos = 1usize;
    let alpn_protocols = parse_tls_alpn_cursor(wire, &mut pos)?;
    let ca_len = read_u32_be_cursor(wire, &mut pos)? as usize;
    let ca_pem = read_bytes_cursor(wire, &mut pos, ca_len)?;
    let cert_len = read_u32_be_cursor(wire, &mut pos)? as usize;
    let client_cert_pem = read_bytes_cursor(wire, &mut pos, cert_len)?;
    let key_len = read_u32_be_cursor(wire, &mut pos)? as usize;
    let client_key_pem = read_bytes_cursor(wire, &mut pos, key_len)?;
    if pos != wire.len() {
        return Err((
            ERR_INVALID_INPUT,
            "trailing bytes in tls client config wire",
        ));
    }
    Ok(ParsedTlsClientConfig {
        use_webpki_roots: (flags & 0x1) != 0,
        danger_accept_invalid_certs: (flags & 0x2) != 0,
        alpn_protocols,
        ca_pem,
        client_cert_pem,
        client_key_pem,
    })
}

/// Encodes `rt_batt_tls_io` `op = 1` payload:
/// `[state_u8, out_cipher_len_u32_be, ..out_cipher, plain_len_u32_be, ..plain]`.
pub(crate) fn encode_tls_io_step_payload(
    state: u8,
    out_cipher: &[u8],
    plain: &[u8],
) -> Result<Vec<u8>, (u8, &'static str)> {
    let c_len = u32::try_from(out_cipher.len())
        .map_err(|_| (ERR_LIMIT_EXCEEDED, "tls ciphertext exceeds u32::MAX"))?;
    let p_len = u32::try_from(plain.len())
        .map_err(|_| (ERR_LIMIT_EXCEEDED, "tls plaintext exceeds u32::MAX"))?;
    let total = 9usize
        .checked_add(out_cipher.len())
        .and_then(|n| n.checked_add(plain.len()))
        .ok_or((ERR_LIMIT_EXCEEDED, "tls step payload overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.push(state);
    out.extend_from_slice(&c_len.to_be_bytes());
    out.extend_from_slice(out_cipher);
    out.extend_from_slice(&p_len.to_be_bytes());
    out.extend_from_slice(plain);
    Ok(out)
}

/// Encodes `rt_batt_tls_io` `op = 4` (`session_info`) payload:
/// `[state_u8, proto_u8, alpn_len_u16_be, ..alpn]`.
pub(crate) fn encode_tls_session_info_payload(
    state: u8,
    proto: u8,
    alpn: &[u8],
) -> Result<Vec<u8>, (u8, &'static str)> {
    let alpn_len = u16::try_from(alpn.len())
        .map_err(|_| (ERR_LIMIT_EXCEEDED, "tls alpn length exceeds u16::MAX"))?;
    let mut out = Vec::with_capacity(4 + alpn.len());
    out.push(state);
    out.push(proto);
    out.extend_from_slice(&alpn_len.to_be_bytes());
    out.extend_from_slice(alpn);
    Ok(out)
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
