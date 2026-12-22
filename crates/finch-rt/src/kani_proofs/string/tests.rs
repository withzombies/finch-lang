//! Larger Unicode and multi-allocation paths run natively and under Miri.
use super::*;

#[test]
fn string_abi_cases() {
    smoke();
}

// Exercise non-ASCII segmentation and final ARC destruction without
// replacing the destruction worklist in native and Miri runs.
#[test]
fn cursor_offsets_and_borrowed_join() {
    use crate::arc::header::rt_rc_dec;
    let source = string_from_str("e\u{301}🐦");
    let mut offset = 0;
    let mut part = ptr::dangling_mut();
    // SAFETY: The slots are disjoint. Each successful pull transfers one
    // claim. The array keeps its first member live while used as a separator.
    unsafe {
        assert!(!rt_string_next_cluster(
            source,
            &mut offset,
            ptr::null_mut()
        ));
        assert_eq!(offset, 0);
        assert!(!rt_string_next_cluster(source, ptr::null_mut(), &mut part));
        assert_eq!(part, ptr::dangling_mut());
        for (end, expected) in [(3, "e\u{301}"), (7, "🐦")] {
            assert!(rt_string_next_cluster(source, &mut offset, &mut part));
            assert_eq!(offset, end);
            assert_eq!(string_as_str(part), expected);
            rt_rc_dec(part.cast());
        }
        for bad in [2, 4, 7, usize::MAX] {
            offset = bad;
            part = ptr::dangling_mut();
            assert!(!rt_string_next_cluster(source, &mut offset, &mut part));
            assert!(part.is_null());
            assert_eq!(offset, bad);
        }
        let pieces = rt_string_split(source, ptr::null());
        rt_rc_dec(source.cast());
        assert_eq!(rt_array_len(pieces), 2);
        let first = rt_array_data_ptr(pieces).cast::<Handle>().read();
        let joined = rt_array_join_strings(pieces, first);
        assert_eq!((*first).header.strong_count(Relaxed), 1);
        rt_rc_dec(pieces.cast());
        assert_eq!(string_as_str(joined), "e\u{301}e\u{301}🐦");
        rt_rc_dec(joined.cast());
    }
}

#[test]
fn unicode_mappings_keep_expanded_results() {
    let owner = Sample::new("İß");
    let text = owner.handle();
    let whitespace = Sample::new("\u{2003}a");
    // SAFETY: The borrowed inputs live through each copy. These mappings
    // change the number of Unicode scalars and the number of bytes.
    unsafe {
        check_owned(rt_string_lowercased(text), "i\u{307}ß".as_bytes());
        check_owned(rt_string_uppercased(text), "İSS".as_bytes());
        check_owned(rt_string_trimmed(whitespace.handle()), b"a");
    }
    owner.check_owner();
    whitespace.check_owner();

    let mixed = Sample::new("Ae\u{301}");
    for (tag, expected) in [(0, "Aé"), (1, "Ae\u{301}"), (2, "Aé"), (3, "Ae\u{301}")] {
        // SAFETY: Valid forms, a live string, and separately owned copies.
        unsafe {
            check_owned(
                rt_string_normalize(mixed.handle(), tag),
                expected.as_bytes(),
            )
        };
    }
    mixed.check_owner();
}

#[test]
fn ascii_cluster_counts_match_unicode_segmentation() -> Result<(), core::str::Utf8Error> {
    use unicode_segmentation::UnicodeSegmentation;

    fn compare(text: &str) {
        let owner = Sample::new(text);
        // SAFETY: The borrowed sample remains live through counting.
        let count = unsafe { rt_string_cluster_count(owner.handle()) };
        assert_eq!(count, text.graphemes(true).count(), "{text:?}");
    }

    for left in 0..=127 {
        for right in 0..=127 {
            let bytes = [left, right];
            compare(core::str::from_utf8(&bytes)?);
        }
    }
    for text in [
        "", "\r", "\n", "\r\n\r\n", "\r\r\n", "\r\n\n", "a\r\nb", "a\u{301}", "\r\né",
    ] {
        compare(text);
    }
    Ok(())
}

#[test]
fn ascii_case_matches_unicode_mapping() -> Result<(), core::str::Utf8Error> {
    for byte in 0..=127 {
        let bytes = [byte, b'\0', b'A', b'z'];
        let text = core::str::from_utf8(&bytes)?;
        let owner = Sample::new(text);
        // SAFETY: A live input is borrowed for each independently owned result.
        unsafe {
            check_owned(
                rt_string_lowercased(owner.handle()),
                text.to_lowercase().as_bytes(),
            );
            check_owned(
                rt_string_uppercased(owner.handle()),
                text.to_uppercase().as_bytes(),
            );
            assert_eq!(string_as_bytes(owner.handle()), bytes);
        }
        owner.check_owner();
    }
    for len in [31, 32, 33] {
        for suffix in ["Z", "ß"] {
            let text = "a".repeat(len - suffix.len()) + suffix;
            let handle = string_from_str(&text);
            // SAFETY: Each output is consumed separately, then the input.
            unsafe {
                check_owned(rt_string_lowercased(handle), text.to_lowercase().as_bytes());
                check_owned(rt_string_uppercased(handle), text.to_uppercase().as_bytes());
                check_owned(handle, text.as_bytes());
            }
        }
    }
    Ok(())
}

#[test]
fn lossy_decoding_replaces_malformed_sequences() {
    let truncated = Bytes::new([0xc3]);
    let malformed = Bytes::new([0xc0, 0xaf]);
    let partial = Bytes::new([0xc3, 0xa9, 0xc3, b'x', 0xff, b'y']);
    let valid = Bytes::new([0xc3, 0xa9]);
    // SAFETY: The local arrays hold initialized bytes. Each nonempty
    // result is owned, including a valid prefix followed by several errors.
    unsafe {
        check_owned(
            rt_string_from_utf8_lossy_array(truncated.handle()),
            "\u{fffd}".as_bytes(),
        );
        check_owned(
            rt_string_from_utf8_lossy_array(malformed.handle()),
            "\u{fffd}\u{fffd}".as_bytes(),
        );
        check_owned(
            rt_string_from_utf8_lossy_array(partial.handle()),
            "é\u{fffd}x\u{fffd}y".as_bytes(),
        );
        check_owned(
            rt_string_from_utf8_lossy_array(valid.handle()),
            "é".as_bytes(),
        );
        check_owned(rt_string_from_utf8_lossy_array(ptr::null()), b"");
    }
    truncated.check_owner();
    malformed.check_owner();
    partial.check_owner();
    valid.check_owner();
}

#[test]
fn native_replacement() {
    both_choices(|empty| {
        let text = Sample::new("xx");
        let target = Sample::new(if empty { "" } else { "x" });
        let replacement = Sample::new("y");
        // SAFETY: The three inputs are immutable. Each result is owned.
        unsafe {
            let changed = rt_string_replacing(text.handle(), target.handle(), replacement.handle());
            let repeated = rt_string_repeating(replacement.handle(), if empty { -1 } else { 2 });
            target.check_owner();
            replacement.check_owner();
            text.check_owner();
            check_owned(changed, if empty { b"xx" } else { b"yy" });
            check_owned(repeated, if empty { b"" } else { b"yy" });
        }
    });
}

#[test]
fn native_units() {
    both_choices(|empty| {
        let text = if empty { "" } else { "é" };
        let owner = Sample::new(text);
        let input = owner.handle();
        // SAFETY: Both arrays hold initialized plain elements, with their
        // layout and length checked before reading either allocation.
        unsafe {
            let bytes = rt_string_utf8_to_array(input);
            let scalars = rt_string_scalars_to_array(input);
            owner.check_owner();
            assert_eq!(rt_array_len(bytes), text.len());
            assert_eq!(rt_array_len(scalars), usize::from(!empty));
            if !empty {
                assert_eq!((*array_meta_ptr(bytes)).ops.elem_size, 1);
                assert_eq!((*array_meta_ptr(scalars)).ops.elem_size, 4);
                let data = rt_array_data_ptr(bytes);
                assert!(
                    data.read() == 0xc3 && data.add(1).read() == 0xa9,
                    "UTF-8 units retain both bytes"
                );
                assert!(
                    rt_array_data_ptr(scalars).cast::<u32>().read() == 0xe9,
                    "scalar array uses the decoded code point"
                );
            }
            array_free_storage_only(bytes.cast());
            array_free_storage_only(scalars.cast());
        }
    });
}

#[test]
fn native_parts() {
    both_choices(|lines| {
        let text = if lines { "a\n\n" } else { "a|" };
        let owner = Sample::new(text);
        let input = owner.handle();
        let separator = Sample::new("|");
        let sep = separator.handle();
        // SAFETY: The source strings stay alive through the respective
        // borrows. Consume the two owned array slots before storage release.
        unsafe {
            let parts = if lines {
                rt_string_lines(input)
            } else {
                rt_string_split(input, sep)
            };
            owner.check_owner();
            assert!(rt_array_len(parts) == 2, "keep the empty second part");
            assert_eq!((*array_meta_ptr(parts)).ops.elem_size, size_of::<Handle>());
            let joined = rt_array_join_strings(parts, sep);
            separator.check_owner();
            let slots = rt_array_data_ptr(parts).cast::<Handle>();
            let first = slots.read();
            let second = slots.add(1).read();
            assert!(!first.is_null() && second.is_null(), "keep split order");
            assert!(
                (*first).header.strong_count(Relaxed) == 1,
                "the array must own exactly one string claim"
            );
            check_owned(first, b"a");
            array_free_storage_only(parts.cast());
            check_owned(joined, b"a|");
        }
    });
}
