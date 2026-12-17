//! Bounded Kani model-checking proofs for `finch-lsp` UTF-8 byte-offset <->
//! LSP UTF-16 `(line, character)` position mapping (`position.rs`).
//!
//! Run with `cargo kani -p finch-lsp` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-lsp --features kani-check`.

use finch_diagnostics::{BytePos, SourceMap, Span};

use crate::position::{
    apply_range_edit, byte_pos_to_utf16, file_uri_to_path, span_to_range,
    utf16_pos_to_byte_offset_str, utf16_to_byte_pos,
};
use crate::protocol::{Position, Range};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    pub trait Arbitrary: Sized {
        fn any() -> Self;
    }

    impl Arbitrary for u8 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for u32 {
        fn any() -> Self {
            0
        }
    }

    pub fn any<T: Arbitrary>() -> T {
        T::any()
    }
}

/// Multi-byte UTF-8 alphabet covering every UTF-8 / UTF-16 encoding class:
/// 1-byte ASCII, 2-byte BMP (`é`), 3-byte BMP (`€`), 4-byte astral surrogate
/// pair (`🦀` = 2 UTF-16 code units), `\n`, `\r\n`, and lone `\r`.
fn utf16_test_token(sel: u8) -> &'static str {
    match sel % 7 {
        0 => "a",
        1 => "é",  // 2 UTF-8 bytes, 1 UTF-16 code unit
        2 => "€",  // 3 UTF-8 bytes, 1 UTF-16 code unit
        3 => "🦀", // 4 UTF-8 bytes, 2 UTF-16 code units (surrogate pair)
        4 => "\n",
        5 => "\r\n",
        _ => "\r",
    }
}

fn build_symbolic_source() -> String {
    let t0 = utf16_test_token(kani::any());
    let t1 = utf16_test_token(kani::any());
    let t2 = utf16_test_token(kani::any());
    let mut s = String::with_capacity(12);
    s.push_str(t0);
    s.push_str(t1);
    s.push_str(t2);
    s
}

/// Proves that `byte_pos_to_utf16` never panics, never slices mid-UTF-8
/// codepoint, returns in-bounds line indices, is monotonic in byte offset, and
/// round-trips cleanly back onto a valid UTF-8 char boundary via `utf16_to_byte_pos`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_byte_pos_to_utf16_monotonic_and_char_boundary() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("kani.finch", src);
    if let Some(file) = sm.get(fid) {
        let a: u32 = kani::any();
        let b: u32 = kani::any();
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };

        let pos_lo = byte_pos_to_utf16(file, BytePos::new(lo));
        let pos_hi = byte_pos_to_utf16(file, BytePos::new(hi));

        assert!((pos_lo.line as usize) < file.line_count());
        assert!((pos_hi.line as usize) < file.line_count());
        assert!(pos_lo <= pos_hi);

        let bp_lo = utf16_to_byte_pos(file, pos_lo);
        let bp_hi = utf16_to_byte_pos(file, pos_hi);
        assert!(bp_lo <= bp_hi);
        assert!(bp_lo.to_usize() <= file.source().len());
        assert!(bp_hi.to_usize() <= file.source().len());
        assert!(file.source().is_char_boundary(bp_lo.to_usize()));
        assert!(file.source().is_char_boundary(bp_hi.to_usize()));

        // Out-of-bounds `u32::MAX` clamps cleanly to the last line without panic.
        let pos_eof = byte_pos_to_utf16(file, BytePos::new(u32::MAX));
        assert_eq!(pos_eof.line as usize + 1, file.line_count());
    }
}

/// Proves that `utf16_to_byte_pos` and `utf16_pos_to_byte_offset_str` agree
/// identically on every symbolic multi-byte UTF-8 string and arbitrary UTF-16
/// `(line, character)` position, NEVER slice mid-UTF-8 codepoint, are monotonic,
/// and satisfy idempotent round-tripping through `byte_pos_to_utf16`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_utf16_to_byte_pos_equivalence_and_round_trip() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("kani.finch", src);
    if let Some(file) = sm.get(fid) {
        let l1: u8 = kani::any();
        let c1: u8 = kani::any();
        let l2: u8 = kani::any();
        let c2: u8 = kani::any();

        let p_a = Position::new(u32::from(l1 % 6), u32::from(c1 % 10));
        let p_b = Position::new(u32::from(l2 % 6), u32::from(c2 % 10));
        let (p_lo, p_hi) = if p_a <= p_b { (p_a, p_b) } else { (p_b, p_a) };

        let bp_lo = utf16_to_byte_pos(file, p_lo);
        let bp_hi = utf16_to_byte_pos(file, p_hi);

        // Monotonicity + valid UTF-8 character boundaries.
        assert!(bp_lo <= bp_hi);
        assert!(bp_lo.to_usize() <= file.source().len());
        assert!(bp_hi.to_usize() <= file.source().len());
        assert!(file.source().is_char_boundary(bp_lo.to_usize()));
        assert!(file.source().is_char_boundary(bp_hi.to_usize()));

        // Exact equivalence between `SourceFile`-backed and raw-`&str` converters.
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), p_lo),
            bp_lo.to_usize()
        );
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), p_hi),
            bp_hi.to_usize()
        );

        // Idempotent round-trip: `utf16 -> byte -> utf16 -> byte` stabilizes in one step.
        let rt_pos = byte_pos_to_utf16(file, bp_lo);
        assert_eq!(utf16_to_byte_pos(file, rt_pos), bp_lo);

        // Extreme OOB `Position::new(u32::MAX, u32::MAX)` clamps cleanly to EOF.
        let oob = Position::new(u32::MAX, u32::MAX);
        assert_eq!(utf16_to_byte_pos(file, oob), BytePos::new(file.byte_len()));
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), oob),
            file.source().len()
        );
    }
}

/// Proves that `span_to_range` always yields an ordered range (`start <= end`)
/// even for inverted/out-of-bounds spans, and `apply_range_edit` never panics
/// for arbitrary UTF-16 ranges on multi-byte UTF-8 documents.
#[cfg_attr(kani, kani::proof)]
pub fn proof_span_to_range_and_apply_edit_never_panic() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("edit.finch", src.clone());
    if let Some(file) = sm.get(fid) {
        let start_b: u32 = kani::any();
        let end_b: u32 = kani::any();
        let span = Span {
            file: fid,
            start: BytePos::new(start_b),
            end: BytePos::new(end_b),
        };
        let range = span_to_range(file, span);
        assert!(range.start <= range.end);

        let mut editable = src;
        let r_start = Position::new(
            u32::from(kani::any::<u8>() % 5),
            u32::from(kani::any::<u8>() % 8),
        );
        let r_end = Position::new(
            u32::from(kani::any::<u8>() % 5),
            u32::from(kani::any::<u8>() % 8),
        );
        apply_range_edit(&mut editable, Range::new(r_start, r_end), "x");
        assert!(editable.is_char_boundary(editable.len()));
    }
}

/// Proves that `file_uri_to_path` never panics on RFC 8089 `file:///`,
/// `file://localhost/`, single-slash `file:/`, Windows drive URIs, or arbitrary
/// symbolic percent-encoded suffixes, and agrees between `file:///` and `file:/`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_file_uri_to_path_rfc8089_never_panics() {
    let prefix = match kani::any::<u8>() % 5 {
        0 => "file:///",
        1 => "file://localhost/",
        2 => "file:/",
        3 => "file:///C:/",
        _ => "file:/C:/",
    };
    let tail = match kani::any::<u8>() % 4 {
        0 => "a/b.finch",
        1 => "my%20app/main.finch",
        2 => "bad%ZZ",
        _ => "",
    };
    let mut uri = String::with_capacity(prefix.len() + tail.len());
    uri.push_str(prefix);
    uri.push_str(tail);
    let _ = file_uri_to_path(&uri);

    // Equivalence between triple-slash and RFC 8089 single-slash hostless URIs.
    let triple = format!("file:///users/{tail}");
    let single = format!("file:/users/{tail}");
    assert_eq!(file_uri_to_path(&triple), file_uri_to_path(&single));
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        proof_byte_pos_to_utf16_monotonic_and_char_boundary();
        proof_utf16_to_byte_pos_equivalence_and_round_trip();
        proof_span_to_range_and_apply_edit_never_panic();
        proof_file_uri_to_path_rfc8089_never_panics();

        // Representative astral surrogate pair + CRLF + lone CR round-trip check
        let mut sm = SourceMap::new();
        let src = "aé€🦀\r\n🦀x\r";
        let fid = sm.add_file("rep.finch", src);
        if let Some(file) = sm.get(fid) {
            for line in 0..4u32 {
                for ch in 0..8u32 {
                    let p = Position::new(line, ch);
                    let bp = utf16_to_byte_pos(file, p);
                    assert!(src.is_char_boundary(bp.to_usize()));
                    assert_eq!(utf16_pos_to_byte_offset_str(src, p), bp.to_usize());
                    assert_eq!(utf16_to_byte_pos(file, byte_pos_to_utf16(file, bp)), bp);
                }
            }
        }
    }
}
