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

use crate::ffi::{Input, borrow_finch_string, output_slot};
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use std::alloc::Layout;
use std::cmp::Ordering as CmpOrdering;
use std::str::Utf8Error;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    buffer_data_ptr, buffer_len, status,
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use super::array::{
    array_elem_ops_string, array_from_slice, extend, rt_array_data_ptr, rt_array_len,
};
use super::buffer;
use super::elem::Transfer;
use crate::arc::header::{rt_rc_inc, try_demote_unique_cow_buffer};
use crate::arc::obj_claim::Claim;

/// Unique static `TypeDesc::type_id` for Finch UTF-8 `String` CoW buffers.
pub const STRING_TYPE_ID: u64 = 0x4649_4E43_485F_5354; // "FINCH_ST"

/// Unicode normalization forms supported by [`rt_string_normalize`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalizationForm {
    /// Canonical Decomposition, followed by Canonical Composition (NFC).
    Nfc = status::NORMALIZATION_NFC,
    /// Canonical Decomposition (NFD).
    Nfd = status::NORMALIZATION_NFD,
    /// Compatibility Decomposition, followed by Canonical Composition (NFKC).
    Nfkc = status::NORMALIZATION_NFKC,
    /// Compatibility Decomposition (NFKD).
    Nfkd = status::NORMALIZATION_NFKD,
}

impl NormalizationForm {
    /// Decodes a raw `u8` tag into a `NormalizationForm`.
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            status::NORMALIZATION_NFC => Some(Self::Nfc),
            status::NORMALIZATION_NFD => Some(Self::Nfd),
            status::NORMALIZATION_NFKC => Some(Self::Nfkc),
            status::NORMALIZATION_NFKD => Some(Self::Nfkd),
            _ => None,
        }
    }
}

/// Computes the exact allocation layout for a string buffer of byte capacity `cap`
/// (including one trailing NUL byte).
#[cfg_attr(kani, kani::ensures(|layout| crate::kani_proofs::string::exact_layout(cap, *layout)))]
pub(crate) fn string_buffer_layout(cap: usize) -> Option<Layout> {
    let data_offset = BufferHeader::data_offset(1);
    let total = data_offset.checked_add(cap)?.checked_add(1)?;
    Layout::from_size_align(total, core::mem::align_of::<BufferHeader>()).ok()
}

/// The layout of a buffer. Traps if it cannot exist.
fn allocation_layout(cap: usize) -> Layout {
    string_buffer_layout(cap).unwrap_or_else(|| {
        eprintln!("finch runtime trap: string buffer allocation size overflow");
        std::process::abort();
    })
}

#[inline]
fn joined_len(first: usize, second: usize) -> usize {
    first.checked_add(second).unwrap_or_else(|| {
        eprintln!("finch runtime trap: string concatenation length overflow");
        std::process::abort();
    })
}

/// The capacity for `needed` bytes in a buffer of `cap` that is too small.
/// Growing by half keeps a sequence of appends linear and leaves at most a
/// third of the bytes unused. The allocation then ends with a whole word,
/// which the allocator reserves anyway and a short text soon needs.
#[cfg_attr(kani, kani::requires(needed > cap))]
#[cfg_attr(kani, kani::ensures(|grown| *grown >= needed && (*grown <= needed | 7 || *grown - cap <= cap / 2 + 7)))]
#[cfg_attr(kani, kani::ensures(|grown| cap > usize::MAX - cap / 2 || *grown - cap >= cap / 2))]
pub(crate) fn grown_capacity(cap: usize, needed: usize) -> usize {
    needed.max(cap.saturating_add(cap / 2)) | 7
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
        let layout = allocation_layout((*buf).cap);
        buffer::free(payload.cast(), layout);
    }
}

/// Storage-only deallocator for `STRING_TYPE_ID`.
///
/// # Safety
/// `obj` must be a valid `String` `BufferHeader` ready to be deallocated.
// KANI: proof_string_utf8_validation_and_slice_bounds
pub(crate) unsafe fn string_free_storage_only(obj: *mut ObjHeader) {
    string_destroy_and_dealloc(obj.cast::<u8>());
}

/// Static runtime descriptor for Finch `String` CoW buffers. The text
/// literals of a program name it as [`finch_abi::symbols::STRING_DESCRIPTOR`].
#[unsafe(export_name = "rt_string_type_desc")]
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

/// Copy validated UTF-8 into a new local buffer. Empty strings use the null sentinel.
pub fn string_from_str(s: &str) -> *mut BufferHeader {
    string_with(s.len(), |rest| {
        rest.push(s);
    })
}

enum AsciiCase {
    Lower,
    Upper,
}

fn copy_case(text: &str, case: AsciiCase) -> *mut BufferHeader {
    // Avoid the temporary allocation for short ASCII strings. For longer
    // inputs let Rust convert the ASCII prefix as part of Unicode mapping,
    // without making a separate pass over the source first.
    if text.len() <= 32 && text.is_ascii() {
        return string_with(text.len(), |rest| {
            let copy = rest.push(text);
            match case {
                AsciiCase::Lower => copy.make_ascii_lowercase(),
                AsciiCase::Upper => copy.make_ascii_uppercase(),
            }
        });
    }
    let mapped = match case {
        AsciiCase::Lower => text.to_lowercase(),
        AsciiCase::Upper => text.to_uppercase(),
    };
    string_from_str(&mapped)
}

/// The bytes of a new string that have not been written yet.
struct Unwritten<'a> {
    next: *mut u8,
    left: usize,
    buffer: PhantomData<&'a mut u8>,
}

impl<'a> Unwritten<'a> {
    /// Copies `part` to the front and returns the copy. A join of whole
    /// strings is always a UTF-8 boundary.
    #[inline]
    fn push(&mut self, part: &str) -> &'a mut str {
        assert!(part.len() <= self.left, "string part past the end");
        // SAFETY: The part fits in the unwritten bytes of an allocation that
        // is not published yet, so it cannot overlap them. Each byte is
        // handed out once, as the copy of valid UTF-8.
        // KANI: proof_string_concat_ownership
        unsafe {
            let at = self.next;
            // Most separators are one byte, which needs no call.
            if let [byte] = part.as_bytes() {
                at.write(*byte);
            } else {
                core::ptr::copy_nonoverlapping(part.as_ptr(), at, part.len());
            }
            self.next = at.add(part.len());
            self.left -= part.len();
            let copy = core::slice::from_raw_parts_mut(at, part.len());
            core::str::from_utf8_unchecked_mut(copy)
        }
    }
}

/// Allocates a string of exactly `len` bytes, which `fill` has to write.
#[inline]
fn string_with(len: usize, fill: impl FnOnce(&mut Unwritten<'_>)) -> *mut BufferHeader {
    string_with_room(len, len, fill)
}

/// Like [`string_with`], with room for `cap` bytes.
#[inline]
fn string_with_room(
    len: usize,
    cap: usize,
    fill: impl FnOnce(&mut Unwritten<'_>),
) -> *mut BufferHeader {
    assert!(len <= cap, "a string needs room for its bytes");
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: The new allocation has room for `len` bytes and the terminator.
    // All of them are written before the buffer is returned.
    // KANI: proof_string_concat_ownership
    unsafe {
        let buf = buffer::allocate(allocation_layout(cap), &STRING_TYPE_DESC, len, cap);
        let data = buffer_data_ptr(buf, 1);
        let mut rest = Unwritten {
            next: data,
            left: len,
            buffer: PhantomData,
        };
        fill(&mut rest);
        assert!(rest.left == 0, "string ends before its length");
        *data.add(len) = 0;
        buf
    }
}

/// An f-string appends its next part to the first two. Like
/// [`grown_capacity`], leave it the rest of a word that is allocated anyway.
fn join_two(first: &str, second: &str) -> *mut BufferHeader {
    let len = joined_len(first.len(), second.len());
    string_with_room(len, len | 7, |rest| {
        rest.push(first);
        rest.push(second);
    })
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
#[cfg_attr(kani, kani::ensures(|part| crate::kani_proofs::string::exact_slice(s, start, end, *part)))]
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
// KANI: proof_string_crlf_counts
pub unsafe fn string_scalar_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_string_crlf_counts
    let s = unsafe { borrow_finch_string(&handle) };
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
    handle: Claim<true>,
    byte_offset: usize,
}

impl StringGraphemeCursor {
    /// Creates a cursor retaining `handle` (null = empty string).
    ///
    /// # Safety
    /// If `handle` is non-null, it must be a live Finch `String` `BufferHeader`.
    // KANI: proof_string_cursor_claim
    pub unsafe fn new(handle: *mut BufferHeader) -> Self {
        // SAFETY: The borrowed string is live for this call. Its bytes
        // contain no strong edges, so final release needs no cycle check.
        // KANI: proof_string_cursor_claim
        let handle = unsafe { Claim::retain(handle.cast()) };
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
        // KANI: proof_string_cursor_step
        let has_next = unsafe {
            rt_string_next_cluster(
                self.handle.as_ptr().cast(),
                core::ptr::addr_of_mut!(self.byte_offset),
                core::ptr::addr_of_mut!(out),
            )
        };
        if has_next { Some(out) } else { None }
    }
}

// ---------------------------------------------------------------------------
// C ABI Exports (`finch_abi::symbols::RT_STRING_*`)
// ---------------------------------------------------------------------------

// A missing value and a valid empty string both clear the destination.
// Only the status distinguishes them. Borrow the slot before constructing
// any owned output so a declined result cannot leak a claim.
fn publish_utf8(slot: &mut MaybeUninit<*mut BufferHeader>, text: Option<&str>) -> bool {
    slot.write(text.map_or(EMPTY_BUFFER_HANDLE, string_from_str));
    text.is_some()
}

/// Constructs a Finch `String` from raw UTF-8 bytes with validation.
///
/// Writes the resulting handle to `*out_handle` and returns `true` on valid
/// UTF-8 (`""` writes `EMPTY_BUFFER_HANDLE` and returns `true`). Returns `false`
/// and writes `EMPTY_BUFFER_HANDLE` if the bytes are not valid UTF-8.
///
/// # Safety
/// - A non-null output must be exclusively writable and disjoint from the input.
/// - A non-null input must be readable for `len` bytes. Null with nonzero
///   length is rejected. A null output declines the operation.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(out_handle.is_null() || kani::mem::can_write(out_handle)))]
// KANI: proof_string_raw_input
pub unsafe extern "C" fn rt_string_from_utf8(
    ptr: *const u8,
    len: usize,
    mut out_handle: *mut *mut BufferHeader,
) -> bool {
    // SAFETY: A supplied slot is exclusive and can receive one handle.
    // KANI: proof_string_raw_input
    let Some(slot) = (unsafe { output_slot(&mut out_handle) }) else {
        return false;
    };
    // SAFETY: Non-null input spans len readable bytes disjoint from slot.
    // KANI: proof_string_raw_input
    let text = unsafe { validate_raw_utf8_input(ptr, len) };
    publish_utf8(slot, text.ok())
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

/// Appends to a string that has no other owner, and returns its claim.
///
/// # Safety
/// `buf` must be the only claim on a live `String` buffer, already checked
/// by [`try_demote_unique_cow_buffer`]. `more` must not borrow from `buf`.
#[cfg_attr(kani, kani::requires(crate::kani_proofs::string::only_owner(buf)))]
// KANI: proof_string_append_in_place
pub(crate) unsafe fn append_to_unique(mut buf: *mut BufferHeader, more: &str) -> *mut BufferHeader {
    // SAFETY: The caller owns the live header.
    // KANI: proof_string_append_in_place
    let (len, cap) = unsafe { ((*buf).len, (*buf).cap) };
    let needed = joined_len(len, more.len());
    if needed > cap {
        let grown = grown_capacity(cap, needed);
        let (old, new) = (allocation_layout(cap), allocation_layout(grown));
        // SAFETY: `cap` gives the layout of the original allocation. Both
        // layouts have the same alignment. The old address is not used again.
        // KANI: proof_string_append_growth
        buf = unsafe { buffer::enlarge(buf, old, new, grown) };
    }
    // SAFETY: `needed <= cap`, with room for the terminator. `more` belongs
    // to another allocation. Both parts are UTF-8, and so is their join.
    // KANI: proof_string_append_in_place
    unsafe {
        let data = buffer_data_ptr(buf, 1);
        core::ptr::copy_nonoverlapping(more.as_ptr(), data.add(len), more.len());
        *data.add(needed) = 0;
        (*buf).len = needed;
    }
    buf
}

/// Appends `rhs` to `lhs`, consuming one claim on `lhs` and borrowing `rhs`.
/// The result keeps the storage of a unique `lhs`.
///
/// # Safety
/// `lhs` and `rhs` must each be null or a valid, live Finch `String`
/// `BufferHeader`. If both name one buffer, `rhs` must have its own claim.
#[runtime(takes(0))]
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::string::live_string(lhs)))]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::string::live_string(rhs)))]
#[cfg_attr(
    kani,
    kani::requires(crate::kani_proofs::string::separate_claims(lhs, rhs))
)]
// KANI: proof_string_concat_ownership
pub unsafe extern "C" fn rt_string_concat(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: The caller keeps `rhs` live and immutable.
    // KANI: proof_string_concat_ownership
    let more = unsafe { borrow_finch_string(&rhs) };
    if more.is_empty() {
        return lhs;
    }
    // SAFETY: The caller passed one claim on `lhs`. If it is the only one,
    // `rhs` names another buffer. Otherwise copy both and release the claim.
    // KANI: proof_string_concat_ownership
    unsafe {
        if try_demote_unique_cow_buffer(lhs) {
            return append_to_unique(lhs, more);
        }
        let old = Claim::<true>::take(lhs.cast());
        let start = string_as_str(lhs);
        if start.is_empty() {
            return Claim::<true>::retain(rhs.cast_mut().cast())
                .into_raw()
                .cast();
        }
        let joined = join_two(start, more);
        drop(old);
        joined
    }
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
// KANI: proof_dict_string_key_adapters
pub unsafe extern "C" fn rt_string_hash(
    handle: *const BufferHeader,
    seed0: u64,
    seed1: u64,
) -> u64 {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_dict_string_key_adapters
    let bytes = unsafe { string_as_bytes(handle) };
    siphash_1_3(bytes, seed0, seed1)
}

/// Counts extended grapheme clusters in `handle` (`guide/src/strings-and-collections.md#grapheme-clusters-scalars-and-utf-8-bytes`).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_crlf_counts
pub unsafe extern "C" fn rt_string_cluster_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_crlf_counts
    let s = unsafe { borrow_finch_string(&handle) };
    // For all-ASCII input the only joined pair is CRLF (UAX #29 GB3).
    // One pass over adjacent bytes avoids walking the grapheme state machine.
    if s.is_ascii() {
        let joined = s
            .as_bytes()
            .windows(2)
            .filter(|pair| *pair == b"\r\n")
            .count();
        return s.len() - joined;
    }
    unicode_cluster_count(s)
}

// Keep the table-driven operations separate from byte and offset checks.
// The ASCII and terminal-step proofs reject a call across this boundary.
#[inline]
pub(crate) fn unicode_cluster_count(text: &str) -> usize {
    text.graphemes(true).count()
}

crate::batteries::input::buffer_export! {
    /// Read a byte of a UTF-8 view. Trap on either out-of-bounds direction.
    #[runtime(names_caller)]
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
    text.ok()
        .and_then(|s| next_cluster(s, usize::try_from(offset).ok()?))
        .map_or(EMPTY_BUFFER_HANDLE, string_from_str)
}

fn next_cluster(text: &str, offset: usize) -> Option<&str> {
    if offset >= text.len() {
        return None;
    }
    let rest = text.get(offset..)?;
    // A single remaining byte in valid UTF-8 is an entire ASCII scalar.
    // Avoid constructing a new grapheme cursor for the last such step.
    if rest.len() == 1 {
        return Some(rest);
    }
    first_unicode_cluster(rest)
}

#[inline]
pub(crate) fn first_unicode_cluster(text: &str) -> Option<&str> {
    text.graphemes(true).next()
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

/// Selects one side of a cut and returns it as a string.
///
/// # Safety
/// `handle` must be null or a live Finch `String` that stays live and
/// immutable during the call.
// KANI: proof_string_cluster_counts
unsafe fn cluster_part(
    handle: *const BufferHeader,
    count: usize,
    from: CountFrom,
    pick: impl for<'a> FnOnce((&'a str, &'a str)) -> &'a str,
) -> *mut BufferHeader {
    // SAFETY: The part borrows the live string only until it is copied.
    // KANI: proof_string_cluster_counts
    unsafe {
        let text = borrow_finch_string(&handle);
        part_of(handle, pick(split_clusters(text, count, from)))
    }
}

/// Returns a part of a string. The whole string is shared, not copied.
///
/// # Safety
/// `handle` must be null or a live Finch `String`, and `part` a slice of it.
// KANI: proof_string_case_and_trim
unsafe fn part_of(handle: *const BufferHeader, part: &str) -> *mut BufferHeader {
    // SAFETY: The caller's claim keeps the string live while this takes
    // another one. An edit through either makes a copy first.
    // KANI: proof_string_case_and_trim
    unsafe {
        if part.len() < buffer_len(handle) {
            return string_from_str(part);
        }
        rt_rc_inc(handle.cast_mut().cast());
    }
    handle.cast_mut()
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
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_string_cluster_counts
    unsafe { cluster_part(handle, count, CountFrom::Start, |cut| cut.0) }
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
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_string_cluster_counts
    unsafe { cluster_part(handle, count, CountFrom::End, |cut| cut.1) }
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
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_string_cluster_counts
    unsafe { cluster_part(handle, count, CountFrom::Start, |cut| cut.1) }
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
    // SAFETY: The caller satisfies the same contract.
    // KANI: proof_string_cluster_counts
    unsafe { cluster_part(handle, count, CountFrom::End, |cut| cut.0) }
}

/// Steps one extended grapheme cluster starting at `*byte_offset`, advancing
/// `*byte_offset` and writing a newly owned cluster `String` to `*out_cluster`.
///
/// On exhaustion or an invalid offset, clear the output, preserve the
/// offset and return false. Missing slots decline the whole operation.
///
/// # Safety
/// - `handle` must be null or a valid, live Finch `String` `BufferHeader`.
/// - Non-null slots must be exclusively writable and disjoint from one
///   another and the string. The offset must be initialized.
#[cfg_attr(kani, kani::requires(crate::kani_proofs::string::live_string(handle)))]
#[cfg_attr(kani, kani::requires(byte_offset.is_null() || kani::mem::can_dereference(byte_offset)))]
#[cfg_attr(kani, kani::requires(out_cluster.is_null() || kani::mem::can_write(out_cluster)))]
// KANI: proof_string_cursor_step
pub unsafe extern "C" fn rt_string_next_cluster(
    handle: *const BufferHeader,
    byte_offset: *mut usize,
    mut out_cluster: *mut *mut BufferHeader,
) -> bool {
    // SAFETY: The caller lends disjoint slots, with an initialized offset.
    // KANI: proof_string_cursor_step
    let (Some(offset), Some(out)) =
        (unsafe { (byte_offset.as_mut(), output_slot(&mut out_cluster)) })
    else {
        return false;
    };
    // SAFETY: The caller keeps the string immutable for this call.
    // KANI: proof_string_cursor_step
    let text = unsafe { borrow_finch_string(&handle) };
    let cluster = next_cluster(text, *offset);
    if let Some(part) = cluster {
        // The selected cluster is a subslice of text[offset..].
        *offset += part.len();
    }
    publish_utf8(out, cluster)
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
/// - A non-null output must be exclusively writable and disjoint from the input.
///   A null output declines the operation.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(crate::kani_proofs::string::live_string(handle)))]
#[cfg_attr(kani, kani::requires(out_handle.is_null() || kani::mem::can_write(out_handle)))]
// KANI: proof_utf8_real_rt_string_slice_utf8_soundness
pub unsafe extern "C" fn rt_string_slice_utf8(
    handle: *const BufferHeader,
    start: usize,
    end: usize,
    mut out_handle: *mut *mut BufferHeader,
) -> bool {
    // SAFETY: A supplied slot is exclusive and can receive one handle.
    // KANI: proof_utf8_real_rt_string_slice_utf8_soundness
    let Some(slot) = (unsafe { output_slot(&mut out_handle) }) else {
        return false;
    };
    // SAFETY: The caller keeps the input immutable until the copy completes.
    // KANI: proof_utf8_real_rt_string_slice_utf8_soundness
    let text = unsafe { borrow_finch_string(&handle) };
    publish_utf8(slot, validate_utf8_slice_range(text, start, end))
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
/// - A non-null output must be exclusively writable and disjoint from the input.
///   A null output declines the operation.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(out_handle.is_null() || kani::mem::can_write(out_handle)))]
// KANI: proof_string_array_decoding
pub unsafe extern "C" fn rt_string_from_utf8_array(
    bytes_buf: *const BufferHeader,
    mut out_handle: *mut *mut BufferHeader,
) -> bool {
    // SAFETY: A supplied slot is exclusive and can receive one handle.
    // KANI: proof_string_array_decoding
    let Some(out) = (unsafe { output_slot(&mut out_handle) }) else {
        return false;
    };
    let slot = bytes_buf.cast::<ObjHeader>();
    // SAFETY: The caller keeps the input immutable for this conversion.
    // KANI: proof_string_array_decoding
    let input = unsafe { Input::from_slot(&slot) };
    publish_utf8(out, input.text().ok())
}

/// Decodes a Finch `Array<UInt8>` into a newly owned `String` handle, replacing
/// each invalid UTF-8 sequence with `U+FFFD` (`String::from_utf8_lossy`).
///
/// Null or empty arrays yield `EMPTY_BUFFER_HANDLE`.
///
/// # Safety
/// `bytes_buf` must be null or a valid, live Finch `Array<UInt8>` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_lossy_decoding
pub unsafe extern "C" fn rt_string_from_utf8_lossy_array(
    bytes_buf: *const BufferHeader,
) -> *mut BufferHeader {
    let slot = bytes_buf.cast::<ObjHeader>();
    // SAFETY: The caller keeps the input immutable for this conversion.
    // KANI: proof_string_lossy_decoding
    let input = unsafe { Input::from_slot(&slot) };
    let bytes = input.bytes();
    // Keep the validated prefix borrowed. When a late error needs repair,
    // only the malformed suffix goes through a temporary Rust String.
    let prefix = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    if prefix.len() == bytes.len() {
        return string_from_str(prefix);
    }
    repair_utf8(prefix, &bytes[prefix.len()..])
}

pub(crate) fn repair_utf8(prefix: &str, suffix: &[u8]) -> *mut BufferHeader {
    let repaired = String::from_utf8_lossy(suffix);
    join_two(prefix, &repaired)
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
// KANI: proof_string_normalization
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
    // KANI: proof_string_normalization
    let s = unsafe { borrow_finch_string(&handle) };
    // All four forms preserve ASCII exactly. Copy once into the new
    // Finch buffer without allocating intermediate normalization storage.
    if s.is_ascii() {
        return string_from_str(s);
    }
    let normalized: String = match norm {
        NormalizationForm::Nfc => s.nfc().collect(),
        NormalizationForm::Nfd => s.nfd().collect(),
        NormalizationForm::Nfkc => s.nfkc().collect(),
        NormalizationForm::Nfkd => s.nfkd().collect(),
    };
    string_from_str(&normalized)
}

/// Formats a signed 64-bit integer as a newly owned Finch `String`.
#[unsafe(no_mangle)]
pub extern "C" fn rt_string_from_i64(val: i64) -> *mut BufferHeader {
    let mut buf = [0u8; 20];
    string_from_str(crate::core_io::format_i64_stack(val, &mut buf))
}

/// Formats a boolean as a newly owned Finch `String` (`"true"` or `"false"`).
#[unsafe(no_mangle)]
pub extern "C" fn rt_string_from_bool(val: bool) -> *mut BufferHeader {
    string_from_str(if val { "true" } else { "false" })
}

/// Counts Unicode scalar values (`char`s) in `handle` (`text.scalars.count`).
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_crlf_counts
pub unsafe extern "C" fn rt_string_scalar_count(handle: *const BufferHeader) -> usize {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_crlf_counts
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
    let (s, p) = unsafe { (borrow_finch_string(&handle), borrow_finch_string(&prefix)) };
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
    let (s, p) = unsafe { (borrow_finch_string(&handle), borrow_finch_string(&suffix)) };
    s.ends_with(p)
}

/// Returns `true` if `handle` contains `needle`.
///
/// # Safety
/// `handle` and `needle` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_search
pub unsafe extern "C" fn rt_string_contains(
    handle: *const BufferHeader,
    needle: *const BufferHeader,
) -> bool {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_search
    let (s, n) = unsafe { (borrow_finch_string(&handle), borrow_finch_string(&needle)) };
    s.contains(n)
}

/// Finds the first UTF-8 byte offset of `needle` inside `handle`.
///
/// Write the first matching byte offset or zero on failure. The status
/// distinguishes a match at the start from a missing substring.
///
/// # Safety
/// - `handle` and `needle` must be null or valid, live Finch `String` `BufferHeader`s.
/// - A non-null output must be exclusively writable and disjoint from the inputs.
///   A null output declines the operation.
#[unsafe(no_mangle)]
#[cfg_attr(kani, kani::requires(out_offset.is_null() || kani::mem::can_write(out_offset)))]
// KANI: proof_string_search
pub unsafe extern "C" fn rt_string_byte_offset_of(
    handle: *const BufferHeader,
    needle: *const BufferHeader,
    mut out_offset: *mut i64,
) -> bool {
    // SAFETY: A supplied slot is exclusive and can receive one offset.
    // KANI: proof_string_search
    let Some(slot) = (unsafe { output_slot(&mut out_offset) }) else {
        return false;
    };
    // SAFETY: The caller keeps both strings immutable through the search.
    // KANI: proof_string_search
    let (s, n) = unsafe { (borrow_finch_string(&handle), borrow_finch_string(&needle)) };
    let found = s.find(n);
    slot.write(found.unwrap_or_default() as i64);
    found.is_some()
}

/// Returns a newly owned `String` with leading and trailing Unicode whitespace removed.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_case_and_trim
pub unsafe extern "C" fn rt_string_trimmed(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_case_and_trim
    unsafe { part_of(handle, borrow_finch_string(&handle).trim()) }
}

/// Returns a newly owned lowercased `String`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_case_and_trim
pub unsafe extern "C" fn rt_string_lowercased(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_case_and_trim
    let s = unsafe { borrow_finch_string(&handle) };
    copy_case(s, AsciiCase::Lower)
}

/// Returns a newly owned uppercased `String`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_case_and_trim
pub unsafe extern "C" fn rt_string_uppercased(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_case_and_trim
    let s = unsafe { borrow_finch_string(&handle) };
    copy_case(s, AsciiCase::Upper)
}

/// Returns a newly owned `String` replacing all occurrences of `target` with `replacement`.
///
/// # Safety
/// All three handles must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_replacement
pub unsafe extern "C" fn rt_string_replacing(
    handle: *const BufferHeader,
    target: *const BufferHeader,
    replacement: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees all handles are null or live `String` buffers.
    // KANI: proof_string_replacement
    let (s, t, r) = unsafe {
        (
            borrow_finch_string(&handle),
            borrow_finch_string(&target),
            borrow_finch_string(&replacement),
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
// KANI: proof_string_repeating
pub unsafe extern "C" fn rt_string_repeating(
    handle: *const BufferHeader,
    count: i64,
) -> *mut BufferHeader {
    if count <= 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_repeating
    let s = unsafe { borrow_finch_string(&handle) };
    string_from_str(&s.repeat(count as usize))
}

/// Splits `handle` by `separator` into a newly owned Finch `Array<String>`.
///
/// # Safety
/// `handle` and `separator` must be null or valid, live Finch `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_string_split
pub unsafe extern "C" fn rt_string_split(
    handle: *const BufferHeader,
    separator: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees both handles are null or live `String` buffers.
    // KANI: proof_string_split
    let (s, sep) = unsafe {
        (
            borrow_finch_string(&handle),
            borrow_finch_string(&separator),
        )
    };
    if sep.is_empty() {
        string_array(s.graphemes(true))
    } else {
        string_array(s.split(sep))
    }
}

/// Splits `handle` into lines (`\n` / `\r\n`) as a newly owned Finch `Array<String>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_parts
pub unsafe extern "C" fn rt_string_lines(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_parts
    let s = unsafe { borrow_finch_string(&handle) };
    string_array(s.lines())
}

/// Copies each piece into a new string that the array owns.
pub(crate) fn string_array<'a>(parts: impl Iterator<Item = &'a str>) -> *mut BufferHeader {
    leaf_array(parts.map(string_from_str))
}

/// Copies the two parts of each item into a new `[UInt8]` that the array owns.
pub(crate) fn byte_arrays<'a>(items: impl Iterator<Item = [&'a [u8]; 2]>) -> *mut BufferHeader {
    leaf_array(items.map(|[a, b]| super::array::alloc_u8_array_from_parts(a, b).cast()))
}

/// Every element is a new string or byte array that nobody else owns. The
/// two have the same operations, since both are shareable without cycles.
fn leaf_array(elements: impl Iterator<Item = *mut BufferHeader>) -> *mut BufferHeader {
    let ops = array_elem_ops_string();
    let mut array = EMPTY_BUFFER_HANDLE;
    for elem in elements {
        // SAFETY: The element is an owned buffer or the empty handle, and its
        // claim moves into an array without another owner.
        // KANI: proof_string_parts
        array = unsafe { extend(array, &ops, (&raw const elem).cast(), 1, Transfer::Move) };
    }
    array
}

/// Copies the UTF-8 bytes of `handle` into a newly owned Finch `Array<UInt8>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_units
pub unsafe extern "C" fn rt_string_utf8_to_array(handle: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_units
    let bytes = unsafe { string_as_bytes(handle) };
    super::array::alloc_u8_array(bytes).cast()
}

/// Copies the Unicode scalar values of `handle` into a newly owned Finch `Array<UInt32>`.
///
/// # Safety
/// `handle` must be null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_scalar_units
pub unsafe extern "C" fn rt_string_scalars_to_array(
    handle: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `handle` is null or a live `String` buffer.
    // KANI: proof_string_scalar_units
    let s = unsafe { borrow_finch_string(&handle) };
    let scalars: Vec<u32> = s.chars().map(u32::from).collect();
    array_from_slice(&scalars)
}

/// Joins an `Array<String>` using `separator` into a newly owned Finch `String`.
///
/// # Safety
/// - `arr` must be null or a live `Array<String>` with immutable elements through this call.
/// - `separator` must be null or a valid `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_string_join
pub unsafe extern "C" fn rt_array_join_strings(
    arr: *const BufferHeader,
    separator: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: Null represents the empty array. Otherwise the array is live.
    // KANI: proof_string_join
    let len = unsafe { rt_array_len(arr) };
    if len == 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: The nonempty array owns len initialized, aligned string slots.
    // Keep the array and separator borrowed through the final copy.
    // KANI: proof_string_join
    let (parts, sep) = unsafe {
        let data = rt_array_data_ptr(arr).cast::<*const BufferHeader>();
        (
            core::slice::from_raw_parts(data, len),
            borrow_finch_string(&separator),
        )
    };
    // SAFETY: The immutable array keeps each member live. No temporary
    // retain or release is needed while copying its bytes.
    // KANI: proof_string_join
    let text = |part| unsafe { borrow_finch_string(part) };
    let total = parts.iter().map(|part| text(part).len());
    let gaps = sep.len().saturating_mul(len - 1);
    string_with(total.fold(gaps, joined_len), |rest| {
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                rest.push(sep);
            }
            rest.push(text(part));
        }
    })
}
