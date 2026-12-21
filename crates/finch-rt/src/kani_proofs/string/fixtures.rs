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

// SAFETY: The fixture transfers one freshly owned string or the empty
// sentinel. Strings have no children, so direct storage release is enough.
pub(super) unsafe fn check_owned(handle: Handle, bytes: &[u8]) {
    // SAFETY: The caller gives us all of the live, initialized allocation.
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
            assert_eq!((*handle).len, (*handle).cap);
            let end = rt_string_bytes_ptr(handle).add((*handle).len);
            assert!(end.read() == 0, "owned string needs a trailing NUL");
            string_free_storage_only(handle.cast());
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

pub(super) fn check_concat(left: bool, right: bool) {
    let lhs = Sample::new(if left { "é" } else { "" });
    let rhs = Sample::new(if right { "\0" } else { "" });
    let (a, b) = (lhs.handle(), rhs.handle());
    let expected = match (left, right) {
        (false, false) => "",
        (true, false) => "é",
        (false, true) => "\0",
        (true, true) => "é\0",
    };
    // SAFETY: Each sample remains live under its own claim. Release
    // only the separate claim returned by the operation.
    unsafe {
        let result = rt_string_concat(a, b);
        if left != right {
            assert!(
                result == if left { a } else { b },
                "empty concatenation must reuse its operand"
            );
            assert!(
                (*result).header.strong_count(Relaxed) == 2,
                "concatenation must retain the surviving string"
            );
        }
        #[cfg(kani)]
        {
            kani::cover!(
                left && right && result != a && result != b,
                "copy both inputs"
            );
            kani::cover!(left && !right && result == a, "retain left");
            kani::cover!(!left && right && result == b, "retain right");
            kani::cover!(!left && !right && result.is_null(), "both empty");
        }
        if left != right {
            assert_eq!(string_as_bytes(result), expected.as_bytes());
            crate::arc::header::rt_rc_dec_acyclic(result.cast());
        } else {
            check_owned(result, expected.as_bytes());
        }
        lhs.check_owner();
        rhs.check_owner();
    }
}

pub(super) fn both_choices(run: impl Fn(bool)) {
    #[cfg(kani)]
    run(kani::any());
    #[cfg(not(kani))]
    {
        run(false);
        run(true);
    }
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
