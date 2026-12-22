//! Bounded symbolic Kani proof harnesses (`#[cfg_attr(kani, kani::proof)]`) for
//! `finch-syntax`: lexer totality & span invariants, exact keyword bijection
//! and forbidden-keyword rejection, numeric/string/comment/operator lexing,
//! newline virtual-semicolon rules, parser totality, and `#if` conditional
//! compilation algebraic laws.
//!
//! Run with `cargo kani -p finch-syntax` when `cargo-kani` is installed, or
//! typecheck / smoke-test with `--features kani-check`.

#![allow(dead_code)]

use finch_diagnostics::{BytePos, DiagnosticBag, FileId};

use crate::cond_compile::{TargetEnv, preprocess};
use crate::lexer::newlines::{
    insert_virtual_semicolons, is_leading_continuation, is_trailing_continuation,
    newline_terminates_stmt,
};
use crate::lexer::token::{IntBase, Keyword, Token, TokenKind};
use crate::{lex, parse_source, parse_with_target};

// ============================================================================
// Symbolic / concrete bridge helpers (100% panic/unwrap/expect-free)
// ============================================================================

#[cfg(kani)]
#[inline]
fn kani_assert(cond: bool, msg: &'static str) {
    kani::assert(cond, msg);
}

#[cfg(not(kani))]
#[inline]
fn kani_assert(cond: bool, msg: &'static str) {
    assert!(cond, "{msg}");
}

#[cfg(kani)]
#[inline]
fn assume(cond: bool) {
    kani::assume(cond);
}

#[cfg(not(kani))]
#[inline]
fn assume(_cond: bool) {}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
static SMOKE_STEP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    (SMOKE_STEP.load(core::sync::atomic::Ordering::Relaxed) & 1) != 0
}

#[cfg(kani)]
#[inline]
fn any_u8() -> u8 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_u8() -> u8 {
    SMOKE_STEP.load(core::sync::atomic::Ordering::Relaxed) as u8
}

#[cfg(kani)]
#[inline]
fn any_usize_below(bound: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v < bound);
    v
}

#[cfg(not(kani))]
#[inline]
fn any_usize_below(bound: usize) -> usize {
    if bound == 0 {
        0
    } else {
        SMOKE_STEP.load(core::sync::atomic::Ordering::Relaxed) % bound
    }
}

#[cfg(kani)]
#[inline]
fn any_bytes<const N: usize>() -> [u8; N] {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bytes<const N: usize>() -> [u8; N] {
    let seed = SMOKE_STEP.load(core::sync::atomic::Ordering::Relaxed) as u8;
    const TABLE: [u8; 16] = [
        b'a', b'0', b' ', b'\n', b'{', b'}', b'"', b'#', b'/', b'*', b'&', b'?', b'.', b'(', b')',
        b'_',
    ];
    let mut out = [b'a'; N];
    let mut i = 0;
    while i < N {
        let idx = ((seed as usize).wrapping_add(i.wrapping_mul(3))) % TABLE.len();
        if let (Some(slot), Some(&b)) = (out.get_mut(i), TABLE.get(idx)) {
            *slot = b;
        }
        i += 1;
    }
    out
}

const ALL_KEYWORDS: [Keyword; 35] = [
    Keyword::Import,
    Keyword::Pub,
    Keyword::Func,
    Keyword::Static,
    Keyword::Init,
    Keyword::Struct,
    Keyword::Class,
    Keyword::Enum,
    Keyword::Case,
    Keyword::Trait,
    Keyword::Impl,
    Keyword::For,
    Keyword::Associatedtype,
    Keyword::Typealias,
    Keyword::Where,
    Keyword::Let,
    Keyword::Var,
    Keyword::Weak,
    Keyword::Return,
    Keyword::If,
    Keyword::Else,
    Keyword::Guard,
    Keyword::While,
    Keyword::In,
    Keyword::Match,
    Keyword::Break,
    Keyword::Continue,
    Keyword::Par,
    Keyword::SelfLower,
    Keyword::SelfUpper,
    Keyword::Any,
    Keyword::True,
    Keyword::False,
    Keyword::Nil,
    Keyword::Underscore,
];

const FORBIDDEN_KEYWORDS: [&str; 19] = [
    "async",
    "await",
    "try",
    "catch",
    "throw",
    "throws",
    "defer",
    "mutating",
    "newtype",
    "type",
    "actor",
    "move",
    "sending",
    "protocol",
    "extension",
    "switch",
    "scoped",
    "onExit",
    "withScope",
];

fn lex_str(src: &str) -> (Vec<Token>, DiagnosticBag) {
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId(0), src, &mut bag);
    (tokens, bag)
}

fn has_diag_code(bag: &DiagnosticBag, code: &str) -> bool {
    bag.diagnostics()
        .iter()
        .any(|d| d.code.is_some_and(|c| c.as_str() == code))
}

fn check_lex_span_invariants(src: &str, tokens: &[Token], require_monotonic: bool) -> bool {
    let Some(last) = tokens.last() else {
        return false;
    };
    if last.kind != TokenKind::Eof {
        return false;
    }
    let len = src.len();
    if (last.span.start.0 as usize) != len || (last.span.end.0 as usize) != len {
        return false;
    }
    // Every non-EOF token should consume at least 1 byte except zero-width synthetic tokens
    // emitted during error recovery (e.g. missing `)` or closing quote at EOF).
    if tokens.len() > len.saturating_mul(2).saturating_add(6) {
        return false;
    }

    let mut prev_end: usize = 0;
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.span.file != FileId(0) {
            return false;
        }
        let s = tok.span.start.0 as usize;
        let e = tok.span.end.0 as usize;
        if s > e || e > len {
            return false;
        }
        if !src.is_char_boundary(s) || !src.is_char_boundary(e) {
            return false;
        }
        if idx + 1 < tokens.len() && tok.kind == TokenKind::Eof {
            return false;
        }
        if require_monotonic && s < prev_end {
            return false;
        }
        prev_end = e;
    }
    true
}

fn make_target(os_idx: usize, arch_idx: usize) -> TargetEnv<'static> {
    let os = if os_idx == 0 { "macOS" } else { "Linux" };
    let arch = if arch_idx == 0 { "arm64" } else { "x64" };
    TargetEnv::new(os, arch)
}

fn eval_cond_active(cond_expr: &str, env: TargetEnv<'_>) -> (bool, bool) {
    let src = format!("#if {cond_expr}\nmarker\n#endif\n");
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId(0), &src, &mut bag);
    let active = preprocess(tokens, env, &mut bag);
    let has_marker = active
        .iter()
        .any(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "marker"));
    let ends_eof = active.last().is_some_and(|t| t.kind == TokenKind::Eof);
    (has_marker, !bag.has_errors() && ends_eof)
}

// ============================================================================
// Section A: Lexer Totality, Termination & Span Invariants (8 harnesses)
// ============================================================================

/// 1. Empty and whitespace-only inputs always lex to `[Eof]` at `source.len()` with no errors.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_empty_and_whitespace_eof() {
    const WS: [u8; 4] = [b' ', b'\t', b'\n', b'\r'];
    let len = any_usize_below(6);
    let mut buf = [b' '; 5];
    let mut i = 0;
    while i < len {
        let idx = any_usize_below(WS.len());
        if let (Some(slot), Some(&b)) = (buf.get_mut(i), WS.get(idx)) {
            *slot = b;
        }
        i += 1;
    }
    if let Some(slice) = buf.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (tokens, bag) = lex_str(src);
        kani_assert(
            !bag.has_errors(),
            "whitespace-only input must not emit errors",
        );
        kani_assert(
            tokens.len() == 1,
            "whitespace-only input must emit only Eof",
        );
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "Eof span must sit at source.len()",
        );
    }
}

/// 2. Arbitrary valid UTF-8 up to 4 bytes never panics, always terminates, and obeys span bounds.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_arbitrary_utf8_4_totality_and_span_bounds() {
    let bytes: [u8; 4] = any_bytes();
    let len = any_usize_below(5);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (tokens, _bag) = lex_str(src);
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "4-byte arbitrary UTF-8 lexing must obey monotonic span invariants",
        );
    }
}

/// 3. Arbitrary valid UTF-8 up to 6 bytes never panics and obeys span & UTF-8 boundary invariants.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_arbitrary_utf8_6_totality_and_span_bounds() {
    let bytes: [u8; 6] = any_bytes();
    let len = any_usize_below(7);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (tokens, _bag) = lex_str(src);
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "6-byte arbitrary UTF-8 lexing must obey monotonic span invariants",
        );
    }
}

/// 4. Arbitrary ASCII up to 8 bytes never panics, terminates, and obeys span bounds + trailing Eof.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_arbitrary_ascii_8_totality_and_span_bounds() {
    let bytes: [u8; 8] = any_bytes();
    let mut i = 0;
    while i < 8 {
        if let Some(&b) = bytes.get(i) {
            assume(b < 0x80);
        }
        i += 1;
    }
    let len = any_usize_below(9);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (tokens, _bag) = lex_str(src);
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "8-byte arbitrary ASCII lexing must obey monotonic span invariants",
        );
    }
}

/// 5. All inputs (including multiline interpolated strings) strictly satisfy monotonic non-overlapping spans.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_all_spans_monotonic_non_overlapping() {
    const ALPHABET: [u8; 16] = [
        b'a', b'0', b' ', b'\n', b'+', b'&', b'.', b'?', b'/', b'*', b'#', b'"', b'\\', b'(', b')',
        b'_',
    ];
    let len = any_usize_below(7);
    let mut buf = [b'a'; 6];
    let mut i = 0;
    while i < len {
        let pick = any_usize_below(ALPHABET.len());
        if let (Some(slot), Some(&b)) = (buf.get_mut(i), ALPHABET.get(pick)) {
            *slot = b;
        }
        i += 1;
    }
    if let Some(slice) = buf.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (tokens, _bag) = lex_str(src);
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "all token spans must be strictly monotonic and non-overlapping",
        );
    }
}

/// 5b. Multiline interpolated strings emit monotonic non-overlapping segment spans,
/// and under-indented multibyte UTF-8 lines emit `E0005` spans aligned to UTF-8 boundaries.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_multiline_interp_spans_and_multibyte_e0005_boundary() {
    let pick = any_usize_below(3);
    let interp_src = match pick {
        0 => "f\"\"\"\na{x}\n\"\"\"",
        1 => "f\"\"\"\n  hi {name}!\n  bye {other}\n  \"\"\"",
        _ => "f\"\"\"\n{a}mid{b}\n\"\"\"",
    };
    let (tokens, bag) = lex_str(interp_src);
    kani_assert(
        !bag.has_errors(),
        "valid multiline interpolated string must lex cleanly",
    );
    kani_assert(
        check_lex_span_invariants(interp_src, &tokens, true),
        "multiline interpolated string spans must be monotonic and non-overlapping",
    );

    let bad_indent = match pick {
        0 => "\"\"\"\né\n    \"\"\"",
        1 => "\"\"\"\n🦀\n    \"\"\"",
        _ => "\"\"\"\n日本語\n  \"\"\"",
    };
    let (err_tokens, err_bag) = lex_str(bad_indent);
    kani_assert(
        has_diag_code(&err_bag, "E0005"),
        "under-indented multibyte multiline line must emit E0005",
    );
    kani_assert(
        check_lex_span_invariants(bad_indent, &err_tokens, true),
        "under-indented multibyte multiline tokens must obey span invariants",
    );
    for diag in err_bag.diagnostics() {
        for label in &diag.labels {
            let s = label.span.start.0 as usize;
            let e = label.span.end.0 as usize;
            kani_assert(
                s <= e
                    && e <= bad_indent.len()
                    && bad_indent.is_char_boundary(s)
                    && bad_indent.is_char_boundary(e),
                "E0005 diagnostic label span must land on UTF-8 char boundaries",
            );
        }
    }
}

/// 6. Leading horizontal whitespace vs newline flags are tracked accurately before tokens.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_leading_whitespace_and_newline_flags() {
    const CASES: [(&str, bool, bool); 6] = [
        ("foo", false, false),
        (" foo", true, false),
        ("\tfoo", true, false),
        ("\nfoo", true, true),
        ("\r\nfoo", true, true),
        ("  \n  foo", true, true),
    ];
    let idx = any_usize_below(CASES.len());
    if let Some(&(src, exp_ws, exp_nl)) = CASES.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "whitespace prefix must not error");
        let ok = tokens.first().is_some_and(|t| {
            t.kind == TokenKind::Ident("foo".to_string())
                && t.has_leading_whitespace == exp_ws
                && t.has_leading_newline == exp_nl
        });
        kani_assert(ok, "leading whitespace/newline flags must match");
    }
}

/// 7. Unrecognized ASCII characters emit `E0000`, advance cursor, and still terminate at `Eof`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_unknown_ascii_chars_emit_e0000() {
    const UNKNOWNS: [&str; 5] = ["$", "`", "\\", "\x01", "\x7F"];
    let idx = any_usize_below(UNKNOWNS.len());
    if let Some(&src) = UNKNOWNS.get(idx) {
        let (tokens, bag) = lex_str(src);
        let has_e0000 = has_diag_code(&bag, "E0000");
        kani_assert(has_e0000, "unknown character must emit E0000");
        kani_assert(
            tokens.len() == 1 && tokens.first().is_some_and(|t| t.kind == TokenKind::Eof),
            "unknown single char must produce only Eof",
        );
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "unknown char span invariants must hold",
        );
    }
}

/// 8. Multibyte UTF-8 identifiers, comments, and strings produce valid char-boundary spans.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_multibyte_utf8_identifiers_and_strings() {
    const SAMPLES: [&str; 5] = [
        "let α = 1",
        "let λ_2 = \"🦀\"",
        "/// 日本語 doc\nlet x = 0",
        "/* café */ let y = 2",
        "let привет = \"мир\"",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "valid UTF-8 sample must lex cleanly");
        kani_assert(
            check_lex_span_invariants(src, &tokens, true),
            "multibyte UTF-8 spans must sit on char boundaries",
        );
    }
}

// ============================================================================
// Section B: Exact Keyword Bijection & Forbidden Keywords (6 harnesses)
// ============================================================================

/// 9. `Keyword::parse(kw.as_str()) == Some(kw)` is a strict bijection across all keywords.
#[cfg_attr(kani, kani::proof)]
fn proof_keyword_parse_as_str_bijection() {
    let i = any_usize_below(ALL_KEYWORDS.len());
    let j = any_usize_below(ALL_KEYWORDS.len());
    if let (Some(&ki), Some(&kj)) = (ALL_KEYWORDS.get(i), ALL_KEYWORDS.get(j)) {
        let si = ki.as_str();
        let sj = kj.as_str();
        kani_assert(!si.is_empty(), "keyword spelling must be non-empty");
        kani_assert(
            Keyword::parse(si) == Some(ki),
            "Keyword::parse must invert Keyword::as_str",
        );
        if i != j {
            kani_assert(si != sj, "distinct keywords must have distinct spellings");
        }
    }
}

/// 10. Every one of Finch's reserved keywords/literals lexes to its exact `TokenKind::Kw`.
#[cfg_attr(kani, kani::proof)]
fn proof_keyword_lex_exact_token_all() {
    let idx = any_usize_below(ALL_KEYWORDS.len());
    if let Some(&kw) = ALL_KEYWORDS.get(idx) {
        let spelling = kw.as_str();
        let (tokens, bag) = lex_str(spelling);
        kani_assert(!bag.has_errors(), "keyword must lex without errors");
        let ok = tokens.len() == 2
            && tokens.first().is_some_and(|t| {
                t.kind == TokenKind::Kw(kw)
                    && t.span.start == BytePos(0)
                    && (t.span.end.0 as usize) == spelling.len()
            })
            && tokens.get(1).is_some_and(|t| t.kind == TokenKind::Eof);
        kani_assert(ok, "keyword must lex to exact TokenKind::Kw + Eof");
    }
}

/// 11. Every forbidden/non-Finch keyword lexes strictly as an ordinary `TokenKind::Ident`.
#[cfg_attr(kani, kani::proof)]
fn proof_forbidden_keywords_lex_strictly_as_ident() {
    let idx = any_usize_below(FORBIDDEN_KEYWORDS.len());
    if let Some(&word) = FORBIDDEN_KEYWORDS.get(idx) {
        kani_assert(
            Keyword::parse(word).is_none(),
            "forbidden word must not parse as a Keyword",
        );
        let (tokens, bag) = lex_str(word);
        kani_assert(!bag.has_errors(), "forbidden word must lex cleanly");
        let ok = tokens.len() == 2
            && tokens
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == word))
            && tokens.get(1).is_some_and(|t| t.kind == TokenKind::Eof);
        kani_assert(ok, "forbidden keyword must lex strictly as Ident");
    }
}

/// 12. Keyword matching is strictly case-sensitive (`self` vs `Self` vs `SELF`/`Func`/`LET`).
#[cfg_attr(kani, kani::proof)]
fn proof_keyword_case_sensitivity() {
    const NON_KW_CASINGS: [&str; 10] = [
        "Func", "LET", "Var", "True", "FALSE", "Nil", "SELF", "If", "Struct", "Match",
    ];
    let idx = any_usize_below(NON_KW_CASINGS.len());
    if let Some(&word) = NON_KW_CASINGS.get(idx) {
        kani_assert(
            Keyword::parse(word).is_none(),
            "wrong-case keyword must not match Keyword",
        );
        let (tokens, bag) = lex_str(word);
        kani_assert(!bag.has_errors(), "wrong-case ident must lex cleanly");
        let ok = tokens
            .first()
            .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == word));
        kani_assert(ok, "wrong-case keyword must lex as Ident");
    }
}

/// 13. Identifiers starting with a keyword prefix are never split into keyword + suffix.
#[cfg_attr(kani, kani::proof)]
fn proof_keyword_prefix_not_split() {
    const SAMPLES: [&str; 8] = [
        "func_name",
        "let1",
        "if_else",
        "returnValue",
        "true_flag",
        "par_map",
        "self_id",
        "SelfType",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&word) = SAMPLES.get(idx) {
        let (tokens, bag) = lex_str(word);
        kani_assert(!bag.has_errors(), "prefixed identifier must lex cleanly");
        let ok = tokens.len() == 2
            && tokens
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == word));
        kani_assert(ok, "keyword-prefixed ident must stay a single Ident token");
    }
}

/// 14. Bare `_` lexes as `Keyword::Underscore`, while `_a`, `_0`, `__` lex as `Ident`.
#[cfg_attr(kani, kani::proof)]
fn proof_underscore_alone_vs_ident_prefix() {
    let (bare_toks, bare_bag) = lex_str("_");
    kani_assert(!bare_bag.has_errors(), "`_` must lex cleanly");
    kani_assert(
        bare_toks.len() == 2
            && bare_toks
                .first()
                .is_some_and(|t| t.kind == TokenKind::Kw(Keyword::Underscore)),
        "`_` must lex to Keyword::Underscore",
    );

    const UNDERSCORE_IDENTS: [&str; 4] = ["_a", "_0", "__", "_123"];
    let idx = any_usize_below(UNDERSCORE_IDENTS.len());
    if let Some(&ident) = UNDERSCORE_IDENTS.get(idx) {
        let (toks, bag) = lex_str(ident);
        kani_assert(!bag.has_errors(), "underscore ident must lex cleanly");
        let ok = toks.len() == 2
            && toks
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == ident));
        kani_assert(ok, "underscore-prefixed word must lex as Ident");
    }
}

// ============================================================================
// Section C: Numeric Literals (10 harnesses)
// ============================================================================

/// 15. Decimal integer literals parse to exact `u128` values with optional `_` separators.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_decimal_int_exact_value() {
    let d0 = any_usize_below(10);
    let d1 = any_usize_below(10);
    let with_sep = any_bool();
    let c0 = (b'0' + (d0 as u8)) as char;
    let c1 = (b'0' + (d1 as u8)) as char;
    let src = if with_sep {
        format!("{c0}_{c1}")
    } else {
        format!("{c0}{c1}")
    };
    let expected = (d0 as u128) * 10 + (d1 as u128);
    let (tokens, bag) = lex_str(&src);
    kani_assert(!bag.has_errors(), "decimal literal must lex without errors");
    let ok = tokens.len() == 2
        && tokens.first().is_some_and(|t| {
            matches!(
                &t.kind,
                TokenKind::IntLit { value, base: IntBase::Decimal, raw }
                if *value == expected && raw == &src
            )
        });
    kani_assert(ok, "decimal integer value must match digits");
}

/// 16. Hexadecimal literals (`0x` / `0X`) lex to exact values with uppercase/lowercase digits.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_hex_int_prefix_and_case() {
    const HEX: [(&str, u128); 6] = [
        ("0x0", 0),
        ("0xFF", 255),
        ("0Xff", 255),
        ("0xDEAD_BEEF", 0xDEAD_BEEF),
        ("0X1a_2B", 0x1A2B),
        ("0x00_10", 16),
    ];
    let idx = any_usize_below(HEX.len());
    if let Some(&(src, expected)) = HEX.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "valid hex literal must not error");
        let ok = tokens.len() == 2
            && tokens.first().is_some_and(|t| {
                matches!(
                    &t.kind,
                    TokenKind::IntLit { value, base: IntBase::Hex, raw }
                    if *value == expected && raw == src
                )
            });
        kani_assert(ok, "hex literal value and base must match");
    }
}

/// 17. Binary literals (`0b` / `0B`) lex to exact values with `_` separators.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_binary_int_prefix_and_underscores() {
    const BIN: [(&str, u128); 5] = [
        ("0b0", 0),
        ("0b1", 1),
        ("0B1010_0101", 0b1010_0101),
        ("0b1111_0000", 0xF0),
        ("0b00_11", 3),
    ];
    let idx = any_usize_below(BIN.len());
    if let Some(&(src, expected)) = BIN.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "valid binary literal must not error");
        let ok = tokens.len() == 2
            && tokens.first().is_some_and(|t| {
                matches!(
                    &t.kind,
                    TokenKind::IntLit { value, base: IntBase::Binary, raw }
                    if *value == expected && raw == src
                )
            });
        kani_assert(ok, "binary literal value and base must match");
    }
}

/// 18. Octal literals (`0o` / `0O`) lex to exact values with `_` separators.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_octal_int_prefix_and_underscores() {
    const OCT: [(&str, u128); 5] = [
        ("0o0", 0),
        ("0o7", 7),
        ("0O755", 0o755),
        ("0o7_7", 0o77),
        ("0o1_2_3", 0o123),
    ];
    let idx = any_usize_below(OCT.len());
    if let Some(&(src, expected)) = OCT.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "valid octal literal must not error");
        let ok = tokens.len() == 2
            && tokens.first().is_some_and(|t| {
                matches!(
                    &t.kind,
                    TokenKind::IntLit { value, base: IntBase::Octal, raw }
                    if *value == expected && raw == src
                )
            });
        kani_assert(ok, "octal literal value and base must match");
    }
}

/// 19. Malformed based integers (missing or out-of-radix digits) emit `E0001` and yield `0`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_based_int_invalid_and_missing_digits() {
    const BAD: [(&str, IntBase); 8] = [
        ("0x", IntBase::Hex),
        ("0x___", IntBase::Hex),
        ("0xG", IntBase::Hex),
        ("0b", IntBase::Binary),
        ("0b2", IntBase::Binary),
        ("0o", IntBase::Octal),
        ("0o8", IntBase::Octal),
        ("0o9", IntBase::Octal),
    ];
    let idx = any_usize_below(BAD.len());
    if let Some(&(src, expected_base)) = BAD.get(idx) {
        let (tokens, bag) = lex_str(src);
        let has_e0001 = has_diag_code(&bag, "E0001");
        kani_assert(has_e0001, "invalid based integer must emit E0001");
        let ok = tokens.len() == 2
            && tokens.first().is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::IntLit { value: 0, base, .. } if base == expected_base
                )
            });
        kani_assert(ok, "invalid based integer must recover with value 0");
    }
}

/// 20. 64-bit and 128-bit integer boundaries (`i64::MAX`, `u64::MAX`, `u128::MAX`, overflow).
#[cfg_attr(kani, kani::proof)]
fn proof_lex_64bit_and_128bit_boundaries() {
    const VALID: [(&str, u128, IntBase); 5] = [
        ("9223372036854775807", i64::MAX as u128, IntBase::Decimal),
        ("0x7FFF_FFFF_FFFF_FFFF", i64::MAX as u128, IntBase::Hex),
        ("18446744073709551615", u64::MAX as u128, IntBase::Decimal),
        ("0xFFFF_FFFF_FFFF_FFFF", u64::MAX as u128, IntBase::Hex),
        (
            "340282366920938463463374607431768211455",
            u128::MAX,
            IntBase::Decimal,
        ),
    ];
    let idx = any_usize_below(VALID.len() + 1);
    if let Some(&(src, expected, exp_base)) = VALID.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "boundary literal must lex without error");
        let ok = tokens.first().is_some_and(|t| {
            matches!(
                t.kind,
                TokenKind::IntLit { value, base, .. } if value == expected && base == exp_base
            )
        });
        kani_assert(ok, "boundary integer literal must decode accurately");
    } else {
        // u128::MAX + 1 overflows cleanly with E0001 and value 0.
        let (tokens, bag) = lex_str("340282366920938463463374607431768211456");
        let has_e0001 = has_diag_code(&bag, "E0001");
        kani_assert(has_e0001, "u128 overflow must emit E0001");
        let ok = tokens
            .first()
            .is_some_and(|t| matches!(t.kind, TokenKind::IntLit { value: 0, .. }));
        kani_assert(ok, "u128 overflow must recover with value 0");
    }
}

/// 21. Valid floating-point literals (fractional, exponents, underscores) lex cleanly.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_float_fractional_and_exponent() {
    const FLOATS: [&str; 7] = [
        "0.0",
        "3.14",
        "1_000.5_0",
        "1e10",
        "1E-5",
        "2.5e+3",
        "1e0_2",
    ];
    let idx = any_usize_below(FLOATS.len());
    if let Some(&src) = FLOATS.get(idx) {
        let (tokens, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "valid float literal must not error");
        let ok = tokens.len() == 2
            && tokens
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::FloatLit { raw } if raw == src));
        kani_assert(
            ok,
            "float literal must produce FloatLit with exact raw text",
        );
    }
}

/// 22. Malformed float exponents without digits emit `E0002` and never panic.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_float_missing_exponent_digits_error() {
    const BAD_FLOATS: [&str; 5] = ["1e", "1E", "1e+", "1e-", "1.5e_"];
    let idx = any_usize_below(BAD_FLOATS.len());
    if let Some(&src) = BAD_FLOATS.get(idx) {
        let (tokens, bag) = lex_str(src);
        let has_e0002 = has_diag_code(&bag, "E0002");
        kani_assert(has_e0002, "missing float exponent digits must emit E0002");
        kani_assert(
            tokens
                .first()
                .is_some_and(|t| matches!(t.kind, TokenKind::FloatLit { .. })),
            "malformed float must still emit FloatLit token",
        );
    }
}

/// 23. Dot after digits disambiguates floats from ranges (`0..<4`, `0...4`) and methods (`42.abs`).
#[cfg_attr(kani, kani::proof)]
fn proof_lex_number_dot_range_and_method_disambiguation() {
    let pick = any_usize_below(3);
    match pick {
        0 => {
            let (toks, bag) = lex_str("0..<4");
            kani_assert(!bag.has_errors(), "0..<4 must lex cleanly");
            let ok = toks.len() == 4
                && matches!(
                    toks.first().map(|t| &t.kind),
                    Some(TokenKind::IntLit { value: 0, .. })
                )
                && matches!(toks.get(1).map(|t| &t.kind), Some(TokenKind::DotDotLt))
                && matches!(
                    toks.get(2).map(|t| &t.kind),
                    Some(TokenKind::IntLit { value: 4, .. })
                );
            kani_assert(ok, "0..<4 must split as IntLit, DotDotLt, IntLit");
        }
        1 => {
            let (toks, bag) = lex_str("0...4");
            kani_assert(!bag.has_errors(), "0...4 must lex cleanly");
            let ok = toks.len() == 4
                && matches!(
                    toks.first().map(|t| &t.kind),
                    Some(TokenKind::IntLit { value: 0, .. })
                )
                && matches!(toks.get(1).map(|t| &t.kind), Some(TokenKind::DotDotDot))
                && matches!(
                    toks.get(2).map(|t| &t.kind),
                    Some(TokenKind::IntLit { value: 4, .. })
                );
            kani_assert(ok, "0...4 must split as IntLit, DotDotDot, IntLit");
        }
        _ => {
            let (toks, bag) = lex_str("42.abs");
            kani_assert(!bag.has_errors(), "42.abs must lex cleanly");
            let ok = toks.len() == 4
                && matches!(
                    toks.first().map(|t| &t.kind),
                    Some(TokenKind::IntLit { value: 42, .. })
                )
                && matches!(toks.get(1).map(|t| &t.kind), Some(TokenKind::Dot))
                && matches!(
                    toks.get(2).map(|t| &t.kind),
                    Some(TokenKind::Ident(s)) if s == "abs"
                );
            kani_assert(ok, "42.abs must split as IntLit, Dot, Ident");
        }
    }
}

/// 24. Underscore digit separators (interior/trailing) preserve value; leading `_` starts an Ident.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_underscore_separator_edge_cases() {
    const SEPS: [(&str, u128); 5] = [
        ("1_000_000", 1_000_000),
        ("1__2", 12),
        ("1_", 1),
        ("0x_FF_", 0xFF),
        ("0b_1_0_", 2),
    ];
    let idx = any_usize_below(SEPS.len() + 1);
    if let Some(&(src, expected)) = SEPS.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(
            !bag.has_errors(),
            "underscore separator literal must lex cleanly",
        );
        let ok = toks.first().is_some_and(
            |t| matches!(t.kind, TokenKind::IntLit { value, .. } if value == expected),
        );
        kani_assert(ok, "underscore separators must not change numeric value");
    } else {
        let (toks, bag) = lex_str("_42");
        kani_assert(!bag.has_errors(), "_42 must lex cleanly");
        let ok = toks
            .first()
            .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "_42"));
        kani_assert(ok, "leading underscore before digits must lex as Ident");
    }
}

// ============================================================================
// Section D: Strings & Comments (11 harnesses)
// ============================================================================

/// 25. `///` doc comments emit `DocComment` stripping at most one leading space; `//` and `////` skip.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_line_comment_vs_doc_comment() {
    const CASES: [(&str, Option<&str>); 6] = [
        ("// ordinary", None),
        ("//// banner", None),
        ("/// hello", Some("hello")),
        ("///  indented", Some(" indented")),
        ("///tight", Some("tight")),
        ("///", Some("")),
    ];
    let idx = any_usize_below(CASES.len());
    if let Some(&(src, expected_doc)) = CASES.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "line/doc comments must lex cleanly");
        match expected_doc {
            None => {
                kani_assert(
                    toks.len() == 1 && toks.first().is_some_and(|t| t.kind == TokenKind::Eof),
                    "ordinary/banner line comment must emit only Eof",
                );
            }
            Some(exp) => {
                let ok = toks.len() == 2
                    && toks
                        .first()
                        .is_some_and(|t| matches!(&t.kind, TokenKind::DocComment(s) if s == exp));
                kani_assert(ok, "doc comment must strip at most one leading space");
            }
        }
    }
}

/// 26. Nested `/* /* ... */ */` block comments track nesting depth cleanly up to depth 4.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_nested_block_comments_balanced_depth() {
    const NESTED: [&str; 4] = [
        "/* a */ x",
        "/* /* b */ */ x",
        "/* a /* b /* c */ d */ e */ x",
        "/* /* /* /* d */ */ */ */ x",
    ];
    let idx = any_usize_below(NESTED.len());
    if let Some(&src) = NESTED.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(
            !bag.has_errors(),
            "balanced nested block comments must not error",
        );
        let ok = toks.len() == 2
            && toks.first().is_some_and(|t| {
                matches!(&t.kind, TokenKind::Ident(s) if s == "x") && t.has_leading_whitespace
            });
        kani_assert(ok, "token after balanced block comment must be Ident(x)");
    }
}

/// 27. Unterminated nested block comments emit `E0007` and terminate cleanly at `Eof`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_nested_block_comments_unterminated() {
    const UNBALANCED: [&str; 4] = ["/*", "/* /* */", "/* /* /* */ */", "/* still open"];
    let idx = any_usize_below(UNBALANCED.len());
    if let Some(&src) = UNBALANCED.get(idx) {
        let (toks, bag) = lex_str(src);
        let has_e0007 = has_diag_code(&bag, "E0007");
        kani_assert(has_e0007, "unterminated block comment must emit E0007");
        kani_assert(
            check_lex_span_invariants(src, &toks, true),
            "unterminated block comment must still end cleanly at Eof",
        );
    }
}

/// 28. A newline inside a block comment sets `has_leading_newline` on the following token.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_block_comment_newline_sets_flag() {
    let multiline = any_bool();
    let src = if multiline {
        "/* line1\nline2 */ x"
    } else {
        "/* inline */ x"
    };
    let (toks, bag) = lex_str(src);
    kani_assert(!bag.has_errors(), "block comment must lex cleanly");
    let ok = toks
        .first()
        .is_some_and(|t| t.has_leading_whitespace && t.has_leading_newline == multiline);
    kani_assert(
        ok,
        "block comment newline flag must match presence of newline",
    );
}

/// 29. Raw string `#` delimiter matching keeps inner quotes and fewer-hash sequences verbatim.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_raw_string_hash_delimiter_matching() {
    const RAW_CASES: [(&str, &str); 4] = [
        ("#\"hello \"world\"\"#", "hello \"world\""),
        ("##\"a \"# b\"##", "a \"# b"),
        ("###\"a \"## b\"###", "a \"## b"),
        ("#\"\\n stays raw\"#", "\\n stays raw"),
    ];
    let idx = any_usize_below(RAW_CASES.len());
    if let Some(&(src, expected)) = RAW_CASES.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(
            !bag.has_errors(),
            "matched raw string must lex without errors",
        );
        let ok = toks.len() == 2
            && toks
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::StringLit(s) if s == expected));
        kani_assert(ok, "raw string content must be preserved verbatim");
    }
}

/// 30. Mismatched raw string `#` closing delimiters emit `E0003` without panicking.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_raw_string_hash_mismatch_resilience() {
    const MISMATCH: [&str; 4] = ["#\"abc\"", "##\"abc\"#", "###\"abc\"##", "#\"abc\n\"#"];
    let idx = any_usize_below(MISMATCH.len());
    if let Some(&src) = MISMATCH.get(idx) {
        let (toks, bag) = lex_str(src);
        let has_e0003 = has_diag_code(&bag, "E0003");
        kani_assert(has_e0003, "mismatched raw string must emit E0003");
        kani_assert(
            check_lex_span_invariants(src, &toks, true),
            "mismatched raw string must preserve span invariants",
        );
    }
}

/// 31. Standard and Unicode escapes decode accurately; invalid escapes emit `E0006`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_string_escapes_and_unicode_scalars() {
    const VALID: [(&str, &str); 7] = [
        ("\"\\n\"", "\n"),
        ("\"\\r\"", "\r"),
        ("\"\\t\"", "\t"),
        ("\"\\0\"", "\0"),
        ("\"\\\"\\\\\\'\"", "\"\\'"),
        ("\"\\u{41}\"", "A"),
        ("\"\\u{1F600}\"", "😀"),
    ];
    const INVALID: [&str; 5] = [
        "\"\\q\"",
        "\"\\u{}\"",
        "\"\\u{D800}\"",
        "\"\\u{110000}\"",
        "\"\\u1234\"",
    ];
    if any_bool() {
        let idx = any_usize_below(VALID.len());
        if let Some(&(src, expected)) = VALID.get(idx) {
            let (toks, bag) = lex_str(src);
            kani_assert(!bag.has_errors(), "valid escape must not error");
            let ok = toks
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::StringLit(s) if s == expected));
            kani_assert(ok, "valid escape must decode to expected string");
        }
    } else {
        let idx = any_usize_below(INVALID.len());
        if let Some(&src) = INVALID.get(idx) {
            let (toks, bag) = lex_str(src);
            let has_e0006 = has_diag_code(&bag, "E0006");
            kani_assert(has_e0006, "invalid escape must emit E0006");
            kani_assert(
                check_lex_span_invariants(src, &toks, true),
                "invalid escape must keep valid spans",
            );
        }
    }
}

/// 32. An f-string field balances nested parentheses before emitting `FieldEnd`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_string_interpolation_balanced_parens() {
    const CASES: [&str; 4] = [
        "f\"{x}\"",
        "f\"{(x)}\"",
        "f\"a{((x + 1))}b\"",
        "f\"{f(a, (b))}\"",
    ];
    let idx = any_usize_below(CASES.len());
    if let Some(&src) = CASES.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "balanced interpolation must lex cleanly");
        let starts = toks
            .iter()
            .filter(|t| t.kind == TokenKind::StringStart)
            .count();
        let ends = toks
            .iter()
            .filter(|t| t.kind == TokenKind::StringEnd)
            .count();
        let istarts = toks
            .iter()
            .filter(|t| t.kind == TokenKind::FieldStart)
            .count();
        let iends = toks
            .iter()
            .filter(|t| t.kind == TokenKind::FieldEnd)
            .count();
        kani_assert(
            starts == 1 && ends == 1 && istarts == 1 && iends == 1,
            "balanced interpolation must pair StringStart/End and FieldStart/End",
        );
        kani_assert(
            check_lex_span_invariants(src, &toks, true),
            "single-line interpolation spans must be monotonic",
        );
    }
}

/// 33. `\(` stays literal in a raw string and is an error in an ordinary one; nested strings work.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_string_interpolation_raw_and_nested_string() {
    if any_bool() {
        let (toks, bag) = lex_str("#\"\\(lit)\"#");
        kani_assert(
            !bag.has_errors(),
            "plain escape in a raw string must lex cleanly",
        );
        let literal = toks
            .iter()
            .any(|t| matches!(&t.kind, TokenKind::StringLit(s) if s == "\\(lit)"));
        kani_assert(literal, "raw string must keep `\\(lit)` literal");
        let (toks, bag) = lex_str("\"\\(x\"");
        kani_assert(
            bag.error_count() == 1 && has_diag_code(&bag, "E0014") && toks.len() == 2,
            "an unclosed parenthesis must stay inside its string and give one E0014",
        );
    } else {
        let (toks, bag) = lex_str("f\"outer {\"inner\"}\"");
        kani_assert(
            !bag.has_errors(),
            "nested string in interpolation must lex cleanly",
        );
        let has_inner = toks
            .iter()
            .any(|t| matches!(&t.kind, TokenKind::StringLit(s) if s == "inner"));
        kani_assert(
            has_inner,
            "nested string literal must lex inside interpolation",
        );
    }
}

/// 34. Unterminated strings and unterminated fields emit `E0003` without panicking.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_string_interpolation_unterminated_resilience() {
    const BAD: [&str; 5] = ["\"", "\"abc", "\"\\(", "\"\\(x", "\"\\((x)"];
    let idx = any_usize_below(BAD.len());
    if let Some(&src) = BAD.get(idx) {
        let (toks, bag) = lex_str(src);
        let has_e0003 = has_diag_code(&bag, "E0003");
        kani_assert(has_e0003, "unterminated string/interp must emit E0003");
        kani_assert(
            check_lex_span_invariants(src, &toks, true),
            "unterminated single-line string must preserve spans",
        );
    }
}

/// 35. Multiline `"""..."""` strips closing delimiter indentation and diagnoses E0004/E0005.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_multiline_string_indentation_stripping() {
    let pick = any_usize_below(4);
    match pick {
        0 => {
            let src = "\"\"\"\n    line1\n      line2\n\n    \"\"\"";
            let (toks, bag) = lex_str(src);
            kani_assert(
                !bag.has_errors(),
                "well-indented multiline string must lex cleanly",
            );
            let ok = toks.first().is_some_and(
                |t| matches!(&t.kind, TokenKind::StringLit(s) if s == "line1\n  line2\n"),
            );
            kani_assert(
                ok,
                "multiline indentation stripping must preserve relative indent",
            );
        }
        1 => {
            let src = "\"\"\"\n  a\\\n  b\n  \"\"\"";
            let (toks, bag) = lex_str(src);
            kani_assert(!bag.has_errors(), "line continuation must lex cleanly");
            let ok = toks
                .first()
                .is_some_and(|t| matches!(&t.kind, TokenKind::StringLit(s) if s == "ab"));
            kani_assert(ok, "backslash line continuation must join lines");
        }
        2 => {
            let src = "\"\"\"inline\n\"\"\"";
            let (_toks, bag) = lex_str(src);
            kani_assert(
                has_diag_code(&bag, "E0004"),
                "missing newline after opening triple-quote must emit E0004",
            );
        }
        _ => {
            let src = "\"\"\"\n  under\n    \"\"\"";
            let (_toks, bag) = lex_str(src);
            kani_assert(
                has_diag_code(&bag, "E0005"),
                "under-indented multiline line must emit E0005",
            );
        }
    }
}

// ============================================================================
// Section E: Operators, Punctuation & Newline Virtual Semicolons (9 harnesses)
// ============================================================================

/// 36. Wrapping ops `&+`, `&-`, `&*` disambiguate cleanly from `&` and `&&`.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_wrapping_and_amp_operators() {
    const OPS: [(&str, TokenKind); 5] = [
        ("&+", TokenKind::AmpPlus),
        ("&-", TokenKind::AmpMinus),
        ("&*", TokenKind::AmpStar),
        ("&&", TokenKind::AmpAmp),
        ("&", TokenKind::Amp),
    ];
    let idx = any_usize_below(OPS.len());
    if let Some((src, expected)) = OPS.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "amp operator must lex cleanly");
        let ok = toks.len() == 2 && toks.first().is_some_and(|t| &t.kind == expected);
        kani_assert(ok, "amp/wrapping operator must match longest token");
    }
}

/// 37. `?.`, `??`, `?` and adjacent `???` follow strict longest-match lexing.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_question_operators() {
    let pick = any_usize_below(4);
    match pick {
        0 => {
            let (toks, bag) = lex_str("?.");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks
                        .first()
                        .is_some_and(|t| t.kind == TokenKind::QuestionDot),
                "`?.` must lex to QuestionDot",
            );
        }
        1 => {
            let (toks, bag) = lex_str("??");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks
                        .first()
                        .is_some_and(|t| t.kind == TokenKind::QuestionQuestion),
                "`??` must lex to QuestionQuestion",
            );
        }
        2 => {
            let (toks, bag) = lex_str("?");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks.first().is_some_and(|t| t.kind == TokenKind::Question),
                "`?` must lex to Question",
            );
        }
        _ => {
            let (toks, bag) = lex_str("???");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 3
                    && toks
                        .first()
                        .is_some_and(|t| t.kind == TokenKind::QuestionQuestion)
                    && toks.get(1).is_some_and(|t| t.kind == TokenKind::Question),
                "`???` must split as QuestionQuestion + Question",
            );
        }
    }
}

/// 38. Range and dot operators (`..<`, `...`, `.`, `..`, `....`) obey longest-match rules.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_dot_and_range_operators() {
    let pick = any_usize_below(5);
    match pick {
        0 => {
            let (toks, bag) = lex_str("..<");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks.first().is_some_and(|t| t.kind == TokenKind::DotDotLt),
                "`..<` must lex to DotDotLt",
            );
        }
        1 => {
            let (toks, bag) = lex_str("...");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks.first().is_some_and(|t| t.kind == TokenKind::DotDotDot),
                "`...` must lex to DotDotDot",
            );
        }
        2 => {
            let (toks, bag) = lex_str(".");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 2
                    && toks.first().is_some_and(|t| t.kind == TokenKind::Dot),
                "`.` must lex to Dot",
            );
        }
        3 => {
            let (toks, bag) = lex_str("..");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 3
                    && toks.first().is_some_and(|t| t.kind == TokenKind::Dot)
                    && toks.get(1).is_some_and(|t| t.kind == TokenKind::Dot),
                "`..` must lex to [Dot, Dot]",
            );
        }
        _ => {
            let (toks, bag) = lex_str("....");
            kani_assert(
                !bag.has_errors()
                    && toks.len() == 3
                    && toks.first().is_some_and(|t| t.kind == TokenKind::DotDotDot)
                    && toks.get(1).is_some_and(|t| t.kind == TokenKind::Dot),
                "`....` must lex to [DotDotDot, Dot]",
            );
        }
    }
}

/// 39. Arrows, comparisons, and shifts (`->`, `=>`, `>=`, `>>`, `<=`, `<<`, `==`, `!=`).
#[cfg_attr(kani, kani::proof)]
fn proof_lex_arrows_comparisons_and_shifts() {
    const OPS: [(&str, TokenKind); 11] = [
        ("->", TokenKind::Arrow),
        ("=>", TokenKind::FatArrow),
        (">=", TokenKind::GtEq),
        (">>", TokenKind::GtGt),
        ("<=", TokenKind::LtEq),
        ("<<", TokenKind::LtLt),
        ("==", TokenKind::EqEq),
        ("!=", TokenKind::BangEq),
        ("<", TokenKind::Lt),
        (">", TokenKind::Gt),
        ("=", TokenKind::Eq),
    ];
    let idx = any_usize_below(OPS.len());
    if let Some((src, expected)) = OPS.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "arrow/comparison/shift must lex cleanly");
        let ok = toks.len() == 2 && toks.first().is_some_and(|t| &t.kind == expected);
        kani_assert(ok, "arrow/comparison/shift must match exact TokenKind");
    }
}

/// 40. Compound assignments and bitwise/logical punctuation (`+=`, `-=`, `*=`, `/=`, `%=`, `||`, `|`, `^`, `~`, `!`).
#[cfg_attr(kani, kani::proof)]
fn proof_lex_compound_assignments_and_pipes() {
    const OPS: [(&str, TokenKind); 10] = [
        ("+=", TokenKind::PlusEq),
        ("-=", TokenKind::MinusEq),
        ("*=", TokenKind::StarEq),
        ("/=", TokenKind::SlashEq),
        ("%=", TokenKind::PercentEq),
        ("||", TokenKind::PipePipe),
        ("|", TokenKind::Pipe),
        ("^", TokenKind::Caret),
        ("~", TokenKind::Tilde),
        ("!", TokenKind::Bang),
    ];
    let idx = any_usize_below(OPS.len());
    if let Some((src, expected)) = OPS.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "compound/pipe operator must lex cleanly");
        let ok = toks.len() == 2 && toks.first().is_some_and(|t| &t.kind == expected);
        kani_assert(ok, "compound/pipe operator must match exact TokenKind");
    }
}

/// 41. All single-char delimiters and standalone `#` (not followed by `"`) lex cleanly.
#[cfg_attr(kani, kani::proof)]
fn proof_lex_delimiters_and_standalone_hash() {
    const DELIMS: [(&str, TokenKind); 12] = [
        ("(", TokenKind::LParen),
        (")", TokenKind::RParen),
        ("[", TokenKind::LBracket),
        ("]", TokenKind::RBracket),
        ("{", TokenKind::LBrace),
        ("}", TokenKind::RBrace),
        (":", TokenKind::Colon),
        (",", TokenKind::Comma),
        (";", TokenKind::Semi),
        ("@", TokenKind::At),
        ("#", TokenKind::Hash),
        ("#if", TokenKind::Hash),
    ];
    let idx = any_usize_below(DELIMS.len());
    if let Some((src, expected)) = DELIMS.get(idx) {
        let (toks, bag) = lex_str(src);
        kani_assert(!bag.has_errors(), "delimiter must lex cleanly");
        kani_assert(
            toks.first().is_some_and(|t| &t.kind == expected),
            "delimiter must produce exact TokenKind",
        );
    }
}

/// 42. Any positive grouping depth suppresses `newline_terminates_stmt`.
#[cfg_attr(kani, kani::proof)]
fn proof_newline_grouping_depth_suppresses_virtual_semi() {
    let depth = any_usize_below(8).saturating_add(1);
    let prev = TokenKind::Ident("a".to_string());
    let next = TokenKind::Ident("b".to_string());
    kani_assert(
        !newline_terminates_stmt(&prev, &next, depth),
        "positive grouping depth must always suppress statement termination",
    );
    kani_assert(
        newline_terminates_stmt(&prev, &next, 0),
        "depth 0 between two identifiers must terminate statement",
    );
}

/// 43. Trailing and leading continuation tokens suppress virtual semicolons at depth 0.
#[cfg_attr(kani, kani::proof)]
fn proof_newline_continuation_rules() {
    const TRAILING: [TokenKind; 10] = [
        TokenKind::Plus,
        TokenKind::AmpPlus,
        TokenKind::Arrow,
        TokenKind::FatArrow,
        TokenKind::Comma,
        TokenKind::Colon,
        TokenKind::Dot,
        TokenKind::QuestionDot,
        TokenKind::Eq,
        TokenKind::AmpAmp,
    ];
    const LEADING: [TokenKind; 8] = [
        TokenKind::Dot,
        TokenKind::QuestionDot,
        TokenKind::Kw(Keyword::Where),
        TokenKind::Arrow,
        TokenKind::RParen,
        TokenKind::RBracket,
        TokenKind::RBrace,
        TokenKind::Eof,
    ];
    let ident = TokenKind::Ident("x".to_string());
    let ti = any_usize_below(TRAILING.len());
    if let Some(t) = TRAILING.get(ti) {
        kani_assert(is_trailing_continuation(t), "must be trailing continuation");
        kani_assert(
            !newline_terminates_stmt(t, &ident, 0),
            "trailing continuation must suppress VirtualSemi",
        );
    }
    let li = any_usize_below(LEADING.len());
    if let Some(l) = LEADING.get(li) {
        kani_assert(is_leading_continuation(l), "must be leading continuation");
        kani_assert(
            !newline_terminates_stmt(&ident, l, 0),
            "leading continuation must suppress VirtualSemi",
        );
    }
}

/// 44. `insert_virtual_semicolons` saturates depth on unmatched `)`/`]` and preserves all tokens.
#[cfg_attr(kani, kani::proof)]
fn proof_insert_virtual_semicolons_depth_saturation_and_preservation() {
    const SAMPLES: [&str; 4] = ["a\nb", "(a\nb)\nc", "))\na\nb", "a +\nb\nc"];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        let (orig, _bag) = lex_str(src);
        let orig_non_vs: Vec<TokenKind> = orig.iter().map(|t| t.kind.clone()).collect();
        let with_vs = insert_virtual_semicolons(orig);
        let stripped: Vec<TokenKind> = with_vs
            .iter()
            .filter(|t| t.kind != TokenKind::VirtualSemi)
            .map(|t| t.kind.clone())
            .collect();
        kani_assert(
            orig_non_vs == stripped,
            "insert_virtual_semicolons must preserve every original token in order",
        );
        let all_vs_zero_width = with_vs
            .iter()
            .filter(|t| t.kind == TokenKind::VirtualSemi)
            .all(|t| t.span.start == t.span.end);
        kani_assert(
            all_vs_zero_width,
            "every VirtualSemi must have a zero-width span",
        );
    }
}

// ============================================================================
// Section F: Parser Totality & Structural Constructs (6 harnesses)
// ============================================================================

/// 45. `parse_source` on arbitrary valid UTF-8 up to 4 bytes never panics and always terminates.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_arbitrary_utf8_4_totality() {
    let bytes: [u8; 4] = any_bytes();
    let len = any_usize_below(5);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId(0), src, &mut bag);
        kani_assert(ast.file == FileId(0), "parsed AST must retain file id");
        kani_assert(
            (ast.span.start.0 as usize) <= (ast.span.end.0 as usize)
                && (ast.span.end.0 as usize) <= src.len(),
            "parsed SourceFile span must lie within source bounds",
        );
    }
}

/// 46. `parse_source` on arbitrary 6-byte syntax-heavy ASCII token soup never panics or loops.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_arbitrary_ascii_6_totality() {
    const ALPHABET: [u8; 20] = [
        b'{', b'}', b'(', b')', b'[', b']', b'<', b'>', b':', b';', b',', b'.', b'?', b'=', b'+',
        b'-', b'#', b'"', b'a', b'\n',
    ];
    let len = any_usize_below(7);
    let mut buf = [b'a'; 6];
    let mut i = 0;
    while i < len {
        let pick = any_usize_below(ALPHABET.len());
        if let (Some(slot), Some(&b)) = (buf.get_mut(i), ALPHABET.get(pick)) {
            *slot = b;
        }
        i += 1;
    }
    if let Some(slice) = buf.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId(0), src, &mut bag);
        kani_assert(ast.file == FileId(0), "SourceFile must preserve FileId");
        kani_assert(
            (ast.span.end.0 as usize) <= src.len(),
            "SourceFile end must stay within source length",
        );
    }
}

/// 47. Malformed braces, parens, trailing operators, and truncated decls recover without panic.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_malformed_delimiters_and_trailing_ops() {
    const MALFORMED: [&str; 8] = [
        "func f( { }",
        "}}})))",
        "func f() { let x = 1 + }",
        "func f() { match x { case } }",
        "struct S { let x: }",
        "func f() { par let = }",
        "func f() { guard let x else }",
        "func f() { scoped { }",
    ];
    let idx = any_usize_below(MALFORMED.len());
    if let Some(&src) = MALFORMED.get(idx) {
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId(0), src, &mut bag);
        kani_assert(
            bag.has_errors(),
            "malformed input must emit parse diagnostics",
        );
        kani_assert(ast.file == FileId(0), "recovered AST must retain FileId");
    }
}

/// 48. Valid top-level declarations (func, struct, class, enum, trait, impl, nested generics `>>`).
#[cfg_attr(kani, kani::proof)]
fn proof_parse_valid_declarations_zero_errors() {
    const VALID: [&str; 6] = [
        "pub struct Point: Encode, Debug { pub let x: Int = 0\n pub let y: Int = 0 }",
        "class Box { weak var parent: Box?\n var value: Int }\nimpl Box { init() { self.parent = nil\n self.value = 0 } }",
        "enum State { case idle\n case running(Int) }",
        "trait Seq { associatedtype Item\n func head() -> Item }",
        "impl Seq for List { func head() -> Int { return 0 } }",
        "func wrap(_ x: Result<Int, Box<String>>) -> Result<Int, Box<String>> { return x }",
    ];
    let idx = any_usize_below(VALID.len());
    if let Some(&src) = VALID.get(idx) {
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId(0), src, &mut bag);
        kani_assert(
            !bag.has_errors(),
            "valid declaration must parse with zero errors",
        );
        kani_assert(
            !ast.decls.is_empty(),
            "valid declaration must produce at least one decl",
        );
    }
}

/// 49. Valid control flow (`par let`, `guard let`, `match`, nested closures, `scoped ... onExit:`).
#[cfg_attr(kani, kani::proof)]
fn proof_parse_control_flow_and_closures_zero_errors() {
    const VALID: [&str; 6] = [
        "func f() -> Result<Int, Error> {\n par let a = work()?\n par let b = work()?\n return .ok(a &+ b)\n}",
        "func f(_ x: Int?) -> Int {\n guard let x else { return 0 }\n return x\n}",
        "func f(_ x: Int) -> Int {\n return match x {\n case 0 => 1\n case _ => x\n }\n}",
        "func f() {\n let c = { x in { y in x + y } }\n print(c)\n}",
        "func f() {\n scoped {\n work()\n } onExit: {\n done()\n }\n}",
        "func f() -> Result<String, Error> {\n let name = (fetchUser()?).name\n return .ok(name)\n}",
    ];
    let idx = any_usize_below(VALID.len());
    if let Some(&src) = VALID.get(idx) {
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId(0), src, &mut bag);
        kani_assert(
            !bag.has_errors(),
            "valid control-flow program must parse cleanly",
        );
        kani_assert(
            ast.decls.len() == 1,
            "each sample has exactly one func decl",
        );
    }
}

/// 50. `parse_with_target` respects `#if` filtering before parsing and preserves valid spans.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_with_target_cond_compile_integration() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);
    let src = "#if os(macOS)\nfunc macOnly() -> Int { return 1 }\n#else\nfunc linuxOnly() -> Int { return 2 }\n#endif\n";
    let mut bag = DiagnosticBag::new();
    let ast = parse_with_target(FileId(0), src, env, &mut bag);
    kani_assert(
        !bag.has_errors(),
        "conditional declaration must parse cleanly",
    );
    kani_assert(
        ast.decls.len() == 1,
        "exactly one platform declaration must survive preprocessing",
    );
    kani_assert(
        (ast.span.start.0 as usize) <= (ast.span.end.0 as usize)
            && (ast.span.end.0 as usize) <= src.len(),
        "parsed span must be bounded by source len",
    );
}

// ============================================================================
// Section G: `#if` Conditional Compilation Algebraic Laws & Diagnostics (6 harnesses)
// ============================================================================

/// 51. `os(...)` and `arch(...)` predicates match the exact 4-point `TargetEnv` truth table.
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_os_arch_truth_table() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);

    let (is_mac, ok1) = eval_cond_active("os(macOS)", env);
    let (is_lin, ok2) = eval_cond_active("os(Linux)", env);
    let (is_arm, ok3) = eval_cond_active("arch(arm64)", env);
    let (is_x64, ok4) = eval_cond_active("arch(x64)", env);
    let (is_legacy_x64, ok5) = eval_cond_active("arch(x86_64)", env);
    kani_assert(is_legacy_x64 == is_x64, "x64 aliases agree");

    kani_assert(
        ok1 && ok2 && ok3 && ok4 && ok5,
        "valid predicates must evaluate without errors",
    );
    kani_assert(is_mac == (os_idx == 0), "os(macOS) must match macOS env");
    kani_assert(is_lin == (os_idx == 1), "os(Linux) must match Linux env");
    kani_assert(
        is_arm == (arch_idx == 0),
        "arch(arm64) must match arm64 env",
    );
    kani_assert(is_x64 == (arch_idx == 1), "arch(x64) must match x64 env");
    kani_assert(
        is_mac ^ is_lin,
        "macOS and Linux must partition supported OS targets",
    );
    kani_assert(
        is_arm ^ is_x64,
        "arm64 and x64 must partition supported arch targets",
    );
}

/// 52. Boolean negation involution (`!!P == P`) and complement (`P || !P == true`, `P && !P == false`).
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_negation_and_complement_laws() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);

    let (p, ok_p) = eval_cond_active("os(macOS)", env);
    let (not_p, ok_np) = eval_cond_active("!os(macOS)", env);
    let (not_not_p, ok_nnp) = eval_cond_active("!!os(macOS)", env);
    let (taut, ok_t) = eval_cond_active("os(macOS) || !os(macOS)", env);
    let (contra, ok_c) = eval_cond_active("os(macOS) && !os(macOS)", env);

    kani_assert(
        ok_p && ok_np && ok_nnp && ok_t && ok_c,
        "negation/complement expressions must evaluate cleanly",
    );
    kani_assert(not_p != p, "!P must negate P");
    kani_assert(not_not_p == p, "!!P must equal P");
    kani_assert(taut, "P || !P must always be true");
    kani_assert(!contra, "P && !P must always be false");
}

/// 53. De Morgan's laws and commutativity hold across every symbolic `(os, arch)` environment.
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_de_morgan_and_commutativity() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);

    let (dm1_lhs, ok1) = eval_cond_active("!(os(macOS) && arch(arm64))", env);
    let (dm1_rhs, ok2) = eval_cond_active("!os(macOS) || !arch(arm64)", env);
    let (dm2_lhs, ok3) = eval_cond_active("!(os(macOS) || arch(arm64))", env);
    let (dm2_rhs, ok4) = eval_cond_active("!os(macOS) && !arch(arm64)", env);
    let (and_ab, ok5) = eval_cond_active("os(macOS) && arch(arm64)", env);
    let (and_ba, ok6) = eval_cond_active("arch(arm64) && os(macOS)", env);
    let (or_ab, ok7) = eval_cond_active("os(macOS) || arch(arm64)", env);
    let (or_ba, ok8) = eval_cond_active("arch(arm64) || os(macOS)", env);

    kani_assert(
        ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8,
        "De Morgan and commutativity expressions must evaluate cleanly",
    );
    kani_assert(dm1_lhs == dm1_rhs, "!(P && Q) must equal (!P || !Q)");
    kani_assert(dm2_lhs == dm2_rhs, "!(P || Q) must equal (!P && !Q)");
    kani_assert(and_ab == and_ba, "&& must be commutative");
    kani_assert(or_ab == or_ba, "|| must be commutative");
}

/// 54. Operator precedence (`!` binds tighter than `&&`, which binds tighter than `||`).
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_operator_precedence() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);

    let (unparen_not, ok1) = eval_cond_active("!os(macOS) || arch(arm64)", env);
    let (paren_not, ok2) = eval_cond_active("(!os(macOS)) || arch(arm64)", env);
    let (unparen_or_and, ok3) = eval_cond_active("os(macOS) || os(Linux) && arch(arm64)", env);
    let (paren_or_and, ok4) = eval_cond_active("os(macOS) || (os(Linux) && arch(arm64))", env);

    kani_assert(
        ok1 && ok2 && ok3 && ok4,
        "precedence checks must evaluate cleanly",
    );
    kani_assert(
        unparen_not == paren_not,
        "`!P || Q` must parse as `(!P) || Q`",
    );
    kani_assert(
        unparen_or_and == paren_or_and,
        "`P || Q && R` must parse as `P || (Q && R)`",
    );
}

/// 55. `#if`/`#elseif`/`#else`/`#endif` activates exactly one branch; nested `#if` respects outer inactivity.
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_branch_mutual_exclusion_and_nesting() {
    let os_idx = any_usize_below(2);
    let arch_idx = any_usize_below(2);
    let env = make_target(os_idx, arch_idx);

    let chain = "\
#if os(macOS) && arch(arm64)
branch_a
#elseif os(Linux)
branch_b
#else
branch_c
#endif
";
    let mut bag = DiagnosticBag::new();
    let toks = preprocess(lex(FileId(0), chain, &mut bag), env, &mut bag);
    kani_assert(!bag.has_errors(), "chain must preprocess cleanly");
    let count_a = toks
        .iter()
        .filter(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "branch_a"))
        .count();
    let count_b = toks
        .iter()
        .filter(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "branch_b"))
        .count();
    let count_c = toks
        .iter()
        .filter(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "branch_c"))
        .count();
    kani_assert(
        count_a + count_b + count_c == 1,
        "if/elseif/else must activate exactly one branch",
    );

    // Nested `#if` inside an always-false outer branch must never activate.
    let nested = "\
#if os(macOS) && !os(macOS)
#if os(macOS) || os(Linux)
leaked_inner
#endif
#endif
";
    let mut bag2 = DiagnosticBag::new();
    let toks2 = preprocess(lex(FileId(0), nested, &mut bag2), env, &mut bag2);
    kani_assert(
        !bag2.has_errors(),
        "nested inactive `#if` must preprocess cleanly",
    );
    let leaked = toks2
        .iter()
        .any(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "leaked_inner"));
    kani_assert(
        !leaked,
        "inner `#if` inside inactive outer `#if` must never leak tokens",
    );
}

/// 56. Unknown predicates/targets and malformed/unclosed `#if` directives emit diagnostics and preserve `Eof`.
#[cfg_attr(kani, kani::proof)]
fn proof_cond_compile_unknown_and_malformed_diagnostics() {
    const BAD_CONDS: [&str; 10] = [
        "#if foo(bar)\nx\n#endif\n",
        "#if os(Windows)\nx\n#endif\n",
        "#if arch(riscv64)\nx\n#endif\n",
        "#if\nx\n#endif\n",
        "#if os(macOS\nx\n#endif\n",
        "#if os(macOS)\nx\n",
        "#else\nx\n#endif\n",
        "#elseif os(macOS)\nx\n#endif\n",
        "#endif\n",
        "#if os(macOS)\na\n#else\nb\n#else\nc\n#endif\n",
    ];
    let idx = any_usize_below(BAD_CONDS.len());
    if let Some(&src) = BAD_CONDS.get(idx) {
        let mut bag = DiagnosticBag::new();
        let toks = preprocess(
            lex(FileId(0), src, &mut bag),
            TargetEnv::new("macOS", "arm64"),
            &mut bag,
        );
        kani_assert(
            bag.has_errors(),
            "invalid `#if` directive must emit a diagnostic",
        );
        kani_assert(
            toks.last().is_some_and(|t| t.kind == TokenKind::Eof),
            "preprocessed stream must always end with Eof",
        );
    }
}

// ============================================================================
// Concrete smoke test (runs under `cargo test` AND `cargo +nightly miri test`)
// ============================================================================

#[cfg(test)]
mod smoke_tests {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        // Under Miri run 1 fast pass across all 56 harnesses; under native cargo test
        // sweep steps 0..12 so every branch and table entry is exercised.
        let steps = if cfg!(miri) { 1 } else { 12 };
        for step in 0..steps {
            SMOKE_STEP.store(step, core::sync::atomic::Ordering::Relaxed);
            proof_lex_empty_and_whitespace_eof();
            proof_lex_arbitrary_utf8_4_totality_and_span_bounds();
            proof_lex_arbitrary_utf8_6_totality_and_span_bounds();
            proof_lex_arbitrary_ascii_8_totality_and_span_bounds();
            proof_lex_all_spans_monotonic_non_overlapping();
            proof_lex_multiline_interp_spans_and_multibyte_e0005_boundary();
            proof_lex_leading_whitespace_and_newline_flags();
            proof_lex_unknown_ascii_chars_emit_e0000();
            proof_lex_multibyte_utf8_identifiers_and_strings();
            proof_keyword_parse_as_str_bijection();
            proof_keyword_lex_exact_token_all();
            proof_forbidden_keywords_lex_strictly_as_ident();
            proof_keyword_case_sensitivity();
            proof_keyword_prefix_not_split();
            proof_underscore_alone_vs_ident_prefix();
            proof_lex_decimal_int_exact_value();
            proof_lex_hex_int_prefix_and_case();
            proof_lex_binary_int_prefix_and_underscores();
            proof_lex_octal_int_prefix_and_underscores();
            proof_lex_based_int_invalid_and_missing_digits();
            proof_lex_64bit_and_128bit_boundaries();
            proof_lex_float_fractional_and_exponent();
            proof_lex_float_missing_exponent_digits_error();
            proof_lex_number_dot_range_and_method_disambiguation();
            proof_lex_underscore_separator_edge_cases();
            proof_lex_line_comment_vs_doc_comment();
            proof_lex_nested_block_comments_balanced_depth();
            proof_lex_nested_block_comments_unterminated();
            proof_lex_block_comment_newline_sets_flag();
            proof_lex_raw_string_hash_delimiter_matching();
            proof_lex_raw_string_hash_mismatch_resilience();
            proof_lex_string_escapes_and_unicode_scalars();
            proof_lex_string_interpolation_balanced_parens();
            proof_lex_string_interpolation_raw_and_nested_string();
            proof_lex_string_interpolation_unterminated_resilience();
            proof_lex_multiline_string_indentation_stripping();
            proof_lex_wrapping_and_amp_operators();
            proof_lex_question_operators();
            proof_lex_dot_and_range_operators();
            proof_lex_arrows_comparisons_and_shifts();
            proof_lex_compound_assignments_and_pipes();
            proof_lex_delimiters_and_standalone_hash();
            proof_newline_grouping_depth_suppresses_virtual_semi();
            proof_newline_continuation_rules();
            proof_insert_virtual_semicolons_depth_saturation_and_preservation();
            proof_parse_arbitrary_utf8_4_totality();
            proof_parse_arbitrary_ascii_6_totality();
            proof_parse_malformed_delimiters_and_trailing_ops();
            proof_parse_valid_declarations_zero_errors();
            proof_parse_control_flow_and_closures_zero_errors();
            proof_parse_with_target_cond_compile_integration();
            proof_cond_compile_os_arch_truth_table();
            proof_cond_compile_negation_and_complement_laws();
            proof_cond_compile_de_morgan_and_commutativity();
            proof_cond_compile_operator_precedence();
            proof_cond_compile_branch_mutual_exclusion_and_nesting();
            proof_cond_compile_unknown_and_malformed_diagnostics();
        }
        SMOKE_STEP.store(0, core::sync::atomic::Ordering::Relaxed);

        // Exhaustive concrete sweep across all keywords and all forbidden words.
        for &kw in &ALL_KEYWORDS {
            assert_eq!(Keyword::parse(kw.as_str()), Some(kw));
            let (toks, bag) = lex_str(kw.as_str());
            assert!(!bag.has_errors());
            assert_eq!(toks.len(), 2);
            assert!(toks.first().is_some_and(|t| t.kind == TokenKind::Kw(kw)));
        }
        for &word in &FORBIDDEN_KEYWORDS {
            assert_eq!(Keyword::parse(word), None);
            let (toks, bag) = lex_str(word);
            assert!(!bag.has_errors());
            assert!(
                toks.first()
                    .is_some_and(|t| matches!(&t.kind, TokenKind::Ident(s) if s == word))
            );
        }

        // Exhaustive concrete sweep across all 4 (os, arch) TargetEnv combinations.
        for os_idx in 0..2 {
            for arch_idx in 0..2 {
                let env = make_target(os_idx, arch_idx);
                let (dm_l, ok_l) = eval_cond_active("!(os(macOS) && arch(arm64))", env);
                let (dm_r, ok_r) = eval_cond_active("!os(macOS) || !arch(arm64)", env);
                assert!(ok_l && ok_r && dm_l == dm_r);
            }
        }
    }
}
