//! Copy-on-Write validated UTF-8 `String` (`guide/src/basics.md`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
//!
//! Layout:
//! - Empty string `""` is represented by `EMPTY_BUFFER_HANDLE` (`null`).
//! - Non-empty strings use a single heap allocation containing:
//!   - `BufferHeader` at offset 0 (40 bytes, 8-byte aligned; `len` = UTF-8 byte
//!     count, `cap` = allocated byte capacity excluding trailing NUL).
//!   - UTF-8 bytes at offset `BufferHeader::data_offset(1)` (`40`), followed by
//!     one trailing NUL byte (`0u8`) at index `len`.
//! - Equality and hashing operate on exact UTF-8 bytes (`"\u{E9}" != "e\u{301}"`).
//! - Iteration, `count`, `prefix`, and `suffix` operate on extended grapheme
//!   clusters via `unicode-segmentation`.
//! - Normalization (`NFC`, `NFD`, `NFKC`, `NFKD`) is explicit via
//!   `unicode-normalization`.

use crate::ffi::Input;
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cmp::Ordering as CmpOrdering;
use std::str::Utf8Error;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    buffer_data_ptr, buffer_len,
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::arc::header::{
    record_allocation, record_deallocation, register_variable_storage_free_hook, rt_rc_inc,
};

/// Unique static `TypeDesc::type_id` for Finch UTF-8 `String` CoW buffers.
pub const STRING_TYPE_ID: u64 = 0x4649_4E43_485F_5354; // "FINCH_ST"

/// Unicode normalization forms supported by [`rt_string_normalize`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalizationForm {
    /// Canonical Decomposition, followed by Canonical Composition (NFC).
    Nfc = 0,
    /// Canonical Decomposition (NFD).
    Nfd = 1,
    /// Compatibility Decomposition, followed by Canonical Composition (NFKC).
    Nfkc = 2,
    /// Compatibility Decomposition (NFKD).
    Nfkd = 3,
}

impl NormalizationForm {
    /// Decodes a raw `u8` tag into a `NormalizationForm`.
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Nfc),
            1 => Some(Self::Nfd),
            2 => Some(Self::Nfkc),
            3 => Some(Self::Nfkd),
            _ => None,
        }
    }
}

/// Computes the exact allocation layout for a string buffer of byte capacity `cap`
/// (including one trailing NUL byte).
fn string_buffer_layout(cap: usize) -> Option<Layout> {
    let data_offset = BufferHeader::data_offset(1);
    let total = data_offset.checked_add(cap)?.checked_add(1)?;
    Layout::from_size_align(total, core::mem::align_of::<BufferHeader>()).ok()
}

/// Destructor and storage deallocator for `String` CoW buffers (`VARIABLE_SIZE`).
extern "C" fn string_destroy_and_dealloc(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    let buf = payload.cast::<BufferHeader>();
    // SAFETY: `payload_offset == 0`, so `buf` is the valid `BufferHeader` base
    // allocated via `string_buffer_layout(cap)`.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe {
        let cap = (*buf).cap;
        let Some(layout) = string_buffer_layout(cap) else {
            eprintln!("finch runtime trap: corrupted string buffer layout");
            std::process::abort();
        };
        record_deallocation();
        dealloc(payload, layout);
    }
}

/// Storage-only deallocator registered for `STRING_TYPE_ID`.
///
/// # Safety
/// `obj` must be a valid `String` `BufferHeader` ready to be deallocated.
// KANI: proof_string_utf8_validation_and_slice_bounds
pub(crate) unsafe fn string_free_storage_only(obj: *mut ObjHeader) {
    string_destroy_and_dealloc(obj.cast::<u8>());
}

/// Static runtime descriptor for Finch `String` CoW buffers.
pub static STRING_TYPE_DESC: TypeDesc = TypeDesc {
    type_id: STRING_TYPE_ID,
    size: BUFFER_HEADER_SIZE,
    align: core::mem::align_of::<BufferHeader>(),
    payload_offset: 0,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
    drop_hook: None,
    destroy_fields: Some(string_destroy_and_dealloc),
    visit_strong: None,
    promote_children: None,
};

fn ensure_string_free_hook_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        register_variable_storage_free_hook(STRING_TYPE_ID, string_free_storage_only);
    });
}

/// Pure `Once`-free raw allocation kernel for a `Local(1)` Finch `String` buffer.
pub(crate) fn alloc_string_buffer_raw(s: &str) -> *mut BufferHeader {
    if s.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    let bytes = s.as_bytes();
    let len = bytes.len();
    let Some(layout) = string_buffer_layout(len) else {
        eprintln!("finch runtime trap: string buffer allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() >= BUFFER_HEADER_SIZE + 2 > 0` with valid alignment.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let hdr = raw.cast::<BufferHeader>();
    // SAFETY: `hdr` is aligned to `align_of::<BufferHeader>()` and sized for
    // `BufferHeader` + `len + 1` bytes.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe {
        hdr.write(BufferHeader::new_local(&STRING_TYPE_DESC, len, len));
        let data = buffer_data_ptr(hdr, 1);
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), data, len);
        *data.add(len) = 0;
    }
    record_allocation();
    hdr
}

/// Allocates a new `Local(1)` Finch `String` buffer initialized from validated
/// UTF-8 `bytes`. Returns `EMPTY_BUFFER_HANDLE` (`null`) when `bytes` is empty.
pub fn string_from_str(s: &str) -> *mut BufferHeader {
    if s.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    ensure_string_free_hook_registered();
    alloc_string_buffer_raw(s)
}

/// Validates a raw C-ABI `(ptr, len)` UTF-8 byte input without constructing a
/// slice from a null pointer.
///
/// # Safety
/// If `len > 0` and `ptr` is non-null, `ptr` must be valid for reads of `len`
/// bytes for lifetime `'a`.
// KANI: proof_string_utf8_validation_and_slice_bounds
pub(crate) unsafe fn validate_raw_utf8_input<'a>(
    ptr: *const u8,
    len: usize,
) -> Result<&'a str, ()> {
    if len == 0 {
        return Ok("");
    }
    if ptr.is_null() {
        return Err(());
    }
    // SAFETY: Caller guarantees `ptr` is valid for reads of `len` bytes.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    core::str::from_utf8(bytes).map_err(|_| ())
}

/// Pure checked half-open UTF-8 byte slice validator (`start..<end`).
#[inline]
pub(crate) fn validate_utf8_slice_range(s: &str, start: usize, end: usize) -> Option<&str> {
    if start > end || end > s.len() || !s.is_char_boundary(start) || !s.is_char_boundary(end) {
        None
    } else {
        Some(&s[start..end])
    }
}

/// Validates `bytes` as UTF-8 and allocates a new Finch `String` buffer.
pub fn string_from_utf8(bytes: &[u8]) -> Result<*mut BufferHeader, Utf8Error> {
    let s = core::str::from_utf8(bytes)?;
    Ok(string_from_str(s))
}

/// Borrows the exact UTF-8 byte slice of a Finch `String` handle.
///
/// Safely handles `EMPTY_BUFFER_HANDLE` (`null`) without ever constructing a
/// Rust slice from a null pointer (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// # Safety
/// If `handle` is non-null, it must point to a valid, live Finch `String`
/// `BufferHeader` for the duration of `'a`.
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe fn string_as_bytes<'a>(handle: *const BufferHeader) -> &'a [u8] {
    if handle.is_null() {
        return &[];
    }
    // SAFETY: Caller guarantees `handle` is a valid live `String` buffer.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe {
        let len = (*handle).len;
        if len == 0 {
            return &[];
        }
        let data = buffer_data_ptr(handle.cast_mut(), 1);
        core::slice::from_raw_parts(data, len)
    }
}

/// Borrows a Finch `String` handle as `&str`.
///
/// # Safety
/// If `handle` is non-null, it must point to a valid, live Finch `String`
/// `BufferHeader` containing validated UTF-8 bytes for the duration of `'a`.
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe fn string_as_str<'a>(handle: *const BufferHeader) -> &'a str {
    // SAFETY: All Finch `String` buffers are UTF-8 validated on creation.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    let bytes = unsafe { string_as_bytes(handle) };
    // SAFETY: `bytes` came from a validated Finch `String` (or empty slice).
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe { core::str::from_utf8_unchecked(bytes) }
}

/// Returns the number of Unicode scalar values (`char`s) in `handle`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe fn string_scalar_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    s.chars().count()
}

/// Deterministic SipHash-1-3 over `bytes` keyed by `(k0, k1)`.
///
/// Guarantees equal UTF-8 byte sequences produce identical 64-bit hashes across
/// runs and platforms for a given `(k0, k1)` seed (`guide/src/basics.md`).
pub fn siphash_1_3(bytes: &[u8], k0: u64, k1: u64) -> u64 {
    #[inline(always)]
    fn sipround(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13);
        *v1 ^= *v0;
        *v0 = v0.rotate_left(32);

        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16);
        *v3 ^= *v2;

        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21);
        *v3 ^= *v0;

        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17);
        *v1 ^= *v2;
        *v2 = v2.rotate_left(32);
    }

    let mut v0 = k0 ^ 0x736f_6d65_7073_6575;
    let mut v1 = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut v2 = k0 ^ 0x6c79_6765_6e65_7261;
    let mut v3 = k1 ^ 0x7465_6462_7974_6573;

    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let m = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        v3 ^= m;
        // c = 1 round per block (SipHash-1-3)
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
    }

    let rem = chunks.remainder();
    let mut b = ((bytes.len() as u64) & 0xff) << 56;
    for (i, &byte) in rem.iter().enumerate() {
        b |= (byte as u64) << (i * 8);
    }
    v3 ^= b;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;

    v2 ^= 0xff;
    // d = 3 finalization rounds (SipHash-1-3)
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);

    v0 ^ v1 ^ v2 ^ v3
}

/// Cursor stepping through extended grapheme clusters of a Finch `String`,
/// yielding each cluster as an owned Finch `String` handle (`guide/src/basics.md`).
pub struct StringGraphemeCursor {
    handle: *mut BufferHeader,
    byte_offset: usize,
}

impl StringGraphemeCursor {
    /// Creates a cursor retaining `handle` (null = empty string).
    ///
    /// # Safety
    /// If `handle` is non-null, it must be a live Finch `String` `BufferHeader`.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    pub unsafe fn new(handle: *mut BufferHeader) -> Self {
        if !handle.is_null() {
            // SAFETY: Caller guarantees `handle` is live; retain it for cursor lifetime.
            // KANI: proof_string_concat_cmp_and_c_abi_null_guards
            unsafe {
                rt_rc_inc(handle.cast::<ObjHeader>());
            }
        }
        Self {
            handle,
            byte_offset: 0,
        }
    }

    /// Advances the cursor by one extended grapheme cluster, returning a newly
    /// owned Finch `String` handle for that cluster, or `None` when exhausted.
    pub fn next_cluster(&mut self) -> Option<*mut BufferHeader> {
        let mut out = EMPTY_BUFFER_HANDLE;
        // SAFETY: `self.handle` is retained and live while `self` exists.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        let has_next = unsafe {
            rt_string_next_cluster(
                self.handle,
                core::ptr::addr_of_mut!(self.byte_offset),
                core::ptr::addr_of_mut!(out),
            )
        };
        if has_next { Some(out) } else { None }
    }
}

impl Drop for StringGraphemeCursor {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Cursor owns one retained claim on `self.handle`.
            // KANI: proof_string_concat_cmp_and_c_abi_null_guards
            unsafe {
                crate::arc::header::rt_rc_dec_acyclic(self.handle.cast::<ObjHeader>());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports (`finch_abi::symbols::RT_STRING_*`)
// ---------------------------------------------------------------------------

/// Constructs a Finch `String` from raw UTF-8 bytes with validation.
///
/// Writes the resulting handle to `*out_handle` and returns `true` on valid
/// UTF-8 (`""` writes `EMPTY_BUFFER_HANDLE` and returns `true`). Returns `false`
/// and writes `EMPTY_BUFFER_HANDLE` if the bytes are not valid UTF-8.
///
/// # Safety
/// - `out_handle` must be a valid, non-null writable pointer.
/// - If `len > 0`, `ptr` must be non-null and readable for `len` bytes.
#[unsafe(no_mangle)]
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe extern "C" fn rt_string_from_utf8(
    ptr: *const u8,
    len: usize,
    out_handle: *mut *mut BufferHeader,
) -> bool {
    if out_handle.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `ptr` is valid for reads of `len` bytes when `len > 0`.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    match unsafe { validate_raw_utf8_input(ptr, len) } {
        Ok(s) => {
            let handle = string_from_str(s);
            // SAFETY: Caller guarantees `out_handle` is valid and writable.
            // KANI: proof_string_utf8_validation_and_slice_bounds
            unsafe {
                *out_handle = handle;
            }
            true
        }
        Err(()) => {
            // SAFETY: Caller guarantees `out_handle` is valid and writable.
            // KANI: proof_string_utf8_validation_and_slice_bounds
            unsafe {
                *out_handle = EMPTY_BUFFER_HANDLE;
            }
            false
        }
    }
}

/// Returns the stored UTF-8 byte length of `handle` in O(1) time (`0` for null).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe extern "C" fn rt_string_byte_len(handle: *const BufferHeader) -> usize {
    // SAFETY: `buffer_len` explicitly handles null and reads `(*handle).len`.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe { buffer_len(handle) }
}

/// Returns a pointer to the UTF-8 bytes of `handle`.
///
/// For `EMPTY_BUFFER_HANDLE` (`null`), returns a non-null aligned dangling
/// pointer safe for zero-length slices (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe extern "C" fn rt_string_bytes_ptr(handle: *const BufferHeader) -> *const u8 {
    // SAFETY: `buffer_data_ptr` handles null safely and computes offset 40 for non-null.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe { buffer_data_ptr(handle.cast_mut(), 1).cast_const() }
}

/// Concatenates two borrowed Finch `String` handles and returns a newly owned
/// `String` handle containing their exact concatenated UTF-8 bytes.
///
/// # Safety
/// `lhs` and `rhs` must each be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_concat(
    lhs: *const BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let a = unsafe { string_as_bytes(lhs) };
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let b = unsafe { string_as_bytes(rhs) };

    if a.is_empty() && b.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    if a.is_empty() {
        // CoW share `rhs` by returning one new owned claim.
        // SAFETY: `b` is non-empty so `rhs` is non-null and live.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            rt_rc_inc(rhs.cast_mut().cast::<ObjHeader>());
        }
        return rhs.cast_mut();
    }
    if b.is_empty() {
        // CoW share `lhs` by returning one new owned claim.
        // SAFETY: `a` is non-empty so `lhs` is non-null and live.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            rt_rc_inc(lhs.cast_mut().cast::<ObjHeader>());
        }
        return lhs.cast_mut();
    }

    ensure_string_free_hook_registered();
    let Some(total_len) = a.len().checked_add(b.len()) else {
        eprintln!("finch runtime trap: string concatenation length overflow");
        std::process::abort();
    };
    let Some(layout) = string_buffer_layout(total_len) else {
        eprintln!("finch runtime trap: string buffer allocation size overflow");
        std::process::abort();
    };
    // SAFETY: `layout.size() > 0` with valid alignment.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        handle_alloc_error(layout);
    }
    let hdr = raw.cast::<BufferHeader>();
    // SAFETY: `hdr` is aligned and has space for `BufferHeader` + `total_len + 1`.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    unsafe {
        hdr.write(BufferHeader::new_local(
            &STRING_TYPE_DESC,
            total_len,
            total_len,
        ));
        let data = buffer_data_ptr(hdr, 1);
        core::ptr::copy_nonoverlapping(a.as_ptr(), data, a.len());
        core::ptr::copy_nonoverlapping(b.as_ptr(), data.add(a.len()), b.len());
        *data.add(total_len) = 0;
    }
    record_allocation();
    hdr
}

/// Compares two Finch `String` handles for exact UTF-8 byte equality
/// (`"\u{E9}" != "e\u{301}"`, `guide/src/strings-and-collections.md#exact-byte-equality-and-explicit-normalization`).
///
/// # Safety
/// `lhs` and `rhs` must each be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_eq(lhs: *const BufferHeader, rhs: *const BufferHeader) -> bool {
    if core::ptr::eq(lhs, rhs) {
        return true;
    }
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let a = unsafe { string_as_bytes(lhs) };
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let b = unsafe { string_as_bytes(rhs) };
    a == b
}

/// Compares two Finch `String` handles lexicographically by UTF-8 bytes,
/// returning `-1` (`Less`), `0` (`Equal`), or `1` (`Greater`).
///
/// # Safety
/// `lhs` and `rhs` must each be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_cmp(lhs: *const BufferHeader, rhs: *const BufferHeader) -> i32 {
    if core::ptr::eq(lhs, rhs) {
        return 0;
    }
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let a = unsafe { string_as_bytes(lhs) };
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let b = unsafe { string_as_bytes(rhs) };
    match a.cmp(b) {
        CmpOrdering::Less => -1,
        CmpOrdering::Equal => 0,
        CmpOrdering::Greater => 1,
    }
}

/// Computes a deterministic SipHash-1-3 digest of the exact UTF-8 bytes of
/// `handle` using `(seed0, seed1)`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_hash(
    handle: *const BufferHeader,
    seed0: u64,
    seed1: u64,
) -> u64 {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let bytes = unsafe { string_as_bytes(handle) };
    siphash_1_3(bytes, seed0, seed1)
}

/// Counts extended grapheme clusters in `handle` (`guide/src/strings-and-collections.md#grapheme-clusters-scalars-and-utf-8-bytes`).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_cluster_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    s.graphemes(true).count()
}

crate::batteries::input::buffer_export! {
    /// Read a byte of a UTF-8 view. Trap on either out-of-bounds direction.
    fn rt_string_byte_at(bytes: bytes, index: i64) -> u8 => byte_at;
}

pub(crate) fn checked_byte_at(bytes: &[u8], index: i64) -> Option<u8> {
    bytes.get(usize::try_from(index).ok()?).copied()
}

fn byte_at(bytes: &[u8], index: i64) -> u8 {
    checked_byte_at(bytes, index).unwrap_or_else(|| crate::trap::string_index(index, bytes.len()))
}

crate::batteries::input::buffer_export! {
    /// Reads a single extended grapheme at a cursor's UTF-8 byte offset.
    /// Finch advances by the returned byte length, always on a cluster boundary.
    fn rt_string_cluster_at(text: text, offset: i64) -> *mut BufferHeader => cluster_at;
}

fn cluster_at(text: Result<&str, core::str::Utf8Error>, offset: i64) -> *mut BufferHeader {
    let Some(tail) = text
        .ok()
        .and_then(|s| s.get(usize::try_from(offset).ok()?..))
    else {
        return EMPTY_BUFFER_HANDLE;
    };
    tail.graphemes(true)
        .next()
        .map_or(EMPTY_BUFFER_HANDLE, string_from_str)
}

enum CountFrom {
    Start,
    End,
}

/// All four C entry points receive the bits of a signed Finch Int in a
/// word-sized argument. Clamp negative counts before iterating.
pub(crate) fn cluster_count_from_abi(bits: usize) -> usize {
    bits.cast_signed().max(0).cast_unsigned()
}

/// Walk only the requested end. Cluster lengths sum to at most the text's
/// length, and the cut always falls on a UTF-8 boundary.
fn split_clusters(text: &str, bits: usize, from: CountFrom) -> (&str, &str) {
    let count = cluster_count_from_abi(bits);
    if count == 0 {
        return match from {
            CountFrom::Start => ("", text),
            CountFrom::End => (text, ""),
        };
    }
    let clusters = text.graphemes(true);
    let cut = match from {
        CountFrom::Start => clusters.take(count).map(str::len).sum(),
        CountFrom::End => text.len() - clusters.rev().take(count).map(str::len).sum::<usize>(),
    };
    text.split_at(cut)
}

/// Returns a newly owned Finch `String` containing the first `count`
/// extended grapheme clusters of `handle`, preserving exact original UTF-8 bytes.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// SAFETY: The caller lends a live string or the null empty sentinel.
// KANI: proof_string_cluster_counts
pub unsafe extern "C" fn rt_string_prefix(
    handle: *const BufferHeader,
    count: usize,
) -> *mut BufferHeader {
    // SAFETY: The borrowed string stays live until the selected bytes are copied.
    // KANI: proof_string_cluster_counts
    let text = unsafe { string_as_str(handle) };
    let (selected, _) = split_clusters(text, count, CountFrom::Start);
    string_from_str(selected)
}

/// Returns a newly owned Finch `String` containing the last `count`
/// extended grapheme clusters of `handle`, preserving exact original UTF-8 bytes.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// SAFETY: The caller lends a live string or the null empty sentinel.
// KANI: proof_string_cluster_counts
pub unsafe extern "C" fn rt_string_suffix(
    handle: *const BufferHeader,
    count: usize,
) -> *mut BufferHeader {
    // SAFETY: The borrowed string stays live until the selected bytes are copied.
    // KANI: proof_string_cluster_counts
    let text = unsafe { string_as_str(handle) };
    let (_, selected) = split_clusters(text, count, CountFrom::End);
    string_from_str(selected)
}

/// Returns a newly owned `String` dropping the first `count` extended grapheme clusters.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// SAFETY: The caller lends a live string or the null empty sentinel.
// KANI: proof_string_cluster_counts
pub unsafe extern "C" fn rt_string_drop_first(
    handle: *const BufferHeader,
    count: usize,
) -> *mut BufferHeader {
    // SAFETY: The borrowed string stays live until the selected bytes are copied.
    // KANI: proof_string_cluster_counts
    let text = unsafe { string_as_str(handle) };
    let (_, selected) = split_clusters(text, count, CountFrom::Start);
    string_from_str(selected)
}

/// Returns a newly owned `String` dropping the last `count` extended grapheme clusters.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// SAFETY: The caller lends a live string or the null empty sentinel.
// KANI: proof_string_cluster_counts
pub unsafe extern "C" fn rt_string_drop_last(
    handle: *const BufferHeader,
    count: usize,
) -> *mut BufferHeader {
    // SAFETY: The borrowed string stays live until the selected bytes are copied.
    // KANI: proof_string_cluster_counts
    let text = unsafe { string_as_str(handle) };
    let (selected, _) = split_clusters(text, count, CountFrom::End);
    string_from_str(selected)
}

/// Steps one extended grapheme cluster starting at `*byte_offset`, advancing
/// `*byte_offset` and writing a newly owned cluster `String` to `*out_cluster`.
///
/// Returns `true` if a cluster was produced, or `false` when `*byte_offset` is
/// at or past the end of `handle`.
///
/// # Safety
/// - `handle` must be null or a valid, live Finch `String` `BufferHeader`.
/// - `byte_offset` and `out_cluster` must be valid, non-null writable pointers.
/// - `*byte_offset` must be a valid UTF-8 character boundary within `handle`
///   (or `>= byte_len`).
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_next_cluster(
    handle: *const BufferHeader,
    byte_offset: *mut usize,
    out_cluster: *mut *mut BufferHeader,
) -> bool {
    if byte_offset.is_null() || out_cluster.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    // SAFETY: Caller guarantees `byte_offset` is readable and writable.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let offset = unsafe { *byte_offset };
    if offset >= s.len() || !s.is_char_boundary(offset) {
        // SAFETY: Caller guarantees `out_cluster` is writable.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            *out_cluster = EMPTY_BUFFER_HANDLE;
        }
        return false;
    }
    if let Some(cluster) = s[offset..].graphemes(true).next() {
        let next_off = offset + cluster.len();
        let owned = string_from_str(cluster);
        // SAFETY: Caller guarantees `byte_offset` and `out_cluster` are writable.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            *byte_offset = next_off;
            *out_cluster = owned;
        }
        true
    } else {
        // SAFETY: Caller guarantees `out_cluster` is writable.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            *out_cluster = EMPTY_BUFFER_HANDLE;
        }
        false
    }
}

/// Performs a checked half-open UTF-8 byte slice `start..<end` requiring
/// ordered, in-bounds endpoints on UTF-8 scalar boundaries
/// (`guide/src/strings-and-collections.md#no-integer-indexing--use-checked-sliceutf8`).
///
/// Returns `true` and writes the owned slice handle to `*out_handle` when valid
/// (empty valid ranges write `EMPTY_BUFFER_HANDLE` and return `true`). Returns
/// `false` and writes `EMPTY_BUFFER_HANDLE` when invalid (`nil`).
///
/// # Safety
/// - `handle` must be null or a valid, live Finch `String` `BufferHeader`.
/// - `out_handle` must be a valid, non-null writable pointer.
#[unsafe(no_mangle)]
// KANI: proof_string_utf8_validation_and_slice_bounds
pub unsafe extern "C" fn rt_string_slice_utf8(
    handle: *const BufferHeader,
    start: usize,
    end: usize,
    out_handle: *mut *mut BufferHeader,
) -> bool {
    if out_handle.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    let s = unsafe { string_as_str(handle) };
    let Some(sub) = validate_utf8_slice_range(s, start, end) else {
        // SAFETY: Caller guarantees `out_handle` is writable.
        // KANI: proof_string_utf8_validation_and_slice_bounds
        unsafe {
            *out_handle = EMPTY_BUFFER_HANDLE;
        }
        return false;
    };
    let result = string_from_str(sub);
    // SAFETY: Caller guarantees `out_handle` is writable.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    unsafe {
        *out_handle = result;
    }
    true
}

/// Strictly validates and decodes a Finch `Array<UInt8>` into a newly owned
/// `String` handle using a single allocation (`core::str::from_utf8`).
///
/// Returns `true` and writes the owned handle to `*out_handle` when valid
/// (null or empty arrays yield `EMPTY_BUFFER_HANDLE` and return `true`).
/// Returns `false` and writes `EMPTY_BUFFER_HANDLE` when `bytes_buf` contains
/// invalid UTF-8 (overlong encodings, surrogates, scalars above `U+10FFFF`, or
/// truncated sequences).
///
/// # Safety
/// - `bytes_buf` must be null or a valid, live Finch `Array<UInt8>` `BufferHeader`.
/// - `out_handle` must be a valid, non-null writable pointer.
#[unsafe(no_mangle)]
// KANI: proof_string_from_utf8_array_slice_kernel
pub unsafe extern "C" fn rt_string_from_utf8_array(
    bytes_buf: *const BufferHeader,
    out_handle: *mut *mut BufferHeader,
) -> bool {
    if out_handle.is_null() {
        return false;
    }
    let slot = bytes_buf.cast::<ObjHeader>();
    // SAFETY: The caller keeps the input immutable for this conversion.
    // KANI: proof_string_from_utf8_array_slice_kernel
    let input = unsafe { Input::from_slot(&slot) };
    let Ok(s) = input.text() else {
        // SAFETY: Caller guarantees `out_handle` is non-null and writable.
        // KANI: proof_string_from_utf8_array_slice_kernel
        unsafe {
            *out_handle = EMPTY_BUFFER_HANDLE;
        }
        return false;
    };
    let result = string_from_str(s);
    // SAFETY: Caller guarantees `out_handle` is non-null and writable.
    // KANI: proof_string_from_utf8_array_slice_kernel
    unsafe {
        *out_handle = result;
    }
    true
}

/// Decodes a Finch `Array<UInt8>` into a newly owned `String` handle, replacing
/// each invalid UTF-8 sequence with `U+FFFD` (`String::from_utf8_lossy`).
///
/// Null or empty arrays yield `EMPTY_BUFFER_HANDLE`.
///
/// # Safety
/// `bytes_buf` must be null or a valid, live Finch `Array<UInt8>` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_from_utf8_array_slice_kernel
pub unsafe extern "C" fn rt_string_from_utf8_lossy_array(
    bytes_buf: *const BufferHeader,
) -> *mut BufferHeader {
    let slot = bytes_buf.cast::<ObjHeader>();
    // SAFETY: The caller keeps the input immutable for this conversion.
    // KANI: proof_string_from_utf8_array_slice_kernel
    let input = unsafe { Input::from_slot(&slot) };
    let cow = String::from_utf8_lossy(input.bytes());
    string_from_str(&cow)
}

/// Normalizes `handle` using the specified Unicode [`NormalizationForm`] tag
/// (`0 = NFC`, `1 = NFD`, `2 = NFKC`, `3 = NFKD`) and returns a newly owned
/// Finch `String` handle (`guide/src/strings-and-collections.md#exact-byte-equality-and-explicit-normalization`).
///
/// Traps (aborts) on an unknown `form` discriminant.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_normalize(
    handle: *const BufferHeader,
    form: u8,
) -> *mut BufferHeader {
    let Some(norm) = NormalizationForm::from_u8(form) else {
        eprintln!("finch runtime trap: invalid NormalizationForm tag {form}");
        std::process::abort();
    };
    if handle.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller guarantees `handle` is a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    let normalized: String = match norm {
        NormalizationForm::Nfc => s.nfc().collect(),
        NormalizationForm::Nfd => s.nfd().collect(),
        NormalizationForm::Nfkc => s.nfkc().collect(),
        NormalizationForm::Nfkd => s.nfkd().collect(),
    };
    string_from_str(&normalized)
}

/// Formats a signed 64-bit integer as a newly owned Finch `String`.
///
/// # Safety
/// Safe to invoke with any `i64`; caller owns the returned handle.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_from_i64(val: i64) -> *mut BufferHeader {
    string_from_str(&val.to_string())
}

/// Formats a boolean as a newly owned Finch `String` (`"true"` or `"false"`).
///
/// # Safety
/// Safe to invoke with any `bool`; caller owns the returned handle.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_from_bool(val: bool) -> *mut BufferHeader {
    string_from_str(if val { "true" } else { "false" })
}

/// Counts Unicode scalar values (`char`s) in `handle` (`text.scalars.count`).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_scalar_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    unsafe { string_scalar_count(handle) }
}

/// Returns `true` if `handle` begins with `prefix`.
///
/// # Safety
/// `handle` and `prefix` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_has_prefix(
    handle: *const BufferHeader,
    prefix: *const BufferHeader,
) -> bool {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, p) = unsafe { (string_as_str(handle), string_as_str(prefix)) };
    s.starts_with(p)
}

/// Returns `true` if `handle` ends with `suffix`.
///
/// # Safety
/// `handle` and `suffix` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_has_suffix(
    handle: *const BufferHeader,
    suffix: *const BufferHeader,
) -> bool {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, p) = unsafe { (string_as_str(handle), string_as_str(suffix)) };
    s.ends_with(p)
}

/// Returns `true` if `handle` contains `needle`.
///
/// # Safety
/// `handle` and `needle` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_contains(
    handle: *const BufferHeader,
    needle: *const BufferHeader,
) -> bool {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, n) = unsafe { (string_as_str(handle), string_as_str(needle)) };
    s.contains(n)
}

/// Finds the first UTF-8 byte offset of `needle` inside `handle`.
///
/// Returns `true` and writes the byte offset to `*out_offset` if found, else `false`.
///
/// # Safety
/// - `handle` and `needle` must be null or valid, live Finch `String` `BufferHeader`s.
/// - `out_offset` must be a valid, non-null writable pointer.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_byte_offset_of(
    handle: *const BufferHeader,
    needle: *const BufferHeader,
    out_offset: *mut i64,
) -> bool {
    if out_offset.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, n) = unsafe { (string_as_str(handle), string_as_str(needle)) };
    if let Some(off) = s.find(n) {
        // SAFETY: Caller guarantees `out_offset` is writable.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            *out_offset = off as i64;
        }
        true
    } else {
        // SAFETY: Caller guarantees `out_offset` is writable.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            *out_offset = 0;
        }
        false
    }
}

/// Returns a newly owned `String` with leading and trailing Unicode whitespace removed.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_trimmed(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    string_from_str(s.trim())
}

/// Returns a newly owned lowercased `String`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_lowercased(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    string_from_str(&s.to_lowercase())
}

/// Returns a newly owned uppercased `String`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_uppercased(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    string_from_str(&s.to_uppercase())
}

/// Returns a newly owned `String` replacing all occurrences of `target` with `replacement`.
///
/// # Safety
/// All three handles must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_replacing(
    handle: *const BufferHeader,
    target: *const BufferHeader,
    replacement: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees all handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, t, r) = unsafe {
        (
            string_as_str(handle),
            string_as_str(target),
            string_as_str(replacement),
        )
    };
    if t.is_empty() {
        return string_from_str(s);
    }
    string_from_str(&s.replace(t, r))
}

/// Returns a newly owned `String` repeating `handle` `count` times (`count <= 0` -> empty).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_repeating(
    handle: *const BufferHeader,
    count: i64,
) -> *mut BufferHeader {
    if count <= 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    string_from_str(&s.repeat(count as usize))
}

/// Splits `handle` by `separator` into a newly owned Finch `Array<String>`.
///
/// # Safety
/// `handle` and `separator` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_split(
    handle: *const BufferHeader,
    separator: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let (s, sep) = unsafe { (string_as_str(handle), string_as_str(separator)) };
    let ops = crate::collections::array::array_elem_ops_string();
    let mut arr = EMPTY_BUFFER_HANDLE;
    let parts: Vec<&str> = if sep.is_empty() {
        s.graphemes(true).collect()
    } else {
        s.split(sep).collect()
    };
    for part in parts {
        let elem = string_from_str(part);
        // SAFETY: `arr` is empty or a valid `Array<String>`; `elem` is a valid `*mut BufferHeader`
        // slot matching `ops` (`array_elem_ops_rc`). `rt_array_push` retains `elem` internally,
        // so release our local claim on `elem` immediately after pushing.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            arr = crate::collections::array::rt_array_push(
                arr,
                (&elem as *const *mut BufferHeader).cast::<u8>(),
                &ops,
            );
            if !elem.is_null() {
                crate::arc::header::rt_rc_dec(elem.cast());
            }
        }
    }
    arr
}

/// Splits `handle` into lines (`\n` / `\r\n`) as a newly owned Finch `Array<String>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_lines(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    let ops = crate::collections::array::array_elem_ops_string();
    let mut arr = EMPTY_BUFFER_HANDLE;
    for line in s.lines() {
        let elem = string_from_str(line);
        // SAFETY: `arr` is empty or a valid `Array<String>`; `elem` matches `ops`.
        // `rt_array_push` retains `elem` internally, so release our local claim.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            arr = crate::collections::array::rt_array_push(
                arr,
                (&elem as *const *mut BufferHeader).cast::<u8>(),
                &ops,
            );
            if !elem.is_null() {
                crate::arc::header::rt_rc_dec(elem.cast());
            }
        }
    }
    arr
}

/// Copies the UTF-8 bytes of `handle` into a newly owned Finch `Array<UInt8>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_utf8_to_array(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let bytes = unsafe { string_as_bytes(handle) };
    let ops = crate::collections::array::array_elem_ops_copy::<u8>();
    let mut arr = EMPTY_BUFFER_HANDLE;
    for &b in bytes {
        // SAFETY: `b` matches `u8` layout in `ops`.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        arr = unsafe {
            crate::collections::array::rt_array_push(arr, (&b as *const u8).cast::<u8>(), &ops)
        };
    }
    arr
}

/// Copies the Unicode scalar values of `handle` into a newly owned Finch `Array<UInt32>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_string_scalars_to_array(
    handle: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let s = unsafe { string_as_str(handle) };
    let ops = crate::collections::array::array_elem_ops_copy::<u32>();
    let mut arr = EMPTY_BUFFER_HANDLE;
    for ch in s.chars() {
        let scalar = ch as u32;
        // SAFETY: `scalar` matches `u32` layout in `ops`.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        arr = unsafe {
            crate::collections::array::rt_array_push(
                arr,
                (&scalar as *const u32).cast::<u8>(),
                &ops,
            )
        };
    }
    arr
}

/// Joins an `Array<String>` using `separator` into a newly owned Finch `String`.
///
/// # Safety
/// - `arr` must be null or a valid `Array<String>` `BufferHeader`.
/// - `separator` must be null or a valid `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_concat_cmp_and_c_abi_null_guards
pub unsafe extern "C" fn rt_array_join_strings(
    arr: *const BufferHeader,
    separator: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `arr` and `separator` are valid buffer handles.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let len = unsafe { crate::collections::array::rt_array_len(arr) };
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller guarantees `separator` is null or a live `String` buffer.
    // KANI: proof_string_concat_cmp_and_c_abi_null_guards
    let sep = unsafe { string_as_str(separator) };
    let mut out = String::new();
    for i in 0..len {
        if i > 0 {
            out.push_str(sep);
        }
        let mut elem: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        // SAFETY: `i < len` and `arr` holds `*mut BufferHeader` string elements.
        // KANI: proof_string_concat_cmp_and_c_abi_null_guards
        unsafe {
            crate::collections::array::rt_array_get(
                arr,
                i,
                (&mut elem as *mut *mut BufferHeader).cast::<u8>(),
            );
            out.push_str(string_as_str(elem));
            if !elem.is_null() {
                crate::arc::header::rt_rc_dec(elem.cast());
            }
        }
    }
    string_from_str(&out)
}
