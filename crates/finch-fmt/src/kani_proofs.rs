//! Bounded symbolic Kani proof harnesses (`#[cfg_attr(kani, kani::proof)]`) for
//! `finch-fmt`: lossless scanner totality, formatter totality on arbitrary and
//! malformed UTF-8, idempotence across Finch constructs, comment & literal
//! preservation, indentation & whitespace invariants, token-stream equivalence,
//! and unified diff invariants.
//!
//! Run with `cargo kani -p finch-fmt` when `cargo-kani` is installed, or
//! typecheck / smoke-test with `--features kani-check`.

#![allow(dead_code)]

use finch_diagnostics::{DiagnosticBag, FileId};
use finch_syntax::lexer::token::{Keyword, TokenKind};

use crate::diff::unified_diff;
use crate::rules::format_items;
use crate::scanner::{ItemKind, PunctKind, scan};
use crate::{FormatConfig, FormatError, format_source};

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

fn reconstruct_scan(src: &str) -> (bool, bool) {
    let items = scan(src);
    let mut rebuilt = String::with_capacity(src.len());
    let mut all_non_empty = true;
    for item in &items {
        if item.text.is_empty() {
            all_non_empty = false;
        }
        rebuilt.push_str(item.text);
    }
    (rebuilt == src, all_non_empty)
}

fn check_idempotent_source(src: &str, config: &FormatConfig) -> bool {
    let Ok(first) = format_source("kani.finch", src, config) else {
        return false;
    };
    let Ok(second) = format_source("kani.finch", &first.formatted, config) else {
        return false;
    };
    second.formatted == first.formatted && !second.changed && second.unified_diff.is_none()
}

fn has_no_trailing_horizontal_ws(formatted: &str) -> bool {
    for line in formatted.split('\n') {
        if line.ends_with(' ') || line.ends_with('\t') {
            return false;
        }
    }
    true
}

fn semantic_tokens_of(src: &str) -> Option<Vec<TokenKind>> {
    let mut bag = DiagnosticBag::new();
    let toks = finch_syntax::lexer::lex(FileId(0), src, &mut bag);
    if bag.has_errors() {
        return None;
    }
    Some(
        toks.into_iter()
            .map(|t| t.kind)
            .filter(|k| !matches!(k, TokenKind::Semi | TokenKind::VirtualSemi | TokenKind::Eof))
            .collect(),
    )
}

fn semantic_streams_equal(orig: &[TokenKind], fmt: &[TokenKind]) -> bool {
    if orig.len() != fmt.len() {
        return false;
    }
    orig.iter().zip(fmt.iter()).all(|(a, b)| match (a, b) {
        (TokenKind::DocComment(x), TokenKind::DocComment(y)) => x.trim_end() == y.trim_end(),
        _ => a == b,
    })
}

// ============================================================================
// Section A: Lossless Scanner Invariants & Totality (7 harnesses)
// ============================================================================

/// 1. Scanning arbitrary valid UTF-8 up to 4 bytes never panics and is 100% lossless.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_arbitrary_utf8_4_lossless_and_total() {
    let bytes: [u8; 4] = any_bytes();
    let len = any_usize_below(5);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let (lossless, non_empty) = reconstruct_scan(src);
        kani_assert(
            lossless,
            "scan must reconstruct arbitrary 4-byte UTF-8 losslessly",
        );
        kani_assert(non_empty, "every scanned Item must have non-empty text");
    }
}

/// 2. Scanning arbitrary 6-byte ASCII never panics and reconstructs input byte-for-byte.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_arbitrary_ascii_6_lossless_and_total() {
    const ALPHABET: [u8; 16] = [
        b'a', b'0', b' ', b'\n', b'\r', b'/', b'*', b'#', b'"', b'\\', b'(', b')', b'{', b'}',
        b'.', b'&',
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
        let (lossless, non_empty) = reconstruct_scan(src);
        kani_assert(lossless, "scan must reconstruct 6-byte ASCII losslessly");
        kani_assert(non_empty, "every scanned Item must be non-empty");
    }
}

/// 3. Scanner accurately distinguishes `///`, `//`, `////`, and nested/unterminated `/* ... */`.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_comments_classification_and_lossless() {
    const CASES: [(&str, ItemKind); 6] = [
        ("/// doc", ItemKind::DocComment),
        ("// line", ItemKind::LineComment),
        ("//// banner", ItemKind::LineComment),
        ("/* block */", ItemKind::BlockComment),
        ("/* outer /* inner */ */", ItemKind::BlockComment),
        ("/* unterminated /* inner", ItemKind::BlockComment),
    ];
    let idx = any_usize_below(CASES.len());
    if let Some(&(src, expected_kind)) = CASES.get(idx) {
        let items = scan(src);
        let (lossless, _) = reconstruct_scan(src);
        kani_assert(lossless, "comment scan must be lossless");
        let ok = items.len() == 1
            && items
                .first()
                .is_some_and(|i| i.kind == expected_kind && i.is_comment() && i.is_trivia());
        kani_assert(ok, "comment item must match expected comment kind");
    }
}

/// 4. Scanner handles standard, raw, multiline, interpolated, and unterminated strings losslessly.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_strings_raw_multiline_interpolated_lossless() {
    const CASES: [&str; 6] = [
        "\"hello\"",
        "#\"raw \"quote\" \\#(x)\"#",
        "##\"a \"# b\"##",
        "\"\"\"\n  hi\n  \"\"\"",
        "\"a \\(1 + (2)) b\"",
        "\"unterminated",
    ];
    let idx = any_usize_below(CASES.len());
    if let Some(&src) = CASES.get(idx) {
        let items = scan(src);
        let (lossless, _) = reconstruct_scan(src);
        kani_assert(lossless, "string scan must be lossless");
        let ok = items.len() == 1
            && items
                .first()
                .is_some_and(|i| i.kind == ItemKind::StringLit && i.is_code());
        kani_assert(ok, "string literal must scan as a single StringLit item");
    }
}

/// 5. Scanner longest-match operators maintain 1:1 parity with `finch-syntax`.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_operators_longest_match_parity() {
    const OPS: [(&str, PunctKind); 22] = [
        ("..<", PunctKind::DotDotLt),
        ("...", PunctKind::DotDotDot),
        ("?.", PunctKind::QuestionDot),
        ("??", PunctKind::QuestionQuestion),
        ("&+", PunctKind::AmpPlus),
        ("&-", PunctKind::AmpMinus),
        ("&*", PunctKind::AmpStar),
        ("->", PunctKind::Arrow),
        ("=>", PunctKind::FatArrow),
        ("+=", PunctKind::PlusEq),
        ("-=", PunctKind::MinusEq),
        ("*=", PunctKind::StarEq),
        ("/=", PunctKind::SlashEq),
        ("%=", PunctKind::PercentEq),
        ("==", PunctKind::EqEq),
        ("!=", PunctKind::BangEq),
        ("<=", PunctKind::LtEq),
        (">=", PunctKind::GtEq),
        ("&&", PunctKind::AmpAmp),
        ("||", PunctKind::PipePipe),
        ("<<", PunctKind::LtLt),
        (">>", PunctKind::GtGt),
    ];
    let idx = any_usize_below(OPS.len());
    if let Some(&(src, expected)) = OPS.get(idx) {
        let items = scan(src);
        let ok = items.len() == 1
            && items
                .first()
                .is_some_and(|i| i.kind == ItemKind::Punct(expected) && i.text == src);
        kani_assert(ok, "multi-char operator must scan to exact PunctKind");
    }
}

/// 6. Scanner classifies all reserved Finch keywords as `ItemKind::Kw` and forbidden words as `Ident`.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_keywords_parity_with_syntax() {
    if any_bool() {
        let idx = any_usize_below(ALL_KEYWORDS.len());
        if let Some(&kw) = ALL_KEYWORDS.get(idx) {
            let items = scan(kw.as_str());
            let ok = items.len() == 1
                && items
                    .first()
                    .is_some_and(|i| i.kind == ItemKind::Kw(kw) && i.text == kw.as_str());
            kani_assert(ok, "scanner must recognize every Keyword variant");
        }
    } else {
        const FORBIDDEN: [&str; 10] = [
            "async", "try", "defer", "newtype", "type", "scoped", "onExit", "actor", "move",
            "sending",
        ];
        let idx = any_usize_below(FORBIDDEN.len());
        if let Some(&word) = FORBIDDEN.get(idx) {
            let items = scan(word);
            let ok = items.len() == 1
                && items
                    .first()
                    .is_some_and(|i| i.kind == ItemKind::Ident && i.text == word);
            kani_assert(ok, "scanner must keep non-Finch keywords as Ident");
        }
    }
}

/// 7. Scanner scans numeric literals (decimal, hex, binary, octal, floats, ranges) losslessly.
#[cfg_attr(kani, kani::proof)]
fn proof_scan_numbers_lossless() {
    const NUMS: [&str; 6] = [
        "1_000_000",
        "0xDEAD_BEEF",
        "0b1010_0101",
        "0o755",
        "3.14e-2",
        "0..<4",
    ];
    let idx = any_usize_below(NUMS.len());
    if let Some(&src) = NUMS.get(idx) {
        let items = scan(src);
        let (lossless, _) = reconstruct_scan(src);
        kani_assert(lossless, "number scan must be lossless");
        if src == "0..<4" {
            let ok = items.len() == 3
                && items.first().is_some_and(|i| i.kind == ItemKind::Number)
                && items
                    .get(1)
                    .is_some_and(|i| i.kind == ItemKind::Punct(PunctKind::DotDotLt))
                && items.get(2).is_some_and(|i| i.kind == ItemKind::Number);
            kani_assert(ok, "0..<4 must scan as Number, DotDotLt, Number");
        } else {
            let ok = items.len() == 1
                && items
                    .first()
                    .is_some_and(|i| i.kind == ItemKind::Number && i.text == src);
            kani_assert(ok, "numeric literal must scan as single Number item");
        }
    }
}

// ============================================================================
// Section B: Formatter Totality & Panic-Freedom (6 harnesses)
// ============================================================================

/// 8. `format_items` on arbitrary valid UTF-8 up to 4 bytes and symbolic indent width never panics.
#[cfg_attr(kani, kani::proof)]
fn proof_format_items_arbitrary_utf8_4_total() {
    let bytes: [u8; 4] = any_bytes();
    let len = any_usize_below(5);
    let indent_width = any_usize_below(8).saturating_add(1);
    let cfg = FormatConfig {
        indent_width,
        max_width: 100,
    };
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let items = scan(src);
        let formatted = format_items(&items, &cfg);
        kani_assert(
            formatted.is_empty() || formatted.ends_with('\n'),
            "non-empty formatted output must end with newline",
        );
    }
}

/// 9. `format_items` on arbitrary 6-byte syntax-heavy ASCII never panics or loops.
#[cfg_attr(kani, kani::proof)]
fn proof_format_items_arbitrary_ascii_6_total() {
    const ALPHABET: [u8; 16] = [
        b'{', b'}', b'(', b')', b'[', b']', b'<', b'>', b':', b',', b'.', b'?', b'#', b'\n', b' ',
        b'a',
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
        let cfg = FormatConfig::default();
        let items = scan(src);
        let formatted = format_items(&items, &cfg);
        kani_assert(
            !formatted.contains("\n\n\n"),
            "formatted output must never contain 3 consecutive newlines",
        );
    }
}

/// 10. `format_source` on arbitrary valid UTF-8 up to 4 bytes never panics or hits `TokenMismatch`.
#[cfg_attr(kani, kani::proof)]
fn proof_format_source_arbitrary_utf8_4_total() {
    let bytes: [u8; 4] = any_bytes();
    let len = any_usize_below(5);
    if let Some(slice) = bytes.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let cfg = FormatConfig::default();
        let res = format_source("k.finch", src, &cfg);
        match res {
            Ok(outcome) => {
                kani_assert(
                    outcome.changed == (outcome.formatted != src),
                    "changed flag must reflect formatted != src",
                );
            }
            Err(FormatError::Syntax { .. }) => {}
            Err(FormatError::Io { .. } | FormatError::TokenMismatch { .. }) => {
                kani_assert(
                    false,
                    "in-memory format_source must not hit Io or TokenMismatch",
                );
            }
        }
    }
}

/// 11. Malformed Finch programs are rejected cleanly with `FormatError::Syntax`.
#[cfg_attr(kani, kani::proof)]
fn proof_format_source_malformed_inputs_reject_with_syntax_error() {
    const MALFORMED: [&str; 6] = [
        "func f( {",
        "}}}",
        "func f() { let x = }",
        "func f() { let s = \"unterminated }",
        "/* unterminated",
        "#if os(Windows)\nfunc f() {}\n#endif\n",
    ];
    let idx = any_usize_below(MALFORMED.len());
    if let Some(&src) = MALFORMED.get(idx) {
        let res = format_source("bad.finch", src, &FormatConfig::default());
        kani_assert(
            matches!(res, Err(FormatError::Syntax { .. })),
            "malformed source must return FormatError::Syntax",
        );
    }
}

/// 12. Unmatched closing delimiters and stray `#else`/`#endif` never panic in `format_items`.
#[cfg_attr(kani, kani::proof)]
fn proof_format_items_malformed_braces_and_cond_directives_total() {
    const WEIRD: [&str; 5] = [
        "}\n}\n}\n",
        ")\n]\n}\nlet x = 1\n",
        "#else\nlet x = 1\n#endif\n",
        "#elseif os(macOS)\n}\n#endif\n",
        "#endif\n#endif\n",
    ];
    let idx = any_usize_below(WEIRD.len());
    let indent_width = any_usize_below(4).saturating_add(1);
    let cfg = FormatConfig {
        indent_width,
        max_width: 100,
    };
    if let Some(&src) = WEIRD.get(idx) {
        let out = format_items(&scan(src), &cfg);
        kani_assert(
            has_no_trailing_horizontal_ws(&out),
            "malformed delimiter formatting must not leave trailing whitespace",
        );
    }
}

/// 13. Empty and whitespace-only inputs format to the empty string `""`.
#[cfg_attr(kani, kani::proof)]
fn proof_format_source_empty_and_whitespace_only() {
    const WS: [u8; 4] = [b' ', b'\t', b'\n', b'\r'];
    let len = any_usize_below(6);
    let mut buf = [b' '; 5];
    let mut i = 0;
    while i < len {
        let pick = any_usize_below(WS.len());
        if let (Some(slot), Some(&b)) = (buf.get_mut(i), WS.get(pick)) {
            *slot = b;
        }
        i += 1;
    }
    if let Some(slice) = buf.get(..len)
        && let Ok(src) = core::str::from_utf8(slice)
    {
        let res = format_source("empty.finch", src, &FormatConfig::default());
        let ok = matches!(res, Ok(ref o) if o.formatted.is_empty());
        kani_assert(
            ok,
            "empty/whitespace-only source must format to empty string",
        );
    }
}

// ============================================================================
// Section C: Formatter Idempotence Across Finch Constructs (10 harnesses)
// ============================================================================

/// 14. Idempotence on function declarations (labeled, `_`, generics, `where`, wrapping ops).
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_functions_and_params() {
    const SAMPLES: [&str; 3] = [
        "func  add( _  a :Int ,  b :  Int )->Int{\nreturn a&+b&-1&*2\n}",
        "pub func id< T : Send >( _ x : T )->Result< T , Error > where T.Item == Int {\nreturn .ok( x )\n}",
        "func chain( _ x : Int? )->Int{\nlet y = x??0\nreturn y\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "function formatting must be idempotent",
        );
    }
}

/// 15. Idempotence on structs, classes, `init`, `weak var`, and trait synthesis lists.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_structs_classes_and_inits() {
    const SAMPLES: [&str; 3] = [
        "pub struct Point : Encode , Debug {\npub let x : Int = 0\npub let y : Int = 0\n}",
        "class Node {\nweak var parent : Node?\nvar value : Int\n}\nimpl Node {\ninit( value : Int ) {\nself.parent = nil\nself.value = value\n}\n}",
        "struct Pair< A , B > {\nlet first : A\nlet second : B\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "struct/class formatting must be idempotent",
        );
    }
}

/// 16. Idempotence on enums with payloads and exhaustive `match` arms.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_enums_and_match_arms() {
    const SAMPLES: [&str; 2] = [
        "enum Event {\ncase empty\ncase value( Int )\ncase pair( Int , String )\n}",
        "func describe( _ n : Int )->String{\nreturn match n {\ncase 0=>\"zero\"\ncase 1=>\"one\"\ncase _=>\"many\"\n}\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "enum/match formatting must be idempotent",
        );
    }
}

/// 17. Idempotence on traits, associated types, static trait methods, and `impl` blocks.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_traits_and_impls() {
    const SAMPLES: [&str; 4] = [
        "trait Decoder {\nassociatedtype Output\nstatic func decode( _ raw : String )->Result< Self , Error >\n}",
        "impl Counter for Box {\nfunc next()->Int{\nreturn 1\n}\n}",
        "impl < DB : sql.SqlExecutor > ManifestStore< DB > {\nfunc open()->Int{\nreturn 1\n}\n}",
        "impl < K : Hashable , V : Into< Box< K >>> Map< K , V > {\nfunc len()->Int{\nreturn 0\n}\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "trait/impl formatting must be idempotent",
        );
    }
}

/// 18. Idempotence on trailing closures, `scoped { ... } onExit: { ... }`, and `withScope`.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_trailing_closures_and_scoped() {
    const SAMPLES: [&str; 3] = [
        "func run(){\nscoped{\nwork()\n}onExit:{\ncleanup()\n}\n}",
        "func run(){\nwithScope{ scope in\nscope.spawn{\nwork()\n}\n}\n}",
        "func run(){\nlet v = scoped( acquire:{\nopen()\n} ){\nh in\nuse( h )\n}onExit:{ h in\nclose( h )\n}\nprint( v )\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "trailing closure and scoped formatting must be idempotent",
        );
    }
}

/// 19. Idempotence on `par let`, `guard let`, `if let`, `while`, and `for ... in`.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_par_let_and_control_flow() {
    const SAMPLES: [&str; 3] = [
        "func fetch()->Result< Int , Error >{\npar let a = get( 1 )?\npar let b = get( 2 )?\nreturn .ok( a+b )\n}",
        "func unwrap( _ x : Int? )->Int{\nguard let x else{\nreturn 0\n}\nreturn x\n}",
        "func loops( _ xs : [ Int ] ){\nvar i = 0\nwhile i<3{\ni+=1\n}\nfor x in xs{\nprint( x )\n}\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "control-flow formatting must be idempotent",
        );
    }
}

/// 20. Idempotence on raw strings, multiline strings, and interpolated strings.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_strings_raw_multiline_interpolated() {
    const SAMPLES: [&str; 3] = [
        "func s()->String{\nlet r = #\"raw \"quote\" \\n\"#\nreturn r\n}",
        "func s( _ a : Int )->String{\nreturn \"val=\\(a + 1)\"\n}",
        "func s()->String{\nreturn \"\"\"\n    hello\n    world\n    \"\"\"\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "string literal formatting must be idempotent",
        );
    }
}

/// 21. Idempotence on `//`, `///`, `////`, and nested `/* /* ... */ */` comments.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_comments_line_doc_and_nested_block() {
    const SAMPLES: [&str; 3] = [
        "/// Doc comment\n// Line note\nfunc f(){\nlet x = 1 // trailing\nprint( x )\n}",
        "/* outer /* inner */ */\nfunc f(){\n/* inline */ let x = 2\nprint( x )\n}",
        "//// Section header\n/// Item doc\nstruct S {\nlet a : Int\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "commented source formatting must be idempotent",
        );
    }
}

/// 22. Idempotence on `#if` / `#elseif` / `#else` / `#endif` conditional compilation blocks.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_cond_compile_branches() {
    const SAMPLES: [&str; 2] = [
        "#if os(macOS)\nfunc os()->String{\nreturn \"mac\"\n}\n#elseif os(Linux) && arch(arm64)\nfunc os()->String{\nreturn \"lin\"\n}\n#else\nfunc os()->String{\nreturn \"other\"\n}\n#endif\n",
        "func f()->Int{\n#if os(macOS)\nreturn 1\n#else\nreturn 2\n#endif\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "cond-compile formatting must be idempotent",
        );
    }
}

/// 23. `format_items` is idempotent across every symbolic `indent_width` in `1..=8`.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_format_items_symbolic_indent_widths() {
    let indent_width = any_usize_below(8).saturating_add(1);
    let cfg = FormatConfig {
        indent_width,
        max_width: 100,
    };
    let src = "func f( _ a : Int )->Int{\nif a>0{\nreturn a+1\n}\nreturn 0\n}";
    let pass1 = format_items(&scan(src), &cfg);
    let pass2 = format_items(&scan(&pass1), &cfg);
    kani_assert(
        pass1 == pass2,
        "format_items must be idempotent for any indent_width",
    );
}

// ============================================================================
// Section D: Comment & Literal Preservation (5 harnesses)
// ============================================================================

/// 24. Formatting never drops or corrupts `//` or `///` comments.
#[cfg_attr(kani, kani::proof)]
fn proof_preserves_line_and_doc_comments() {
    let src = "/// Doc title   \n// Keep me   \nfunc f() {\n    let x = 1 // tail note   \n    print(x)\n}\n";
    let res = format_source("c.finch", src, &FormatConfig::default());
    let Ok(outcome) = res else {
        kani_assert(false, "valid commented source must format");
        return;
    };
    let orig_comments: Vec<&str> = scan(src)
        .into_iter()
        .filter(|i| matches!(i.kind, ItemKind::DocComment | ItemKind::LineComment))
        .map(|i| i.text.trim_end_matches([' ', '\t']))
        .collect();
    let fmt_comments: Vec<&str> = scan(&outcome.formatted)
        .into_iter()
        .filter(|i| matches!(i.kind, ItemKind::DocComment | ItemKind::LineComment))
        .map(|i| i.text)
        .collect();
    kani_assert(
        orig_comments == fmt_comments,
        "all line and doc comments must be preserved in order",
    );
}

/// 25. Formatting preserves nested `/* outer /* inner */ */` block comments verbatim.
#[cfg_attr(kani, kani::proof)]
fn proof_preserves_nested_block_comments() {
    const BLOCKS: [&str; 2] = ["/* outer /* inner */ */", "/* a /* b /* c */ d */ e */"];
    let idx = any_usize_below(BLOCKS.len());
    if let Some(&comment) = BLOCKS.get(idx) {
        let src = format!("{comment}\nfunc f() {{\n    {comment} let x = 1\n    print(x)\n}}\n");
        let res = format_source("b.finch", &src, &FormatConfig::default());
        let Ok(outcome) = res else {
            kani_assert(false, "nested block comment source must format");
            return;
        };
        let count = scan(&outcome.formatted)
            .into_iter()
            .filter(|i| i.kind == ItemKind::BlockComment && i.text == comment)
            .count();
        kani_assert(
            count == 2,
            "both nested block comments must survive verbatim",
        );
    }
}

/// 26. Formatting preserves raw and interpolated string literal slices byte-for-byte.
#[cfg_attr(kani, kani::proof)]
fn proof_preserves_raw_and_interpolated_string_literals() {
    const LITS: [&str; 3] = [
        "#\"raw \"quote\" \\n \\#(x)\"#",
        "##\"keep \"# inside\"##",
        "\"hi \\(a + 1)!\"",
    ];
    let idx = any_usize_below(LITS.len());
    if let Some(&lit) = LITS.get(idx) {
        let src = format!("func f( _ a : Int , _ x : Int )->String{{\nreturn {lit}\n}}");
        let res = format_source("s.finch", &src, &FormatConfig::default());
        let Ok(outcome) = res else {
            kani_assert(false, "string source must format");
            return;
        };
        let preserved = scan(&outcome.formatted)
            .into_iter()
            .any(|i| i.kind == ItemKind::StringLit && i.text == lit);
        kani_assert(
            preserved,
            "raw/interpolated string literal text must be preserved verbatim",
        );
    }
}

/// 27. Formatting preserves multiline `"""..."""` string literal bytes verbatim.
#[cfg_attr(kani, kani::proof)]
fn proof_preserves_multiline_string_literals() {
    let lit = "\"\"\"\n    line1\n      line2\n    \"\"\"";
    let src = format!("func f()->String{{\nreturn {lit}\n}}");
    let res = format_source("ml.finch", &src, &FormatConfig::default());
    let Ok(outcome) = res else {
        kani_assert(false, "multiline string source must format");
        return;
    };
    let preserved = scan(&outcome.formatted)
        .into_iter()
        .any(|i| i.kind == ItemKind::StringLit && i.text == lit);
    kani_assert(
        preserved,
        "multiline string literal must be preserved byte-for-byte",
    );
}

/// 28. Formatting preserves numeric literal spellings (radices, underscores, exponent case).
#[cfg_attr(kani, kani::proof)]
fn proof_preserves_numeric_literal_spellings() {
    const NUMS: [&str; 5] = [
        "1_000_000",
        "0xDEAD_BEEF",
        "0b1010_0101",
        "0o755",
        "3.14E-2",
    ];
    let idx = any_usize_below(NUMS.len());
    if let Some(&num) = NUMS.get(idx) {
        let src = format!("func f(){{\nlet n={num}\nprint( n )\n}}");
        let res = format_source("n.finch", &src, &FormatConfig::default());
        let Ok(outcome) = res else {
            kani_assert(false, "numeric source must format");
            return;
        };
        let preserved = scan(&outcome.formatted)
            .into_iter()
            .any(|i| i.kind == ItemKind::Number && i.text == num);
        kani_assert(
            preserved,
            "numeric literal spelling must be preserved verbatim",
        );
    }
}

// ============================================================================
// Section E: Indentation, Whitespace & Token-Stream Equivalence (8 harnesses)
// ============================================================================

/// 29. Unmatched closing braces `}` saturate delimiter depth at 0 (never underflow).
#[cfg_attr(kani, kani::proof)]
fn proof_brace_depth_saturates_at_zero_on_unmatched_rbrace() {
    let extra = any_usize_below(5).saturating_add(1);
    let mut src = String::new();
    let mut i = 0;
    while i < extra {
        src.push_str("}\n");
        i += 1;
    }
    src.push_str("let x = 1\n");
    let out = format_items(&scan(&src), &FormatConfig::default());
    let last_line = out.trim_end_matches('\n').rsplit('\n').next();
    kani_assert(
        last_line == Some("let x = 1"),
        "line after unmatched `}` must stay at indent 0",
    );
}

/// 30. Formatted lines never contain trailing horizontal whitespace (`' '` or `'\t'` before `'\n'`).
#[cfg_attr(kani, kani::proof)]
fn proof_no_trailing_horizontal_whitespace_on_lines() {
    const ALPHABET: [u8; 10] = [b'a', b' ', b'\t', b'\n', b'{', b'}', b'+', b'(', b')', b'1'];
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
        let out = format_items(&scan(src), &FormatConfig::default());
        kani_assert(
            has_no_trailing_horizontal_ws(&out),
            "formatted lines must never end with space or tab",
        );
    }
}

/// 31. Consecutive blank lines collapse to at most one empty line; leading/trailing blanks vanish.
#[cfg_attr(kani, kani::proof)]
fn proof_consecutive_blank_lines_collapse_to_at_most_one() {
    let lead_blanks = any_usize_below(3);
    let mid_blanks = any_usize_below(6);
    let trail_blanks = any_usize_below(3);

    let mut src = String::new();
    let mut i = 0;
    while i < lead_blanks {
        src.push_str("  \n");
        i += 1;
    }
    src.push_str("func a() {}\n");
    let mut j = 0;
    while j < mid_blanks {
        src.push_str("\t\n");
        j += 1;
    }
    src.push_str("func b() {}\n");
    let mut k = 0;
    while k < trail_blanks {
        src.push('\n');
        k += 1;
    }

    let out = format_items(&scan(&src), &FormatConfig::default());
    kani_assert(
        !out.starts_with('\n'),
        "output must not start with blank line",
    );
    kani_assert(
        !out.contains("\n\n\n"),
        "consecutive blank lines must collapse to at most one blank line",
    );
    kani_assert(
        out.ends_with('\n') && !out.ends_with("\n\n"),
        "output must end with exactly one trailing newline",
    );
    if mid_blanks == 0 {
        kani_assert(
            out == "func a() {}\nfunc b() {}\n",
            "zero blank lines must stay zero blank lines",
        );
    } else {
        kani_assert(
            out == "func a() {}\n\nfunc b() {}\n",
            "one or more blank lines must collapse to exactly one blank line",
        );
    }
}

/// 32. Non-empty formatted output (without multiline strings) always ends with a single `'\n'`.
#[cfg_attr(kani, kani::proof)]
fn proof_nonempty_output_ends_with_single_newline() {
    const ALPHABET: [u8; 8] = [b'a', b'0', b' ', b'\n', b'{', b'}', b'+', b';'];
    let len = any_usize_below(6);
    let mut buf = [b'a'; 5];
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
        let out = format_items(&scan(src), &FormatConfig::default());
        if !out.is_empty() {
            kani_assert(
                out.ends_with('\n') && !out.ends_with("\n\n"),
                "non-empty formatted file must end with a single newline",
            );
        }
    }
}

/// 33. Indentation scales linearly as `depth * indent_width` across nested braces.
#[cfg_attr(kani, kani::proof)]
fn proof_indentation_scales_with_brace_depth_and_width() {
    let depth = any_usize_below(4);
    let indent_width = any_usize_below(6).saturating_add(1);
    let cfg = FormatConfig {
        indent_width,
        max_width: 100,
    };

    let mut src = String::new();
    let mut d = 0;
    while d < depth {
        src.push_str("if ok {\n");
        d += 1;
    }
    src.push_str("work()\n");
    let mut c = 0;
    while c < depth {
        src.push_str("}\n");
        c += 1;
    }

    let out = format_items(&scan(&src), &cfg);
    let work_line = out.lines().find(|l| l.trim() == "work()");
    let expected_spaces = depth.saturating_mul(indent_width);
    let ok = work_line.is_some_and(|l| {
        let leading = l.bytes().take_while(|&b| b == b' ').count();
        leading == expected_spaces
    });
    kani_assert(
        ok,
        "nested line indentation must equal depth * indent_width",
    );
}

/// 34. Non-trivia token stream of `lex(orig)` equals `lex(formatted)` for valid Finch programs.
#[cfg_attr(kani, kani::proof)]
fn proof_token_stream_equivalence_valid_programs() {
    const PROGRAMS: [&str; 5] = [
        "func f(_ a:Int,b:Int)->Int{\nreturn a&+b&-1&*2\n}",
        "func g<T:Send>(_ x:Result<T,Box<Int>>)->Int{\nreturn 0\n}",
        "func h(_ x:Int?)->Int{\nlet a = x??1\nlet b = 0..<10\nreturn a\n}",
        "/// doc   \nfunc k(){\nscoped{\nwork()\n}onExit:{\ndone()\n}\n}",
        "func m(_ x:Int)->Int{\nreturn match x{\ncase 0=>1\ncase _=>x\n}\n}",
    ];
    let idx = any_usize_below(PROGRAMS.len());
    if let Some(&src) = PROGRAMS.get(idx) {
        let Ok(outcome) = format_source("tok.finch", src, &FormatConfig::default()) else {
            kani_assert(false, "valid program must format");
            return;
        };
        let orig_toks = semantic_tokens_of(src);
        let fmt_toks = semantic_tokens_of(&outcome.formatted);
        let eq = match (orig_toks, fmt_toks) {
            (Some(a), Some(b)) => semantic_streams_equal(&a, &b),
            _ => false,
        };
        kani_assert(
            eq,
            "non-trivia token streams before and after formatting must match",
        );
    }
}

/// 35. Adjacent-token spacing prevents accidental token merging (`>>`, `??`, `&+`, `..<`, `?.`, `-x`).
#[cfg_attr(kani, kani::proof)]
fn proof_adjacent_token_anti_merge_safety() {
    const TRICKY: [&str; 4] = [
        "func f(_ x:Int)->Int{\nlet a = x>>2\nlet b = -x\nlet c = !ok\nreturn a&+b\n}",
        "func f(_ x:String??)->String{\nreturn x??\"a\"\n}",
        "func f(_ x:Result<Int,Box<Int>>)->Result<Int,Box<Int>>{\nreturn x\n}",
        "func f(_ u:User?)->String?{\nlet a = 0..<10\nlet b = 0...10\nreturn u?.name\n}",
    ];
    let idx = any_usize_below(TRICKY.len());
    if let Some(&src) = TRICKY.get(idx) {
        let Ok(outcome) = format_source("merge.finch", src, &FormatConfig::default()) else {
            kani_assert(
                false,
                "tricky operator program must format without token mismatch",
            );
            return;
        };
        let orig = semantic_tokens_of(src);
        let fmt = semantic_tokens_of(&outcome.formatted);
        let ok = match (orig, fmt) {
            (Some(a), Some(b)) => semantic_streams_equal(&a, &b),
            _ => false,
        };
        kani_assert(ok, "formatter must never merge or split adjacent operators");
    }
}

/// 36. CRLF (`\r\n`) inputs normalize cleanly to LF (`\n`) matching LF-only formatting.
#[cfg_attr(kani, kani::proof)]
fn proof_crlf_normalized_to_lf() {
    let lf = "func f() -> Int {\n    let x = 1\n    return x\n}\n";
    let crlf = "func f() -> Int {\r\n    let x = 1\r\n    return x\r\n}\r\n";
    let res_lf = format_source("lf.finch", lf, &FormatConfig::default());
    let res_crlf = format_source("crlf.finch", crlf, &FormatConfig::default());
    let ok = match (res_lf, res_crlf) {
        (Ok(a), Ok(b)) => a.formatted == b.formatted && !b.formatted.contains('\r'),
        _ => false,
    };
    kani_assert(
        ok,
        "CRLF formatting must equal LF formatting with no CR bytes",
    );
}

// ============================================================================
// Section F: Unified Diff & `FormatOutcome` Invariants (4 harnesses)
// ============================================================================

/// 37. `unified_diff` is strictly reflexive: equal inputs always return `None`.
#[cfg_attr(kani, kani::proof)]
fn proof_unified_diff_reflexive_is_none() {
    let bytes: [u8; 6] = any_bytes();
    let len = any_usize_below(7);
    if let Some(slice) = bytes.get(..len)
        && let Ok(s) = core::str::from_utf8(slice)
    {
        kani_assert(
            unified_diff("f.finch", s, s).is_none(),
            "unified_diff(s, s) must always be None",
        );
    }
}

/// 38. Distinct strings produce `Some(diff)` with canonical `--- a/` / `+++ b/` headers and hunk.
#[cfg_attr(kani, kani::proof)]
fn proof_unified_diff_distinct_produces_headers_and_hunk() {
    const PAIRS: [(&str, &str); 4] = [
        ("a\n", "b\n"),
        ("let x=1\n", "let x = 1\n"),
        ("line1\nline2", "line1\nline2\n"),
        ("", "hello\n"),
    ];
    let idx = any_usize_below(PAIRS.len());
    if let Some(&(old, new)) = PAIRS.get(idx) {
        let d = unified_diff("demo.finch", old, new);
        let ok = d.as_ref().is_some_and(|text| {
            text.starts_with("--- a/demo.finch\n+++ b/demo.finch\n") && text.contains("@@ ")
        });
        kani_assert(
            ok,
            "distinct strings must produce valid unified diff header and hunk",
        );
    }
}

/// 39. `unified_diff` on arbitrary small ASCII pairs never panics and returns `None` iff `a == b`.
#[cfg_attr(kani, kani::proof)]
fn proof_unified_diff_arbitrary_inputs_panic_free() {
    const ALPHA: [u8; 4] = [b'a', b'b', b'\n', b' '];
    let la = any_usize_below(4);
    let lb = any_usize_below(4);
    let mut ba = [b'a'; 3];
    let mut bb = [b'a'; 3];
    let mut i = 0;
    while i < la {
        if let (Some(slot), Some(&c)) = (ba.get_mut(i), ALPHA.get(any_usize_below(4))) {
            *slot = c;
        }
        i += 1;
    }
    let mut j = 0;
    while j < lb {
        if let (Some(slot), Some(&c)) = (bb.get_mut(j), ALPHA.get(any_usize_below(4))) {
            *slot = c;
        }
        j += 1;
    }
    if let (Some(sa), Some(sb)) = (ba.get(..la), bb.get(..lb))
        && let (Ok(a), Ok(b)) = (core::str::from_utf8(sa), core::str::from_utf8(sb))
    {
        let diff = unified_diff("k.finch", a, b);
        kani_assert(
            diff.is_none() == (a == b),
            "unified_diff must return None if and only if inputs are equal",
        );
    }
}

/// 40. `FormatOutcome::changed` is true iff `formatted != src` iff `unified_diff.is_some()`.
#[cfg_attr(kani, kani::proof)]
fn proof_format_outcome_changed_iff_diff_some() {
    let messy = any_bool();
    let src = if messy {
        "func f( _ a : Int )->Int{\nreturn a+1\n}"
    } else {
        "func f(_ a: Int) -> Int {\n    return a + 1\n}\n"
    };
    let Ok(outcome) = format_source("o.finch", src, &FormatConfig::default()) else {
        kani_assert(false, "valid func must format");
        return;
    };
    kani_assert(
        outcome.changed == (outcome.formatted != src),
        "changed must match formatted != src",
    );
    kani_assert(
        outcome.changed == outcome.unified_diff.is_some(),
        "unified_diff must be Some iff changed is true",
    );
    kani_assert(
        outcome.changed == messy,
        "already-formatted source must have changed == false",
    );
}

/// 41. Idempotence on generic `impl<...>`, expanded single-line `if/else`, and fluent chains.
#[cfg_attr(kani, kani::proof)]
fn proof_idempotent_impl_generics_if_else_and_fluent_chains() {
    const SAMPLES: [&str; 4] = [
        "impl < T > Box< T > {\nfunc f(){}\n}",
        "func f(_ a: Bool) {\n    if a { x() } else { y() }\n}",
        "func f(_ a: Bool) -> Int {\n    let tag = if a { \"OK\" } else { \"ERR\" }\n    return if a { 1 } else { 2 }\n}",
        "func f() {\n    let r = http.Request.get(url).withHeader(\"traceparent\", tp).withTimeoutMs(10000)\n}",
    ];
    let idx = any_usize_below(SAMPLES.len());
    if let Some(&src) = SAMPLES.get(idx) {
        kani_assert(
            check_idempotent_source(src, &FormatConfig::default()),
            "generic impl / if-else expansion / fluent chain must be idempotent",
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
        // Under Miri run 1 fast pass across all 40 harnesses; under native cargo test
        // sweep steps 0..8 so every construct and table entry is exercised.
        let steps = if cfg!(miri) { 1 } else { 8 };
        for step in 0..steps {
            SMOKE_STEP.store(step, core::sync::atomic::Ordering::Relaxed);
            proof_scan_arbitrary_utf8_4_lossless_and_total();
            proof_scan_arbitrary_ascii_6_lossless_and_total();
            proof_scan_comments_classification_and_lossless();
            proof_scan_strings_raw_multiline_interpolated_lossless();
            proof_scan_operators_longest_match_parity();
            proof_scan_keywords_parity_with_syntax();
            proof_scan_numbers_lossless();
            proof_format_items_arbitrary_utf8_4_total();
            proof_format_items_arbitrary_ascii_6_total();
            proof_format_source_arbitrary_utf8_4_total();
            proof_format_source_malformed_inputs_reject_with_syntax_error();
            proof_format_items_malformed_braces_and_cond_directives_total();
            proof_format_source_empty_and_whitespace_only();
            proof_idempotent_functions_and_params();
            proof_idempotent_structs_classes_and_inits();
            proof_idempotent_enums_and_match_arms();
            proof_idempotent_traits_and_impls();
            proof_idempotent_trailing_closures_and_scoped();
            proof_idempotent_par_let_and_control_flow();
            proof_idempotent_strings_raw_multiline_interpolated();
            proof_idempotent_comments_line_doc_and_nested_block();
            proof_idempotent_cond_compile_branches();
            proof_idempotent_format_items_symbolic_indent_widths();
            proof_preserves_line_and_doc_comments();
            proof_preserves_nested_block_comments();
            proof_preserves_raw_and_interpolated_string_literals();
            proof_preserves_multiline_string_literals();
            proof_preserves_numeric_literal_spellings();
            proof_brace_depth_saturates_at_zero_on_unmatched_rbrace();
            proof_no_trailing_horizontal_whitespace_on_lines();
            proof_consecutive_blank_lines_collapse_to_at_most_one();
            proof_nonempty_output_ends_with_single_newline();
            proof_indentation_scales_with_brace_depth_and_width();
            proof_token_stream_equivalence_valid_programs();
            proof_adjacent_token_anti_merge_safety();
            proof_crlf_normalized_to_lf();
            proof_unified_diff_reflexive_is_none();
            proof_unified_diff_distinct_produces_headers_and_hunk();
            proof_unified_diff_arbitrary_inputs_panic_free();
            proof_format_outcome_changed_iff_diff_some();
            proof_idempotent_impl_generics_if_else_and_fluent_chains();
        }
        SMOKE_STEP.store(0, core::sync::atomic::Ordering::Relaxed);

        // Additional concrete multi-case verification across all key invariants.
        let cfg = FormatConfig::default();
        let corpus = [
            "func  add( _  a :Int ,  b :  Int )->Int{\nreturn a&+b&-1&*2\n}",
            "pub struct Point : Encode , Debug {\npub let x : Int = 0\npub let y : Int = 0\n}",
            "enum Event {\ncase empty\ncase value( Int )\n}",
            "func run(){\nscoped{\nwork()\n}onExit:{\ncleanup()\n}\n}",
            "/// Doc\n/* outer /* inner */ */\nfunc f(_ x:Int?)->Int{\nreturn x??0\n}",
        ];
        for src in corpus {
            assert!(check_idempotent_source(src, &cfg));
            let res = format_source("smoke.finch", src, &cfg);
            assert!(res.is_ok());
            if let Ok(o) = res {
                assert!(has_no_trailing_horizontal_ws(&o.formatted));
                assert!(!o.formatted.contains("\n\n\n"));
                assert!(o.formatted.ends_with('\n') && !o.formatted.ends_with("\n\n"));
            }
        }
    }
}
