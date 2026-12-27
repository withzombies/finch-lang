//! Lookahead is relative to the byte position. It may inspect a UTF-8
//! continuation byte but must not wrap around to an earlier token.

//! The closing delimiter of a string is its quotes and then exactly the
//! hashes of its opening one. With fewer the quote is part of the text.

use super::strings::has_hashes;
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

// Check the whole suffix as a slice, independently of the lexer's
// byte-by-byte loop and saturating offset arithmetic.
pub(super) fn hashes_follow(cursor: &Cursor<'_>, offset: usize, count: usize) -> bool {
    count == 0
        || cursor
            .rest()
            .as_bytes()
            .get(offset..)
            .and_then(|rest| rest.get(..count))
            .is_some_and(|suffix| suffix.iter().all(|&byte| byte == b'#'))
}

#[cfg_attr(kani, kani::proof_for_contract(super::strings::has_hashes))]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(not(kani), test)]
fn proof_closing_hashes() {
    #[cfg(kani)]
    {
        // Exercise every truncation of both delimiter forms after a
        // multibyte character.
        let triple: bool = kani::any();
        let source = if !triple { "é\"##x\n" } else { "é\"\"\"##" };
        let end = 2 + usize::from(kani::any::<u8>() % 6);
        let mut cursor = Cursor::new(FileId::new(0), &source[..end]);
        cursor.bump();
        let quote = match kani::any::<u8>() {
            0 => 1,
            1 => 3,
            _ => usize::MAX,
        };
        let count: usize = kani::any();
        let closes = has_hashes(&cursor, quote, count);
        kani::cover!(
            triple && quote == 3 && count == 2 && closes,
            "two hashes after a triple quote"
        );
        kani::cover!(
            !triple && end == 4 && quote == 1 && count == 2 && !closes,
            "incomplete closing delimiter"
        );
        kani::cover!(count == 0 && closes, "ordinary string");
        kani::cover!(
            quote == usize::MAX && count > 0 && !closes,
            "overflow is not a hash"
        );
    }
    #[cfg(not(kani))]
    for source in ["", "\"", "\"#", "\"##x", "\"#é", "\"\"\"##"] {
        let cursor = Cursor::new(FileId::new(0), source);
        for quote in [1, 3, usize::MAX] {
            for count in [0, 1, 2, usize::MAX] {
                assert_eq!(
                    has_hashes(&cursor, quote, count),
                    hashes_follow(&cursor, quote, count)
                );
            }
        }
    }
}

/// Where the single-line string loop stops for each number of hashes. This
/// reads a whole literal, which allocates its text and tokens, so it runs as
/// a test and not under Kani.
#[cfg(test)]
#[test]
fn smoke_raw_body_boundary() {
    for (source, expected) in [
        ("\"é\"##x\n", "\"é\""),
        ("#\"é\"##x\n", "#\"é\"#"),
        ("##\"é\"##x\n", "##\"é\"##"),
        // An incomplete terminator leaves the quote in the text, and the
        // string ends before the newline.
        ("###\"é\"##x\n", "###\"é\"##x"),
    ] {
        let mut cursor = Cursor::new(FileId::new(0), source);
        let hashes = count_raw_string_hashes(&cursor);
        let mut bag = finch_diagnostics::DiagnosticBag::new();
        super::strings::lex_string(&mut cursor, hashes, false, false, &mut Vec::new(), &mut bag);
        assert_eq!(cursor.slice_from(0), expected);
        assert_eq!(bag.has_errors(), hashes == 3, "{source:?}");
    }
}
