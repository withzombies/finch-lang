//! Independent input owners, result checks, and small fixtures used by
//! the string proofs and their native smoke tests.
use crate::collections::array::{
    ARRAY_ACYCLIC_DESC, ArrayMeta, ElemOps, array_elem_ops_copy, array_elem_ops_string,
};
use crate::collections::string::*;
use core::alloc::Layout;
use core::ptr;
use core::sync::atomic::Ordering::Relaxed;
use finch_abi::BufferHeader;

pub(super) type Handle = *mut BufferHeader;

// Give the input an independent owner. The allocator and raw copies
// still run for each result. The pointer must retain provenance for
// both the header and the bytes, including the trailing zero.
#[repr(C)]
pub(super) struct Sample {
    header: BufferHeader,
    bytes: [u8; 5],
}

impl Sample {
    pub(super) fn new(text: &str) -> Self {
        let mut bytes = [0; 5];
        assert!(text.len() < bytes.len());
        bytes[..text.len()].copy_from_slice(text.as_bytes());
        Self {
            header: BufferHeader::new_local(&STRING_TYPE_DESC, text.len(), text.len()),
            bytes,
        }
    }

    pub(super) fn handle(&self) -> Handle {
        if self.header.len == 0 {
            ptr::null_mut()
        } else {
            ptr::from_ref(self).cast_mut().cast()
        }
    }

    pub(super) fn check_owner(&self) {
        assert!(
            self.header.is_uniquely_owned(),
            "preserve the caller's original string claim"
        );
    }
}

// Complete stack storage for a borrowed input array. Each constructor
// couples the matching element operations with the initialized values.
#[repr(C)]
pub(super) struct InputArray<T, const N: usize> {
    header: BufferHeader,
    meta: ArrayMeta,
    values: [T; N],
}

pub(super) type Bytes<const N: usize> = InputArray<u8, N>;

impl<const N: usize> Bytes<N> {
    pub(super) fn new(bytes: [u8; N]) -> Self {
        Self::input(bytes, array_elem_ops_copy::<u8>())
    }
}

pub(super) fn empty_parts() -> InputArray<Handle, 2> {
    InputArray::input([ptr::null_mut(); 2], array_elem_ops_string())
}

impl<T, const N: usize> InputArray<T, N> {
    fn input(values: [T; N], ops: ElemOps) -> Self {
        let data_offset = core::mem::offset_of!(Self, values);
        Self {
            header: BufferHeader::new_local(&ARRAY_ACYCLIC_DESC, N, N),
            meta: ArrayMeta {
                ops,
                data_offset,
                total_alloc_size: data_offset + size_of::<[T; N]>(),
                alloc_align: align_of::<Self>(),
            },
            values,
        }
    }

    pub(super) fn handle(&self) -> *const BufferHeader {
        ptr::from_ref(self).cast()
    }

    pub(super) fn check_owner(&self) {
        assert!(
            self.header.is_uniquely_owned(),
            "a borrowed array must keep its input claim"
        );
    }
}

// SAFETY: Each decrement here must leave an independent owner. Reaching
// the destruction queue would violate the claim being checked.
#[cfg(kani)]
pub(super) unsafe fn reject_final(_: *mut finch_abi::ObjHeader) {
    panic!("a borrowed string still has an owner")
}

/// Frees a string at once. The real worklist needs a thread-local destructor
/// that Kani 0.68 cannot compile.
// SAFETY: The decrement gave the caller the last claim.
#[cfg(kani)]
pub(super) unsafe fn dispose_string(obj: *mut finch_abi::ObjHeader) {
    // SAFETY: The string is not reachable any more and has no children.
    unsafe {
        assert!(
            (*obj).count.load(Relaxed) == 0,
            "release the last claim once"
        );
        string_free_storage_only(obj);
    }
}

// These bounded calls must return before reaching the Unicode tables.
// A call fails the proof rather than supplying a segmentation result.
#[cfg(kani)]
pub(super) fn reject_unicode_count(_: &str) -> usize {
    panic!("ASCII counting reached the Unicode fallback")
}

#[cfg(kani)]
pub(super) fn reject_unicode_step(_: &str) -> Option<&str> {
    panic!("terminal cursor step reached the Unicode fallback")
}

#[cfg(kani)]
pub(super) fn reject_valid_repair(_: &str, _: &[u8]) -> Handle {
    panic!("valid input must not reach UTF-8 repair")
}

// A header check is a precondition on the calls exercised by these proofs.
// The copy and read operations still have to establish their own bounds.
#[cfg(kani)]
pub(crate) fn live_string(handle: *const BufferHeader) -> bool {
    if handle.is_null() {
        return true;
    }
    if !kani::mem::can_dereference(handle) || !crate::kani_proofs::arc::live_or_empty(handle.cast())
    {
        return false;
    }
    // SAFETY: The complete header is readable. Compare the descriptor by
    // identity without dereferencing it or examining any payload bytes.
    unsafe {
        (*handle).len <= (*handle).cap && ptr::eq((*handle).header.desc_ptr(), &STRING_TYPE_DESC)
    }
}

/// Two operands that name one buffer need two claims, because the operation
/// consumes the first one.
#[cfg(kani)]
pub(crate) fn separate_claims(lhs: Handle, rhs: *const BufferHeader) -> bool {
    // SAFETY: The other preconditions establish that `lhs` is live.
    lhs.is_null() || !ptr::eq(lhs, rhs) || unsafe { (*lhs).header.strong_count(Relaxed) } > 1
}

/// Nothing else can read the buffer, so it may be written or moved.
#[cfg(kani)]
pub(crate) fn only_owner(handle: Handle) -> bool {
    // SAFETY: `live_string` checks that the header is readable.
    live_string(handle) && !handle.is_null() && unsafe { (*handle).is_uniquely_owned() }
}

const ALIGN: usize = align_of::<BufferHeader>();
const PREFIX: usize = size_of::<BufferHeader>();
// Layout requires the size *rounded up* to alignment to fit in isize.
pub(super) const LAST: usize = ((isize::MAX as usize) & !(ALIGN - 1)) - PREFIX - 1;

pub(crate) fn exact_layout(cap: usize, layout: Option<Layout>) -> bool {
    match layout {
        None => cap > LAST,
        Some(l) => cap <= LAST && l.size() == PREFIX + cap + 1 && l.align() == ALIGN,
    }
}

pub(super) fn check_layout(cap: usize) {
    let layout = string_buffer_layout(cap);
    assert!(
        exact_layout(cap, layout),
        "string layout must include exactly one terminator"
    );
    #[cfg(kani)]
    {
        kani::cover!(cap == 0 && layout.is_some(), "header and terminator");
        kani::cover!(cap == LAST && layout.is_some(), "last aligned allocation");
        kani::cover!(
            cap == LAST + 1 && layout.is_none(),
            "rounded size too large"
        );
        kani::cover!(
            cap == usize::MAX && layout.is_none(),
            "header addition overflow"
        );
    }
}

// Compare the actual range with Rust's checked indexing. Even an empty
// slice must borrow the requested position rather than a different string.
pub(crate) fn exact_slice(s: &str, start: usize, end: usize, part: Option<&str>) -> bool {
    match (s.get(start..end), part) {
        (Some(expected), Some(actual)) => ptr::eq(expected, actual),
        (None, None) => true,
        _ => false,
    }
}

pub(super) fn check_range(start: usize, end: usize) {
    let text = "aé";
    let part = validate_utf8_slice_range(text, start, end);
    assert!(
        exact_slice(text, start, end, part),
        "slice must borrow the exact UTF-8 range"
    );
    #[cfg(kani)]
    {
        kani::cover!(start == 1 && end == 3 && part.is_some(), "two-byte scalar");
        kani::cover!(start == 3 && end == 3 && part.is_some(), "empty tail");
        kani::cover!(start == 1 && end == 2 && part.is_none(), "split scalar");
        kani::cover!(start == 3 && end == 1 && part.is_none(), "reversed bounds");
        kani::cover!(
            end == usize::MAX && part.is_none(),
            "full-width invalid endpoint"
        );
    }
}

// SAFETY: The caller transfers one freshly owned string or the empty handle.
// Strings have no children, so direct storage release is enough.
pub(super) unsafe fn check_owned(handle: Handle, bytes: &[u8]) {
    // SAFETY: The caller gives us all of the live, initialized allocation.
    unsafe {
        assert!(
            handle.is_null() || [(*handle).len, (*handle).len | 7].contains(&(*handle).cap),
            "a copy has at most the rest of a word to spare"
        );
        check_text(handle, bytes);
        if !handle.is_null() {
            string_free_storage_only(handle.cast());
        }
    }
}

// SAFETY: The caller owns the only claim on this string, or passes null.
pub(super) unsafe fn check_text(handle: Handle, bytes: &[u8]) {
    // SAFETY: See above.
    unsafe {
        assert_eq!(handle.is_null(), bytes.is_empty());
        assert!(
            string_as_bytes(handle) == bytes,
            "owned string must preserve the exact bytes"
        );
        if !handle.is_null() {
            assert!(
                (*handle).header.strong_count(Relaxed) == 1,
                "a string result must have exactly one surviving claim"
            );
            assert!((*handle).len <= (*handle).cap, "the text fits");
            let end = rt_string_bytes_ptr(handle).add((*handle).len);
            assert!(end.read() == 0, "owned string needs a trailing NUL");
        }
    }
}

pub(super) fn check_raw(tail: u8, empty: bool, missing: bool) {
    let bytes = [0xc3, tail];
    let raw = if missing { ptr::null() } else { bytes.as_ptr() };
    let len = if empty { 0 } else { bytes.len() };
    let valid = empty || (!missing && (0x80..=0xbf).contains(&tail));
    let mut out = ptr::dangling_mut();
    // SAFETY: Input is absent or readable for len bytes. The exclusive
    // destination initially contains a marker and owns no allocation.
    unsafe {
        assert!(!rt_string_from_utf8(raw, len, ptr::null_mut()));
        let status = rt_string_from_utf8(raw, len, &mut out);
        assert!(
            status == valid,
            "raw UTF-8 status must distinguish empty from invalid"
        );
        assert!(
            out.is_null() == (empty || !valid),
            "raw UTF-8 must clear rejected output"
        );
        #[cfg(kani)]
        {
            kani::cover!(empty && missing && status, "null empty success");
            kani::cover!(!empty && missing && !status, "missing nonempty input");
            kani::cover!(!empty && !missing && !status, "malformed continuation");
            kani::cover!(!out.is_null() && tail == 0xa9, "two-byte scalar");
        }
        if !out.is_null() {
            check_owned(out, &bytes);
        }
    }
}

pub(super) fn check_array(tail: u8, empty: bool) {
    let raw = [b'x', tail];
    let owner = Bytes::new(raw);
    let input = if empty { ptr::null() } else { owner.handle() };
    let mut strict = ptr::dangling_mut();
    let valid = empty || tail < 128;
    // SAFETY: The local array keeps its two initialized bytes live.
    // The disjoint result slot contains a marker and owns no claim.
    unsafe {
        assert!(!rt_string_from_utf8_array(input, ptr::null_mut()));
        let status = rt_string_from_utf8_array(input, &mut strict);
        owner.check_owner();
        assert!(
            status == valid,
            "strict decoding must reject a malformed final byte"
        );
        assert!(
            strict.is_null() == (!valid || empty),
            "strict decoding must clear invalid output"
        );
        #[cfg(kani)]
        {
            kani::cover!(empty && status && strict.is_null(), "empty array");
            kani::cover!(!empty && status && tail == 0, "preserve embedded NUL");
            kani::cover!(!status && tail == 0xc3, "truncated sequence");
            kani::cover!(!status && tail == 0x80, "unexpected continuation");
        }
        if !strict.is_null() {
            check_owned(strict, &raw);
        }
    }
}

pub(super) fn check_growth(cap: usize, needed: usize) {
    let grown = grown_capacity(cap, needed);
    // The proof checks the contract of the function instead.
    #[cfg(not(kani))]
    assert!(grown >= needed, "the larger buffer holds the text");
    #[cfg(kani)]
    {
        kani::cover!(cap == 16 && needed == 17 && grown == 31, "half more");
        kani::cover!(cap == 4 && needed == 9 && grown == 15, "a long addition");
        kani::cover!(cap > usize::MAX / 2 && grown == usize::MAX, "saturate");
    }
}

/// Appends `more` to "éxy", which fills four of `cap` bytes. Tells whether
/// the text stayed in its allocation.
pub(super) fn check_append(cap: usize, more: &str, expected: &str, expected_cap: usize) -> bool {
    let start = string_from_str(if cap == 4 { "éxy" } else { "éxy???" });
    // SAFETY: The proof owns the only claim. The second text leaves its last
    // bytes spare, behind a new terminator. The result is freed once.
    unsafe {
        assert_eq!((*start).cap, cap);
        (*start).len = 4;
        rt_string_bytes_ptr(start).cast_mut().add(4).write(0);
        let joined = append_to_unique(start, more);
        assert!(
            (*joined).cap == expected_cap,
            "append must reserve the expected bytes"
        );
        check_text(joined, expected.as_bytes());
        string_free_storage_only(joined.cast());
        super::super::table::no_leak();
        // Only for comparison. Neither address is allocated any more.
        ptr::addr_eq(joined, start)
    }
}

/// Joins two operands of at most two bytes. `shared` gives the left one a
/// second owner, which must keep its text.
pub(super) fn check_concat(left: bool, right: bool, shared: bool) {
    let rhs = Sample::new(if right { "\0" } else { "" });
    let b = rhs.handle();
    let a = string_from_str(if left { "é" } else { "" });
    let shared = shared && left;
    // SAFETY: The operation consumes one claim on the left operand. Release
    // the result, and then the other claim if there is one.
    unsafe {
        if shared {
            (*a).header.count.store(2, Relaxed);
        }
        let result = rt_string_concat(a, b);
        match (left, right) {
            (true, true) => {
                assert!(result != a || !shared, "copy a string with another owner");
                check_text(result, "é\0".as_bytes());
                string_free_storage_only(result.cast());
            }
            (true, false) => {
                assert!(result == a, "an empty right operand changes nothing");
                let held = (*a).header.strong_count(Relaxed);
                assert!(held == if shared { 2 } else { 1 });
                (*a).header.count.store(1, Relaxed);
                if !shared {
                    check_owned(a, "é".as_bytes());
                }
            }
            (false, true) => {
                assert!(result == b, "an empty left operand gives the right one");
                assert!(
                    (*b).header.strong_count(Relaxed) == 2,
                    "concatenation must retain the surviving string"
                );
                crate::arc::header::rt_rc_dec_acyclic(b.cast());
            }
            (false, false) => assert!(result.is_null()),
        }
        if shared {
            check_owned(a, "é".as_bytes());
        }
        rhs.check_owner();
        super::super::table::no_leak();
    }
    #[cfg(kani)]
    {
        kani::cover!(left && right && shared, "copy both inputs");
        kani::cover!(left && right && !shared, "append to the left input");
        kani::cover!(left && !right, "keep left");
        kani::cover!(!left && right, "retain right");
        kani::cover!(!left && !right, "both empty");
    }
}

/// A text that the program holds until its end, on either side.
pub(super) fn check_literal(on_the_left: bool) {
    let literal = string_from_str("\0");
    // SAFETY: The literal lasts until its final release here. The operation
    // consumes the claim on the left operand, and nobody counts a literal.
    unsafe {
        (*literal).header.count.store(finch_abi::UNCOUNTED, Relaxed);
        if on_the_left {
            let more = string_from_str("é");
            let joined = rt_string_concat(literal, more);
            assert!(joined != literal, "nobody can append to a literal");
            check_text(joined, "\0é".as_bytes());
            string_free_storage_only(joined.cast());
            string_free_storage_only(more.cast());
        } else {
            let joined = rt_string_concat(core::ptr::null_mut(), literal);
            assert!(joined == literal, "read a literal without a copy");
        }
        assert!((*literal).header.is_uncounted(), "nobody counts a literal");
        assert!(string_as_str(literal) == "\0", "nobody changes a literal");
        string_free_storage_only(literal.cast());
        super::super::table::no_leak();
    }
    #[cfg(kani)]
    {
        kani::cover!(on_the_left, "copy a literal to append to it");
        kani::cover!(!on_the_left, "read a literal in place");
    }
}

/// A string joined with itself through a second claim.
pub(super) fn check_double() {
    let text = string_from_str("é");
    // SAFETY: The operation consumes one of two claims. The other one keeps
    // the borrowed operand alive until its final check.
    unsafe {
        (*text).header.count.store(2, Relaxed);
        let joined = rt_string_concat(text, text);
        assert!(joined != text, "copy a string with another owner");
        #[cfg(kani)]
        kani::cover!(
            rt_string_byte_len(joined) == 4,
            "both operands are one buffer"
        );
        check_owned(joined, "éé".as_bytes());
        check_owned(text, "é".as_bytes());
    }
    super::super::table::no_leak();
}

/// Joins a pinned string that has one claim. The pin forces a copy, as if
/// another task had released its claim right after the check for one.
pub(super) fn check_last_claim() {
    let rhs = Sample::new("\0");
    let text = string_from_str("é");
    // SAFETY: Nothing reads the pinned string after the join, which consumes
    // the only claim and frees it.
    unsafe {
        (*text).foreign_borrows.store(1, Relaxed);
        let joined = rt_string_concat(text, rhs.handle());
        #[cfg(kani)]
        kani::cover!(rt_string_byte_len(joined) == 3, "copy, then free the text");
        check_owned(joined, "é\0".as_bytes());
    }
    rhs.check_owner();
    super::super::table::no_leak();
}

pub(super) fn check_mapping(operation: u8) {
    let owner = Sample::new("aB ");
    // SAFETY: Each operation borrows the source until the owned output
    // is returned. Check one independent result on each execution.
    unsafe {
        let input = owner.handle();
        let result = match operation {
            0 => rt_string_lowercased(input),
            1 => rt_string_uppercased(input),
            _ => rt_string_trimmed(input),
        };
        owner.check_owner();
        let expected: &[u8] = match operation {
            0 => b"ab ",
            1 => b"AB ",
            _ => b"aB",
        };
        check_owned(result, expected);
    }
    #[cfg(kani)]
    {
        kani::cover!(operation == 0, "lowercase");
        kani::cover!(operation == 1, "uppercase");
        kani::cover!(operation == 2, "trim whitespace");
    }
}

pub(super) fn check_normalized(form: u8) {
    let owner = Sample::new("a\0");
    // SAFETY: The four valid forms all preserve these two ASCII bytes.
    // Embedded NUL is part of the payload, separate from the terminator.
    unsafe {
        let result = rt_string_normalize(owner.handle(), form);
        owner.check_owner();
        check_owned(result, b"a\0");
    }
    #[cfg(kani)]
    {
        kani::cover!(form == 0, "NFC");
        kani::cover!(form == 1, "NFD");
        kani::cover!(form == 2, "NFKC");
        kani::cover!(form == 3, "NFKD");
    }
}
