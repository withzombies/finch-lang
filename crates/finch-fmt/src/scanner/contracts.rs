//! The quote predicate only looks at the required hashes. An incomplete
//! terminator leaves the quote inside the literal until the next newline.

use super::{Cursor, FileId, has_closing_hashes, skip_singleline_string_body};

// Check the whole suffix as a slice, independently of the scanner's
// byte-by-byte loop and saturating offset arithmetic.
pub(super) fn closing_suffix(cursor: &Cursor<'_>, quote_bytes: usize, count: usize) -> bool {
    count == 0
        || cursor
            .rest()
            .as_bytes()
            .get(quote_bytes..)
            .and_then(|rest| rest.get(..count))
            .is_some_and(|suffix| suffix.iter().all(|&byte| byte == b'#'))
}

#[cfg_attr(kani, kani::proof_for_contract(super::has_closing_hashes))]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(not(kani), test)]
fn proof_closing_hashes() {
    #[cfg(kani)]
    {
        // Exercise every truncation of both delimiter forms after a
        // multibyte character. The first fixture is also the caller's.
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
        let closes = has_closing_hashes(&cursor, quote, count);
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
                    has_closing_hashes(&cursor, quote, count),
                    closing_suffix(&cursor, quote, count)
                );
            }
        }
    }
}

// The body below contains no escape introducer. Entering the independent
// recursive interpolation parser must fail this proof.
#[cfg(kani)]
fn unexpected_interpolation(_: &mut Cursor<'_>) {
    panic!("plain text cannot enter interpolation");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(super::has_closing_hashes))]
#[cfg_attr(
    kani,
    kani::stub(super::skip_interpolation_body, unexpected_interpolation)
)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(not(kani), test)]
fn proof_raw_body_boundary() {
    #[cfg(kani)]
    let cases = [kani::any::<usize>()];
    #[cfg(not(kani))]
    let cases = [0, 1, 2, 3, usize::MAX];
    for count in cases {
        let mut cursor = Cursor::new(FileId::new(0), "é\"##x\n");
        skip_singleline_string_body(&mut cursor, count);
        let expected = match count {
            0 => 3,
            1 => 4,
            2 => 5,
            _ => 6,
        };
        assert!(
            cursor.pos() == expected,
            "stop after a complete terminator or before the newline"
        );
        #[cfg(kani)]
        {
            kani::cover!(cursor.pos() == 3, "ordinary quote consumed");
            kani::cover!(cursor.pos() == 5, "raw terminator consumed");
            kani::cover!(
                cursor.pos() == 6 && count == usize::MAX,
                "truncated string leaves newline unconsumed"
            );
        }
    }
}
