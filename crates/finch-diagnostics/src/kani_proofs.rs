//! Bounded Kani model-checking proofs for `finch-diagnostics` span arithmetic,
//! UTF-8 line/column lookup, and line-range slicing (`span.rs`, `source_map.rs`).
//!
//! Run with `scripts/verify-kani.sh compiler` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-diagnostics --features kani-check`.

use crate::source_map::SourceMap;
use crate::span::{BytePos, FileId, Span};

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

    impl Arbitrary for usize {
        fn any() -> Self {
            0
        }
    }

    pub fn any<T: Arbitrary>() -> T {
        T::any()
    }
}

/// Prove the constructor in isolation. Only this proof assumes the order
/// required by its contract. The raw-offset caller below must establish it.
#[cfg_attr(kani, kani::proof_for_contract(Span::new))]
pub fn proof_span_construction() {
    let file = FileId(kani::any());
    let start = BytePos(kani::any());
    let end = BytePos(kani::any());
    let span = Span::new(file, start, end);
    assert_eq!(span.len(), end.0 - start.0);
    #[cfg(kani)]
    {
        kani::cover!(span.is_dummy() && span.is_empty(), "dummy point");
        kani::cover!(
            !span.is_dummy() && span.len() == u32::MAX,
            "full offset range"
        );
        kani::cover!(span.is_empty() && span.start.0 == u32::MAX, "EOF point");
    }
}

fn utf8_token(sel: u8) -> &'static str {
    match sel % 7 {
        0 => "a",
        1 => "\n",
        2 => "\r",
        3 => "\r\n",
        4 => "é",  // 2-byte UTF-8
        5 => "€",  // 3-byte UTF-8
        _ => "🦀", // 4-byte UTF-8
    }
}

/// Proves `Span::new`, `Span::len`, and `Span::merge` invariants across
/// arbitrary symbolic file IDs and `u32` byte offsets (including `u32::MAX`,
/// dummy spans, cross-file spans, and manually constructed inverted spans).
#[cfg_attr(kani, kani::proof)]
pub fn proof_span_new_len_and_merge_invariants() {
    let f1_raw: u32 = kani::any();
    let f2_raw: u32 = kani::any();
    let a0: u32 = kani::any();
    let a1: u32 = kani::any();
    let b0: u32 = kani::any();
    let b1: u32 = kani::any();

    let f1 = FileId::new(f1_raw);
    let f2 = FileId::new(f2_raw);

    // Ordered spans constructed via `Span::new` never panic and preserve exact length.
    let (s1, e1) = if a0 <= a1 { (a0, a1) } else { (a1, a0) };
    let (s2, e2) = if b0 <= b1 { (b0, b1) } else { (b1, b0) };

    let span_a = Span::from_offsets(f1, s1, e1);
    let span_b = Span::new(f2, BytePos(s2), BytePos(e2));

    assert_eq!(span_a.len(), e1 - s1);
    assert_eq!(span_a.is_empty(), s1 == e1);
    assert_eq!(span_b.len(), e2 - s2);
    assert_eq!(span_a.range(), (s1 as usize)..(e1 as usize));

    // Dummy merge identity (for real spans) and canonical dummy collapse (when both are dummy).
    let expected_dummy_merge = if span_a.is_dummy() {
        Some(Span::DUMMY)
    } else {
        Some(span_a)
    };
    assert_eq!(Span::DUMMY.merge(span_a), expected_dummy_merge);
    assert_eq!(span_a.merge(Span::DUMMY), expected_dummy_merge);
    assert_eq!(span_a.merge(span_b), span_b.merge(span_a));

    // Same-file vs cross-file merge invariants.
    match span_a.merge(span_b) {
        Some(merged) => {
            if !span_a.is_dummy() && !span_b.is_dummy() {
                assert_eq!(f1, f2);
                assert!(merged.start.0 <= merged.end.0);
                assert!(merged.contains_span(span_a));
                assert!(merged.contains_span(span_b));
                assert!(merged.len() >= span_a.len());
                assert!(merged.len() >= span_b.len());
                assert_eq!(span_b.merge(span_a), Some(merged));
            }
        }
        None => {
            assert!(!span_a.is_dummy() && !span_b.is_dummy());
            assert_ne!(f1, f2);
        }
    }

    // Manually constructed inverted spans (including `u32::MAX`) never panic.
    let inverted = Span {
        file: f1,
        start: BytePos(a0),
        end: BytePos(a1),
    };
    if a0 > a1 {
        assert_eq!(inverted.len(), 0);
    } else {
        assert_eq!(inverted.len(), a1 - a0);
    }
    let _ = inverted.merge(span_b);
    let _ = inverted.merge_or_self(span_b);
    #[cfg(kani)]
    {
        kani::cover!(a0 > a1 && s1 < e1, "sort reversed raw offsets");
        kani::cover!(e1 == u32::MAX && s1 == 0, "file spans the entire domain");
        kani::cover!(span_a.merge(span_b).is_none(), "different real files");
        kani::cover!(span_a.is_dummy() && !span_b.is_dummy(), "synthetic input");
    }
}

/// Proves that `SourceFile::line_col`, `SourceFile::line_range`, `SourceFile::line_text`,
/// and `SourceFile::slice` NEVER panic and NEVER slice mid-UTF-8 codepoint across
/// arbitrary symbolic 1..=8-byte UTF-8 sequences, arbitrary/mid-codepoint/`u32::MAX`
/// byte positions, and inverted spans.
#[cfg_attr(kani, kani::proof)]
pub fn proof_source_file_arbitrary_utf8_bytes_invariants() {
    let raw_len: u8 = kani::any();
    let len = (raw_len % 8) as usize + 1;

    let mut bytes = [0u8; 8];
    let mut i = 0usize;
    while i < len {
        bytes[i] = kani::any();
        i += 1;
    }

    if let Ok(text) = core::str::from_utf8(&bytes[..len]) {
        let mut sm = SourceMap::new();
        let fid = sm.add_file("sym.finch", text);
        if let Some(file) = sm.get(fid) {
            assert!(file.line_count() >= 1);

            // Arbitrary byte position (including mid-UTF-8 codepoint and OOB `u32::MAX`).
            let pos: u32 = kani::any();
            let lc = file.line_col(BytePos(pos));
            assert!(lc.line >= 1 && lc.line <= file.line_count());
            assert!(lc.col >= 1);

            let lc_eof = file.line_col(BytePos(u32::MAX));
            assert!(lc_eof.line >= 1 && lc_eof.line <= file.line_count());
            assert!(lc_eof.col >= 1);

            // Arbitrary line index: valid UTF-8 boundaries when in-bounds, `None` when OOB.
            let line_idx: usize = kani::any();
            match file.line_range(line_idx) {
                Some(r) => {
                    assert!(line_idx < file.line_count());
                    assert!(r.start <= r.end);
                    assert!(r.end <= file.source().len());
                    assert!(file.source().is_char_boundary(r.start));
                    assert!(file.source().is_char_boundary(r.end));
                    assert!(file.line_text(line_idx).is_some());
                }
                None => {
                    assert!(line_idx >= file.line_count());
                }
            }

            // Arbitrary (possibly inverted, mid-UTF-8, or OOB) span never panics.
            let sp_start: u32 = kani::any();
            let sp_end: u32 = kani::any();
            let sp = Span {
                file: fid,
                start: BytePos(sp_start),
                end: BytePos(sp_end),
            };
            if let Some(sliced) = file.slice(sp) {
                assert!(sp_start <= sp_end);
                assert!((sp_end as usize) <= file.source().len());
                assert!(file.source().is_char_boundary(sp_start as usize));
                assert!(file.source().is_char_boundary(sp_end as usize));
                assert_eq!(sliced.len(), sp.len() as usize);
            }
        }
    }
}

/// Proves multi-byte UTF-8 (`é`, `€`, `🦀`) and `\n` / `\r\n` / `\r` line/column
/// monotonicity and valid char-boundary `line_range` slicing.
#[cfg_attr(kani, kani::proof)]
pub fn proof_source_file_multibyte_and_crlf_monotonicity() {
    let t0 = utf8_token(kani::any());
    let t1 = utf8_token(kani::any());
    let t2 = utf8_token(kani::any());

    let mut src = String::with_capacity(12);
    src.push_str(t0);
    src.push_str(t1);
    src.push_str(t2);

    let mut sm = SourceMap::new();
    let fid = sm.add_file("multi.finch", src);
    if let Some(file) = sm.get(fid) {
        let p1_raw: u32 = kani::any();
        let p2_raw: u32 = kani::any();
        let (lo, hi) = if p1_raw <= p2_raw {
            (p1_raw, p2_raw)
        } else {
            (p2_raw, p1_raw)
        };

        let lc_lo = file.line_col(BytePos(lo));
        let lc_hi = file.line_col(BytePos(hi));
        assert!(lc_lo <= lc_hi);
        assert!(lc_lo.line >= 1 && lc_lo.col >= 1);
        assert!(lc_hi.line <= file.line_count() && lc_hi.col >= 1);

        let mut line = 0usize;
        while line < file.line_count() {
            if let Some(r) = file.line_range(line) {
                assert!(r.start <= r.end && r.end <= file.source().len());
                assert!(file.source().is_char_boundary(r.start));
                assert!(file.source().is_char_boundary(r.end));
                assert!(file.line_text(line).is_some());
            } else {
                // `line < file.line_count()` must always produce `Some`.
                assert!(line >= file.line_count());
            }
            line += 1;
        }
        assert!(file.line_range(file.line_count()).is_none());
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        proof_span_construction();
        proof_span_new_len_and_merge_invariants();
        proof_source_file_arbitrary_utf8_bytes_invariants();
        proof_source_file_multibyte_and_crlf_monotonicity();

        // Representative multibyte + CRLF + inverted + u32::MAX check
        let mut sm = SourceMap::new();
        let fid = sm.add_file("rep.finch", "aé\r\n€🦀\n");
        if let Some(file) = sm.get(fid) {
            for offset in 0..=(file.source().len() as u32 + 2) {
                let lc = file.line_col(BytePos(offset));
                assert!(lc.line >= 1 && lc.line <= file.line_count());
                assert!(lc.col >= 1);
            }
            let lc_max = file.line_col(BytePos(u32::MAX));
            assert_eq!(lc_max.line, file.line_count());
            for line in 0..file.line_count() {
                assert!(file.line_text(line).is_some());
            }
            let inv = Span {
                file: fid,
                start: BytePos(9),
                end: BytePos(2),
            };
            assert_eq!(inv.len(), 0);
            assert_eq!(file.slice(inv), None);
        }
    }
}
