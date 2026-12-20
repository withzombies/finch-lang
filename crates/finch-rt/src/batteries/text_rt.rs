//! Conversion at the boundary between Finch strings and external encodings.
//! A successful incremental decode reports the number of bytes consumed. A
//! failure returns only its position, length and reason, never partial text.

use super::input::buffer_export;
use super::wire::alloc_u8_array;
use crate::collections::array::{
    ARRAY_ACYCLIC_TYPE_ID, array_elem_ops_copy, array_elem_ptr, array_meta_ptr, rt_array_new,
};
use crate::collections::string::string_from_str;
use finch_abi::{BufferHeader, ObjHeader};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

type Handle = *mut ObjHeader;
type Text<'a> = Result<&'a str, core::str::Utf8Error>;

/// # Safety
/// A non-null slot must contain a live immutable array of initialized,
/// unpadded unsigned integers of the indicated width for the whole borrow.
// SAFETY: The typed call adapter validates the exact array element layout.
// KANI: proof_unicode_units_adapter
pub(crate) unsafe fn word_bytes(slot: &*const ObjHeader, width: usize) -> &[u8] {
    let buffer = (*slot).cast::<BufferHeader>();
    if buffer.is_null() || !matches!(width, 2 | 4) {
        return &[];
    }
    // SAFETY: The caller keeps this header and its backing allocation live.
    // KANI: proof_unicode_units_adapter
    let (id, len) = unsafe { ((*buffer).header.desc().type_id, (*buffer).len) };
    if id != ARRAY_ACYCLIC_TYPE_ID || len == 0 {
        return &[];
    }
    // SAFETY: ArrayMeta follows the header of every array allocation.
    // KANI: proof_unicode_units_adapter
    let meta = unsafe { *array_meta_ptr(buffer.cast_mut()) };
    let Some(bytes) = len.checked_mul(width) else {
        return &[];
    };
    if meta.ops.elem_size != width || bytes > isize::MAX as usize {
        return &[];
    }
    // SAFETY: The initialized prefix consists of len adjacent, unpadded
    // integers. Its byte view is immutable and bounded by the argument slot.
    // KANI: proof_unicode_units_adapter
    unsafe { core::slice::from_raw_parts(array_elem_ptr(buffer.cast_mut(), &meta, 0), bytes) }
}

/// # Safety
/// `buffer` must be a fresh UInt16 array with space for all the supplied
/// units. The source slice cannot alias that allocation.
// SAFETY: Called only with storage allocated for exactly this many UInt16s.
// KANI: proof_unicode_units_adapter
pub(crate) unsafe fn initialize_utf16(buffer: *mut BufferHeader, units: &[u16]) {
    if units.is_empty() {
        return;
    }
    // SAFETY: The array is new, correctly aligned and large enough for this
    // copy. Publish its length only after the initialization completes.
    // KANI: proof_unicode_units_adapter
    unsafe {
        let meta = *array_meta_ptr(buffer);
        let dst = array_elem_ptr(buffer, &meta, 0).cast::<u16>();
        core::ptr::copy_nonoverlapping(units.as_ptr(), dst, units.len());
        (*buffer).len = units.len();
    }
}

fn utf16_array(text: Text<'_>) -> Handle {
    let units: Vec<u16> = text.unwrap_or_default().encode_utf16().collect();
    if units.is_empty() {
        return core::ptr::null_mut();
    }
    let ops = array_elem_ops_copy::<u16>();
    // SAFETY: The runtime copies a valid UInt16 layout from this stack slot.
    // KANI: proof_unicode_units_adapter
    let buffer = unsafe { rt_array_new(units.len(), &ops) };
    if !buffer.is_null() {
        // SAFETY: The production allocator returned a fresh UInt16 buffer.
        // KANI: proof_unicode_units_adapter
        unsafe { initialize_utf16(buffer, &units) };
    }
    buffer.cast()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Encoding {
    Utf8,
    Ascii,
    Utf16(bool),
    Utf32(bool),
}

impl Encoding {
    const fn from_tag(code: i64) -> Self {
        match code {
            1 => Self::Ascii,
            2 => Self::Utf16(true),
            3 => Self::Utf16(false),
            4 => Self::Utf32(true),
            5 => Self::Utf32(false),
            _ => Self::Utf8,
        }
    }
}

#[repr(i64)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reason {
    BadLead = 1,
    BadContinuation,
    Overlong,
    Surrogate,
    OutOfRange,
    Incomplete,
    UnpairedHigh,
    UnpairedLow,
    NonAscii,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Failure {
    reason: Reason,
    offset: usize,
    length: usize,
}

type Decoded<'a> = Result<(Cow<'a, str>, usize), Failure>;

fn utf8_reason(sequence: &[u8]) -> Reason {
    match sequence {
        [0xc0..=0xc1, ..] | [0xe0, 0x80..=0x9f, ..] | [0xf0, 0x80..=0x8f, ..] => Reason::Overlong,
        [0xed, 0xa0..=0xbf, ..] => Reason::Surrogate,
        [0xf4, 0x90..=0xbf, ..] | [0xf5..=0xf7, ..] => Reason::OutOfRange,
        [0xc2..=0xf4, ..] => Reason::BadContinuation,
        _ => Reason::BadLead,
    }
}

/// Share core's validator with String.fromUtf8. The valid fast path borrows
/// the input until its one copy into the resulting Finch string.
fn decode_utf8(raw: &[u8], replace: bool, finish: bool) -> Decoded<'_> {
    let mut output = String::new();
    let mut offset = 0;
    while let Some(rest) = raw.get(offset..) {
        let error = match core::str::from_utf8(rest) {
            Ok(valid) if offset == 0 => return Ok((Cow::Borrowed(valid), raw.len())),
            Ok(valid) => {
                output.push_str(valid);
                offset = raw.len();
                break;
            }
            Err(error) => error,
        };
        let valid_len = error.valid_up_to();
        let bad = &rest[valid_len..];
        let length = error.error_len().unwrap_or(bad.len());
        let pending = error.error_len().is_none() && !finish;
        if !replace && !pending {
            return Err(Failure {
                reason: if error.error_len().is_none() {
                    Reason::Incomplete
                } else {
                    utf8_reason(bad)
                },
                offset: offset + valid_len,
                length,
            });
        }
        let prefix = core::str::from_utf8(&rest[..valid_len]).unwrap_or_default();
        offset += valid_len;
        if pending && output.is_empty() {
            return Ok((Cow::Borrowed(prefix), offset));
        }
        output.push_str(prefix);
        if pending {
            break;
        }
        // error_len covers exactly the malformed maximal subpart.
        output.push(char::REPLACEMENT_CHARACTER);
        offset += length;
    }
    Ok((Cow::Owned(output), offset))
}

fn read16(raw: &[u8], little: bool) -> Option<u16> {
    let [a, b, ..] = raw else { return None };
    Some(if little {
        u16::from_le_bytes([*a, *b])
    } else {
        u16::from_be_bytes([*a, *b])
    })
}

/// Returns one scalar and its byte length, or an error and the number of
/// bytes to consume in replacement mode. Zero consumption means more input.
fn next_unit(
    raw: &[u8],
    encoding: Encoding,
    finish: bool,
) -> Result<(char, usize), (Reason, usize)> {
    let partial = (Reason::Incomplete, if finish { raw.len() } else { 0 });
    match encoding {
        Encoding::Ascii => match raw.first() {
            Some(&value) if value.is_ascii() => Ok((char::from(value), 1)),
            Some(_) => Err((Reason::NonAscii, 1)),
            None => Err(partial),
        },
        Encoding::Utf16(little) => {
            let high = read16(raw, little).ok_or(partial)?;
            if let Some(ch) = char::from_u32(u32::from(high)) {
                return Ok((ch, 2));
            }
            if high >= 0xdc00 {
                return Err((Reason::UnpairedLow, 2));
            }
            let Some(low) = read16(&raw[2..], little) else {
                return Err((Reason::UnpairedHigh, if finish { 2 } else { 0 }));
            };
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err((Reason::UnpairedHigh, 2));
            }
            let value = 0x10000 + (u32::from(high - 0xd800) << 10) + u32::from(low - 0xdc00);
            char::from_u32(value)
                .map(|ch| (ch, 4))
                .ok_or((Reason::OutOfRange, 4))
        }
        Encoding::Utf32(little) => {
            let [a, b, c, d, ..] = raw else {
                return Err(partial);
            };
            let bytes = [*a, *b, *c, *d];
            let value = if little {
                u32::from_le_bytes(bytes)
            } else {
                u32::from_be_bytes(bytes)
            };
            let reason = if value > 0x10ffff {
                Reason::OutOfRange
            } else {
                Reason::Surrogate
            };
            char::from_u32(value).map(|ch| (ch, 4)).ok_or((reason, 4))
        }
        Encoding::Utf8 => Err(partial), // Handled as a validated run in decode_utf8.
    }
}

fn decode(raw: &[u8], encoding: Encoding, replace: bool, finish: bool) -> Decoded<'_> {
    if encoding == Encoding::Utf8 {
        return decode_utf8(raw, replace, finish);
    }
    let mut offset = 0;
    let mut output = String::new();
    while offset < raw.len() {
        let (ch, length) = match next_unit(&raw[offset..], encoding, finish) {
            Ok(value) => value,
            Err((_, 0)) => break,
            Err((_, len)) if replace => (char::REPLACEMENT_CHARACTER, len),
            Err((reason, length)) => {
                return Err(Failure {
                    reason,
                    offset,
                    length,
                });
            }
        };
        output.push(ch);
        offset += length;
    }
    Ok((Cow::Owned(output), offset))
}

fn encode(text: &str, encoding: Encoding) -> Result<Cow<'_, [u8]>, Failure> {
    match encoding {
        Encoding::Utf8 => Ok(Cow::Borrowed(text.as_bytes())),
        Encoding::Ascii => {
            if let Some((offset, ch)) = text.char_indices().find(|(_, c)| !c.is_ascii()) {
                Err(Failure {
                    reason: Reason::NonAscii,
                    offset,
                    length: ch.len_utf8(),
                })
            } else {
                Ok(Cow::Borrowed(text.as_bytes()))
            }
        }
        Encoding::Utf16(little) => Ok(Cow::Owned(
            text.encode_utf16()
                .flat_map(|unit| {
                    if little {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect(),
        )),
        Encoding::Utf32(little) => Ok(Cow::Owned(
            text.chars()
                .map(u32::from)
                .flat_map(|unit| {
                    if little {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect(),
        )),
    }
}

fn publish(
    result: Decoded<'_>,
    width: usize,
    text: &mut Handle,
    reason: &mut i64,
    offset: &mut i64,
    length: &mut i64,
) {
    match result {
        Ok((value, consumed)) => {
            *text = string_from_str(&value).cast();
            *offset = (consumed / width) as i64;
        }
        Err(failure) => {
            *reason = failure.reason as i64;
            *offset = (failure.offset / width) as i64;
            *length = (failure.length / width) as i64;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_bytes(
    raw: &[u8],
    encoding: i64,
    replace: u8,
    finish: u8,
    text: &mut Handle,
    reason: &mut i64,
    offset: &mut i64,
    length: &mut i64,
) {
    publish(
        decode(raw, Encoding::from_tag(encoding), replace != 0, finish != 0),
        1,
        text,
        reason,
        offset,
        length,
    );
}

fn decode16(raw: &[u8], text: &mut Handle, reason: &mut i64, offset: &mut i64, length: &mut i64) {
    publish(
        decode(
            raw,
            Encoding::Utf16(cfg!(target_endian = "little")),
            false,
            true,
        ),
        2,
        text,
        reason,
        offset,
        length,
    );
}

fn decode32(raw: &[u8], text: &mut Handle, reason: &mut i64, offset: &mut i64, length: &mut i64) {
    publish(
        decode(
            raw,
            Encoding::Utf32(cfg!(target_endian = "little")),
            false,
            true,
        ),
        4,
        text,
        reason,
        offset,
        length,
    );
}

fn from_scalars(raw: &[u8]) -> Handle {
    let mut text = String::new();
    for code in raw.chunks_exact(4) {
        let [a, b, c, d] = code else { continue };
        if let Some(ch) = char::from_u32(u32::from_ne_bytes([*a, *b, *c, *d])) {
            text.push(ch);
        }
    }
    string_from_str(&text).cast()
}

fn encode_bytes(
    text: Text<'_>,
    encoding: i64,
    data: &mut Handle,
    offset: &mut i64,
    length: &mut i64,
) {
    match encode(text.unwrap_or_default(), Encoding::from_tag(encoding)) {
        Ok(bytes) => *data = alloc_u8_array(&bytes),
        Err(failure) => {
            *offset = failure.offset as i64;
            *length = failure.length as i64;
        }
    }
}

fn utf16_count(text: Text<'_>) -> i64 {
    text.unwrap_or_default().encode_utf16().count() as i64
}

fn valid_utf8(text: Text<'_>) -> u8 {
    u8::from(text.is_ok())
}

pub(crate) fn valid_scalar(value: i64) -> u8 {
    u8::from(u32::try_from(value).ok().and_then(char::from_u32).is_some())
}

/// Search only the checked half-open interval. A negative result denotes a
/// miss or invalid bounds. A Finch string always fits a signed target word.
fn find_offset(text: Text<'_>, needle: Text<'_>, lower: i64, upper: i64, reverse: u8) -> i64 {
    let (Ok(text), Ok(needle), Ok(start), Ok(end)) =
        (text, needle, usize::try_from(lower), usize::try_from(upper))
    else {
        return -1;
    };
    let Some(window) = text.get(start..end) else {
        return -1;
    };
    let index = if reverse == 0 {
        window.find(needle)
    } else {
        window.rfind(needle)
    };
    index.map_or(-1, |i| (start + i) as i64)
}

fn count_occurrences(text: Text<'_>, needle: Text<'_>) -> i64 {
    match (text, needle) {
        (Ok(text), Ok(needle)) if !needle.is_empty() => text.matches(needle).count() as i64,
        _ => 0,
    }
}

/// The caller starts at the end and subtracts the returned byte count, so
/// each prefix ends exactly on an original extended grapheme boundary.
fn previous_cluster(text: Text<'_>, end: i64) -> Handle {
    text.ok()
        .and_then(|t| t.get(..usize::try_from(end).ok()?))
        .and_then(|prefix| prefix.graphemes(true).next_back())
        .map_or(core::ptr::null_mut(), |cluster| {
            string_from_str(cluster).cast()
        })
}

// Keep lexical policy (e.g. TOML underscores, RESP infinities) in Finch.
// Rust's decimal conversion rounds the entire mantissa to binary64 once.
fn parse_float64(text: Text<'_>, result: &mut f64) -> u8 {
    let value = text
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite());
    *result = value.unwrap_or_default();
    u8::from(value.is_some())
}

buffer_export! {
    fn rt_text_parse_float64(text: text) out(value: f64) -> u8 => parse_float64, 0;
}
buffer_export! {
    fn rt_text_find(text: text, needle: text, lower: i64, upper: i64, reverse: u8) -> i64 => find_offset;
}
buffer_export! {
    fn rt_text_count_occurrences(text: text, needle: text) -> i64 => count_occurrences;
}
buffer_export! {
    fn rt_text_previous_cluster(text: text, end: i64) -> Handle => previous_cluster;
}

buffer_export! {
    fn rt_text_decode(raw: bytes, code: i64, replace: u8, finish: u8)
        out(text: Handle, reason: i64, offset: i64, length: i64) -> () => decode_bytes, Default::default();
}
buffer_export! {
    fn rt_text_decode_utf16(raw: units16)
        out(text: Handle, reason: i64, offset: i64, length: i64) -> () => decode16, Default::default();
}
buffer_export! {
    fn rt_text_decode_utf32(raw: units32)
        out(text: Handle, reason: i64, offset: i64, length: i64) -> () => decode32, Default::default();
}
buffer_export! {
    fn rt_text_encode(text: text, code: i64)
        out(data: Handle, offset: i64, length: i64) -> () => encode_bytes, Default::default();
}
buffer_export! { fn rt_text_utf16_count(text: text) -> i64 => utf16_count; }
buffer_export! { fn rt_text_utf16_units(text: text) -> Handle => utf16_array; }
buffer_export! { fn rt_text_from_scalars(raw: units32) -> Handle => from_scalars; }
buffer_export! { fn rt_text_valid_utf8(text: text) -> u8 => valid_utf8; }
buffer_export! { fn rt_text_valid_scalar(value: i64) -> u8 => valid_scalar; }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_dec;
    use crate::batteries_sys::wire_sys::read_string_handle;

    #[test]
    fn bounded_search_agrees_with_every_scalar_boundary() {
        for text in ["", "aaa", "\0a\0a", "e\u{301}😃a", "🐦/🐦/", "éé"] {
            for needle in ["", "a", "aa", "aaa", "\0", "é", "\u{301}", "🐦", "/", "😃a"] {
                for start in -1..=text.len() as i64 + 1 {
                    for end in -1..=text.len() as i64 + 1 {
                        let expected: Vec<_> = (start..=end)
                            .filter(|&i| {
                                text.get(start as usize..end as usize).is_some()
                                    && text
                                        .get(i as usize..end as usize)
                                        .is_some_and(|tail| tail.starts_with(needle))
                            })
                            .collect();
                        for (reverse, expected) in [(0, expected.first()), (1, expected.last())] {
                            assert_eq!(
                                find_offset(Ok(text), Ok(needle), start, end, reverse),
                                expected.copied().unwrap_or(-1),
                                "{text:?} {needle:?} {start}..{end} reverse={reverse}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn stream(encoding: Encoding, chunks: &[&[u8]], replace: bool) -> Result<String, Failure> {
        let mut pending = Vec::new();
        let mut result = String::new();
        let mut offset = 0;
        for chunk in chunks.iter().map(Some).chain([None]) {
            if let Some(bytes) = chunk {
                pending.extend_from_slice(bytes);
            }
            match decode(&pending, encoding, replace, chunk.is_none()) {
                Ok((text, used)) => {
                    result.push_str(&text);
                    offset += used;
                    pending.drain(..used);
                    assert!(pending.len() <= 3);
                }
                Err(mut error) => {
                    error.offset += offset;
                    return Err(error);
                }
            }
        }
        assert!(pending.is_empty());
        Ok(result)
    }

    #[test]
    fn every_partition_keeps_maximal_subparts_and_reports_the_first_fault() {
        use Encoding::*;
        use Reason::*;
        for (encoding, input, expected, reason, offset, length) in [
            (Ascii, &[0, 127, 128, 65][..], "\0\u{7f}�A", NonAscii, 2, 1),
            (Utf8, &[65, 255, 66], "A�B", BadLead, 1, 1),
            (Utf8, &[0xe2, 0x82], "�", Incomplete, 0, 2),
            (Utf8, &[0xe2, 0x28, 0xa1], "�(�", BadContinuation, 0, 1),
            (Utf8, &[0xc0, 0xaf], "��", Overlong, 0, 1),
            (Utf8, &[0xed, 0xa0, 0x80], "���", Surrogate, 0, 1),
            (Utf8, &[0xf4, 0x90, 0x80, 0x80], "����", OutOfRange, 0, 1),
            (Utf16(true), &[0x3d, 0xd8, 65, 0], "�A", UnpairedHigh, 0, 2),
            (Utf16(false), &[0, 65, 0xdc, 0], "A�", UnpairedLow, 2, 2),
            (Utf16(false), &[0xd8, 0x3d, 0x41], "��", UnpairedHigh, 0, 2),
            (Utf16(true), &[65, 0, 66], "A�", Incomplete, 2, 1),
            (Utf32(true), &[0, 0, 17, 0], "�", OutOfRange, 0, 4),
            (Utf32(false), &[0, 0, 0xd8, 0], "�", Surrogate, 0, 4),
            (Utf32(false), &[0, 0, 0], "�", Incomplete, 0, 3),
        ] {
            for split in 0..=input.len() {
                let chunks = [&input[..split], &[], &input[split..]];
                assert_eq!(
                    stream(encoding, &chunks, false),
                    Err(Failure {
                        reason,
                        offset,
                        length
                    })
                );
                assert_eq!(stream(encoding, &chunks, true).as_deref(), Ok(expected));
            }
            let single: Vec<_> = input.chunks(1).collect();
            assert_eq!(stream(encoding, &single, true).as_deref(), Ok(expected));
        }
        for encoding in [Utf8, Utf16(true), Utf16(false), Utf32(true), Utf32(false)] {
            let original = "\u{feff}é\0e\u{301}🐦\u{10ffff}";
            let Ok(bytes) = encode(original, encoding) else {
                panic!("valid text")
            };
            for split in 0..=bytes.len() {
                for replace in [false, true] {
                    assert_eq!(
                        stream(encoding, &[&bytes[..split], &[], &bytes[split..]], replace)
                            .as_deref(),
                        Ok(original)
                    );
                }
            }
            let single: Vec<_> = bytes.chunks(1).collect();
            assert_eq!(stream(encoding, &single, false).as_deref(), Ok(original));
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn every_legal_scalar_round_trips_in_every_unicode_encoding() {
        use Encoding::*;
        let text: String = (0..=0x10ffff).filter_map(char::from_u32).collect();
        for encoding in [Utf8, Utf16(true), Utf16(false), Utf32(true), Utf32(false)] {
            let Ok(bytes) = encode(&text, encoding) else {
                panic!("all valid")
            };
            let Ok((output, consumed)) = decode(&bytes, encoding, false, true) else {
                panic!("all valid")
            };
            assert_eq!(consumed, bytes.len());
            assert_eq!(output, text);
            let chunks: Vec<_> = bytes.chunks(8191).collect();
            let streamed = stream(encoding, &chunks, false);
            assert!(streamed.is_ok_and(|result| result == text));
        }
    }

    #[test]
    fn miri_word_adapters_preserve_units_and_balance_owned_results() {
        let text = string_from_str("a🐦").cast::<ObjHeader>();
        let mut decoded = core::ptr::null_mut();
        let (mut error, mut offset, mut length) = (-1, -1, -1);
        // SAFETY: Each slot is distinct and each backing buffer stays alive
        // until the last borrowed view has been consumed. Release each once.
        // KANI: proof_unicode_units_adapter
        unsafe {
            let array = rt_text_utf16_units(text);
            assert_eq!(rt_text_utf16_count(text), 3);
            rt_text_decode_utf16(array, &mut decoded, &mut error, &mut offset, &mut length);
            assert_eq!((error, offset, length), (0, 3, 0));
            assert_eq!(read_string_handle(decoded).as_deref(), Ok("a🐦"));
            rt_rc_dec(decoded);
            rt_rc_dec(array);
            let scalars = crate::collections::string::rt_string_scalars_to_array(text.cast())
                .cast::<ObjHeader>();
            let reconstructed = rt_text_from_scalars(scalars);
            assert_eq!(read_string_handle(reconstructed).as_deref(), Ok("a🐦"));
            rt_text_decode_utf32(scalars, &mut decoded, &mut error, &mut offset, &mut length);
            assert_eq!((error, offset, length), (0, 2, 0));
            rt_rc_dec(decoded);
            rt_rc_dec(reconstructed);
            rt_rc_dec(scalars);
            rt_rc_dec(text);
        }
    }
}
