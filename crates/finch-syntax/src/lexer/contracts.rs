//! Lookahead is relative to the byte position. It may inspect a UTF-8
//! continuation byte but must not wrap around to an earlier token.

use super::{Cursor, FileId, count_raw_string_hashes};

pub(super) fn byte_matches(cursor: &Cursor<'_>, offset: usize, value: Option<u8>) -> bool {
    value == cursor.rest().as_bytes().get(offset).copied()
}

#[cfg_attr(kani, kani::proof_for_contract(super::cursor::Cursor::peek_byte_at))]
#[cfg_attr(kani, kani::unwind(7))]
#[cfg_attr(not(kani), test)]
fn proof_cursor_byte_offset() {
    #[cfg(kani)]
    {
        let bytes: [u8; 5] = kani::any();
        let len = usize::from(kani::any::<u8>() % 6);
        let Ok(source) = core::str::from_utf8(&bytes[..len]) else {
            return;
        };
        let mut cursor = Cursor::new(FileId::new(0), source);
        if kani::any() {
            cursor.bump();
        }
        let offset: usize = kani::any();
        let value = cursor.peek_byte_at(offset);
        kani::cover!(source.is_empty() && value.is_none(), "empty input");
        kani::cover!(
            cursor.pos() == 2 && offset == 0 && value == Some(b'#'),
            "start after a multibyte character"
        );
        kani::cover!(
            cursor.pos() == 0 && offset == 1 && value == Some(0xa9),
            "inspect a continuation byte"
        );
        kani::cover!(
            cursor.pos() > 0 && offset == usize::MAX && value.is_none(),
            "overflow cannot replay an earlier byte"
        );
    }
    #[cfg(not(kani))]
    for source in ["", "é#", "🦀a"] {
        let mut cursor = Cursor::new(FileId::new(0), source);
        loop {
            for offset in [0, 1, 2, 3, 4, usize::MAX] {
                assert!(byte_matches(&cursor, offset, cursor.peek_byte_at(offset)));
            }
            if cursor.bump().is_none() {
                break;
            }
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(super::cursor::Cursor::peek_byte_at))]
#[cfg_attr(kani, kani::unwind(7))]
#[cfg_attr(not(kani), test)]
fn proof_raw_string_opener() {
    #[cfg(kani)]
    let cases = [kani::any::<[u8; 3]>()];
    #[cfg(not(kani))]
    let cases = [*b"#\"x", *b"##\"", *b"###", *b"#x\"", *b"\"##"];
    for [a, b, c] in cases {
        let bytes = [0xc3, 0xa9, a, b, c];
        let Ok(source) = core::str::from_utf8(&bytes) else {
            continue;
        };
        let mut cursor = Cursor::new(FileId::new(0), source);
        assert_eq!(cursor.bump(), Some('é'));
        let count = count_raw_string_hashes(&cursor);
        let expected = match [a, b, c] {
            [b'#', b'"', _] => 1,
            [b'#', b'#', b'"'] => 2,
            _ => 0,
        };
        assert!(
            count == expected,
            "only consecutive hashes followed by a quote open a raw string"
        );
        #[cfg(kani)]
        {
            kani::cover!(count == 2, "two-hash opener");
            kani::cover!(count == 1 && c == b'#', "stop at the first quote");
            kani::cover!(
                count == 0 && a == b'#' && b == b'#' && c == b'#',
                "no quote before end of input"
            );
        }
    }
}
