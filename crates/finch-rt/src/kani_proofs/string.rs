//! String ABI checks. Keep the input owner separate from the result. A
//! borrowed pointer returned as an owned value must fail even if its bytes
//! compare equal. Native smoke checks use the same production operations.

use crate::collections::array::{
    array_free_storage_only, array_meta_ptr, rt_array_data_ptr, rt_array_len,
};
use crate::collections::string::*;
mod fixtures;
#[cfg(all(test, not(kani)))]
mod tests;
use super::table::both_choices;
use core::ptr;
use core::sync::atomic::Ordering::Relaxed;
use fixtures::*;
#[cfg(kani)]
pub(crate) use fixtures::{exact_layout, exact_slice, live_string, only_owner, separate_claims};

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::string::string_buffer_layout)
)]
pub(super) fn proof_string_layout_contract() {
    #[cfg(kani)]
    check_layout(kani::any());
    #[cfg(not(kani))]
    for capacity in [0, 1, LAST, LAST + 1, usize::MAX] {
        check_layout(capacity);
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::string::validate_utf8_slice_range)
)]
pub(super) fn proof_string_slice_contract() {
    #[cfg(kani)]
    check_range(kani::any(), kani::any());
    #[cfg(not(kani))]
    for start in [0, 1, 2, 3, 4, usize::MAX] {
        for end in [0, 1, 2, 3, 4, usize::MAX] {
            check_range(start, end);
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_string_raw_input() {
    #[cfg(kani)]
    check_raw(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for tail in [0, 0x80, 0xa9, 0xbf, 0xc0, 0xff] {
        check_raw(tail, true, false);
        check_raw(tail, false, true);
        check_raw(tail, false, false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_array_decoding() {
    #[cfg(kani)]
    check_array(kani::any(), kani::any());
    #[cfg(not(kani))]
    for tail in [0, 0x7f, 0x80, 0xc3, 0xff] {
        check_array(tail, true);
        check_array(tail, false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::repair_utf8, fixtures::reject_valid_repair)
)]
pub(super) fn proof_string_lossy_decoding() {
    let input = Bytes::new([b'x', 0]);
    // SAFETY: The live two-byte array is valid UTF-8. Even when Rust
    // can borrow the text, Finch must publish an independently owned copy.
    unsafe {
        let result = rt_string_from_utf8_lossy_array(input.handle());
        input.check_owner();
        #[cfg(kani)]
        kani::cover!(
            rt_string_byte_len(result) == 2,
            "embedded NUL stays in the payload"
        );
        check_owned(result, b"x\0");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_concat_ownership() {
    #[cfg(kani)]
    check_concat(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for case in 0..8 {
        check_concat(case & 1 != 0, case & 2 != 0, case & 4 != 0);
    }
}

/// A text literal is read or copied, never counted or changed.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_concat_literal() {
    both_choices(check_literal);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_concat_alias() {
    check_double();
}

/// The last claim on the left string can go away while the text is joined,
/// so the copy has to come first.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        fixtures::dispose_string
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_concat_last_claim() {
    check_last_claim();
}

/// With enough spare bytes an append writes in place, up to the last one.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_string_append_in_place() {
    both_choices(|full| {
        let same = if full {
            check_append(7, "\0z\0", "éxy\0z\0", 7)
        } else {
            check_append(7, "z", "éxyz", 7)
        };
        assert!(same, "append in place while the text fits");
        #[cfg(kani)]
        {
            kani::cover!(full, "use every spare byte");
            kani::cover!(!full, "leave spare bytes");
        }
    });
}

/// Growth moves the text and frees the old bytes. It adds half the capacity,
/// or more if the new text needs it, and fills the last word. The buffer with
/// spare bytes finds a layout that was made from the length. These buffers are
/// copied. `proof_array_enlarge_large` covers the reallocation of a large one.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(11))]
pub(super) fn proof_string_append_growth() {
    both_choices(|long| {
        if long {
            check_append(4, "zzz", "éxyzzz", 7);
        } else {
            both_choices(|spare| {
                if spare {
                    check_append(7, "zzzz", "éxyzzzz", 15);
                } else {
                    check_append(4, "z", "éxyz", 7);
                }
                #[cfg(kani)]
                {
                    kani::cover!(spare, "grow with spare bytes");
                    kani::cover!(!spare, "grow by half");
                }
            });
        }
        #[cfg(kani)]
        kani::cover!(long, "grow to fit");
    });
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::collections::string::grown_capacity)
)]
pub(super) fn proof_string_growth_contract() {
    #[cfg(kani)]
    check_growth(kani::any(), kani::any());
    #[cfg(not(kani))]
    for (cap, needed) in [(4, 5), (4, 9), (usize::MAX - 1, usize::MAX)] {
        check_growth(cap, needed);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::string::first_unicode_cluster,
        fixtures::reject_unicode_step
    )
)]
pub(super) fn proof_string_cursor_step() {
    // SAFETY: A null handle is the empty string. The cursor owns no claim.
    let mut cursor = unsafe { StringGraphemeCursor::new(ptr::null_mut()) };
    assert!(
        cursor.next_cluster().is_none(),
        "an empty cursor is exhausted"
    );

    let owner = Sample::new("éx");
    let source = owner.handle();
    let mut offset = 2;
    let mut out = ptr::dangling_mut();
    // SAFETY: The input is live, both slots are disjoint, and offset
    // starts on the last scalar boundary after a two-byte scalar.
    unsafe {
        let found = rt_string_next_cluster(source, &mut offset, &mut out);
        assert!(
            found && offset == 3,
            "advance exactly past the final cluster"
        );
        #[cfg(kani)]
        kani::cover!(
            found && offset == 3 && !out.is_null(),
            "advance from a nonzero boundary"
        );
        check_owned(out, b"x");
    }
    both_choices(|inside| {
        let initial = if inside { 1 } else { offset };
        let mut pos = initial;
        let mut stale = ptr::dangling_mut();
        // SAFETY: Only the cursor offset is read on entry.
        let found = unsafe { rt_string_next_cluster(source, &mut pos, &mut stale) };
        assert!(
            !found && stale.is_null() && pos == initial,
            "exhaustion clears only the result"
        );
        #[cfg(kani)]
        {
            kani::cover!(!inside && !found && pos == 3, "exact end");
            kani::cover!(inside && !found && pos == 1, "inside a two-byte scalar");
        }
    });
    owner.check_owner();
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::string::unicode_cluster_count,
        fixtures::reject_unicode_count
    )
)]
pub(super) fn proof_string_crlf_counts() {
    let owner = Sample::new("\r\n");
    both_choices(|empty| {
        let source = if empty {
            ptr::null_mut()
        } else {
            owner.handle()
        };
        // SAFETY: Both calls borrow the same live sample or null.
        unsafe {
            let scalars = rt_string_scalar_count(source);
            let clusters = rt_string_cluster_count(source);
            assert!(
                scalars == if empty { 0 } else { 2 },
                "count CR and LF as separate scalars"
            );
            assert!(clusters == usize::from(!empty), "count CRLF as one cluster");
            #[cfg(kani)]
            {
                kani::cover!(scalars == 2 && clusters == 1, "two scalars in CRLF");
                kani::cover!(empty && clusters == 0, "empty count");
            }
            owner.check_owner();
        }
    });
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_string_search() {
    both_choices(|present| {
        let source = Sample::new("éxx");
        let pattern = Sample::new(if present { "x" } else { "y" });
        let (text, needle) = (source.handle(), pattern.handle());
        let mut offset = -1;
        // SAFETY: The two strings are live and the optional output is disjoint.
        unsafe {
            assert!(!rt_string_byte_offset_of(text, needle, ptr::null_mut()));
            let found = rt_string_byte_offset_of(text, needle, &mut offset);
            assert!(
                found == present && rt_string_contains(text, needle) == present,
                "search must distinguish matches from misses"
            );
            assert!(
                offset == if present { 2 } else { 0 },
                "search must publish the first UTF-8 byte offset or clear the slot"
            );
            #[cfg(kani)]
            {
                kani::cover!(found && offset == 2, "first of two matches");
                kani::cover!(!found && offset == 0, "overwrite a stale offset");
            }
            source.check_owner();
            pattern.check_owner();
        }
    });
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_case_and_trim() {
    #[cfg(kani)]
    check_mapping(kani::any::<u8>() % 3);
    #[cfg(not(kani))]
    for operation in 0..3 {
        check_mapping(operation);
    }
}

// The full normalized forms are compared on non-ASCII inputs natively.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_normalization() {
    #[cfg(kani)]
    check_normalized(kani::any::<u8>() & 3);
    #[cfg(not(kani))]
    for form in 0..4 {
        check_normalized(form);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_replacement() {
    // Finch preserves the input for an empty target. Rust's default
    // replace would insert the replacement at every scalar boundary.
    let text = Sample::new("é");
    let replacement = Sample::new("x");
    // SAFETY: Two live immutable operands and the null empty target.
    unsafe {
        let result = rt_string_replacing(text.handle(), ptr::null(), replacement.handle());
        text.check_owner();
        replacement.check_owner();
        #[cfg(kani)]
        kani::cover!(rt_string_byte_len(result) == 2, "ignore empty target");
        check_owned(result, "é".as_bytes());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_repeating() {
    let text = Sample::new("y");
    // SAFETY: The input stays live until the owned copy is returned.
    unsafe {
        let result = rt_string_repeating(text.handle(), 2);
        text.check_owner();
        #[cfg(kani)]
        kani::cover!(rt_string_byte_len(result) == 2, "repeat a byte twice");
        check_owned(result, b"yy");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_string_units() {
    both_choices(|empty| {
        let text = if empty { "" } else { "é" };
        let owner = Sample::new(text);
        // SAFETY: The live string is copied to an array of plain bytes.
        unsafe {
            let bytes = rt_string_utf8_to_array(owner.handle());
            owner.check_owner();
            assert!(
                rt_array_len(bytes) == text.len(),
                "UTF-8 array keeps the byte length"
            );
            if !empty {
                assert_eq!((*array_meta_ptr(bytes)).ops.elem_size, 1);
                let data = rt_array_data_ptr(bytes);
                assert!(
                    data.read() == 0xc3 && data.add(1).read() == 0xa9,
                    "UTF-8 units retain both bytes"
                );
            }
            #[cfg(kani)]
            {
                kani::cover!(empty && bytes.is_null(), "empty byte array");
                kani::cover!(!empty && rt_array_len(bytes) == 2, "two UTF-8 bytes");
            }
            array_free_storage_only(bytes.cast());
        }
    });
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_scalar_units() {
    let owner = Sample::new("é");
    // SAFETY: The initialized array must hold one plain Unicode scalar.
    unsafe {
        let scalars = rt_string_scalars_to_array(owner.handle());
        owner.check_owner();
        assert_eq!(rt_array_len(scalars), 1);
        assert_eq!((*array_meta_ptr(scalars)).ops.elem_size, 4);
        let value = rt_array_data_ptr(scalars).cast::<u32>().read();
        assert!(value == 0xe9, "scalar array uses the decoded code point");
        #[cfg(kani)]
        kani::cover!(value == 0xe9, "one scalar from two bytes");
        array_free_storage_only(scalars.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_parts() {
    let owner = Sample::new("a\n");
    // SAFETY: Read exactly one initialized, owned string slot. Consume
    // that claim before releasing the leaf array's storage.
    unsafe {
        let parts = rt_string_lines(owner.handle());
        owner.check_owner();
        assert!(
            rt_array_len(parts) == 1,
            "a final newline ends the first line"
        );
        assert_eq!((*array_meta_ptr(parts)).ops.elem_size, size_of::<Handle>());
        let first = rt_array_data_ptr(parts).cast::<Handle>().read();
        assert!(!first.is_null());
        assert!(
            (*first).header.strong_count(Relaxed) == 1,
            "the array must own exactly one string claim"
        );
        #[cfg(kani)]
        kani::cover!(!first.is_null(), "one owned line");
        check_owned(first, b"a");
        array_free_storage_only(parts.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_split() {
    let separator = Sample::new("|");
    // SAFETY: Splitting the empty sentinel still produces one empty
    // piece. There is no child claim to release for the null slot.
    unsafe {
        let parts = rt_string_split(ptr::null(), separator.handle());
        separator.check_owner();
        assert!(rt_array_len(parts) == 1, "empty split has one empty piece");
        assert_eq!((*array_meta_ptr(parts)).ops.elem_size, size_of::<Handle>());
        let part = rt_array_data_ptr(parts).cast::<Handle>().read();
        assert!(part.is_null(), "the empty piece needs no allocation");
        #[cfg(kani)]
        kani::cover!(!parts.is_null() && part.is_null(), "one empty piece");
        array_free_storage_only(parts.cast());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, fixtures::reject_final)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_string_join() {
    let parts = empty_parts();
    let separator = Sample::new("|");
    // SAFETY: The input has two initialized null string slots. Joining
    // them must still produce one independent copy of the separator.
    unsafe {
        let joined = rt_array_join_strings(parts.handle(), separator.handle());
        parts.check_owner();
        separator.check_owner();
        assert!(
            !joined.is_null(),
            "empty adjacent parts require their separator"
        );
        #[cfg(kani)]
        kani::cover!(!joined.is_null(), "join two empty pieces");
        assert_eq!(rt_string_byte_len(joined), 1);
        assert_eq!((*joined).header.strong_count(Relaxed), 1);
        let bytes = rt_string_bytes_ptr(joined);
        assert!(
            bytes.read() == b'|' && bytes.add(1).read() == 0,
            "join preserves the separator and terminates it"
        );
        string_free_storage_only(joined.cast());
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_string_layout_contract();
    proof_string_slice_contract();
    proof_string_raw_input();
    proof_string_array_decoding();
    proof_string_lossy_decoding();
    proof_string_concat_ownership();
    proof_string_concat_alias();
    proof_string_concat_literal();
    proof_string_concat_last_claim();
    proof_string_append_in_place();
    proof_string_append_growth();
    proof_string_growth_contract();
    proof_string_cursor_step();
    proof_string_crlf_counts();
    proof_string_search();
    proof_string_case_and_trim();
    proof_string_normalization();
    proof_string_replacement();
    proof_string_repeating();
    proof_string_units();
    proof_string_scalar_units();
    proof_string_parts();
    proof_string_split();
    proof_string_join();
}
