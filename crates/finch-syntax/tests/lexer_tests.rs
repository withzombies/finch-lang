use finch_syntax::lexer::newlines::{insert_virtual_semicolons, newline_terminates_stmt};
use finch_syntax::lexer::token::{IntBase, Keyword, PunctKind, Token, TokenKind};
use finch_syntax::{DiagnosticBag, FileId, lex};

fn lex_ok(src: &str) -> Vec<Token> {
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId::new(0), src, &mut bag);
    assert!(
        !bag.has_errors(),
        "unexpected lex errors for `{src}`: {:?}",
        bag.diagnostics()
    );
    tokens
}

fn lex_kinds(src: &str) -> Vec<TokenKind> {
    lex_ok(src).into_iter().map(|t| t.kind).collect()
}

const RESERVED_WORDS: &str = "import pub func static init struct class enum case trait impl for \
                              associatedtype typealias where let var weak return if else guard \
                              while in match break continue par self Self any true false nil _";

#[test]
fn guide_lists_each_reserved_word_once() {
    let mut expected: Vec<_> = RESERVED_WORDS.split_whitespace().collect();
    let mut documented: Vec<_> = include_str!("../../../guide/src/keywords.md")
        .lines()
        .skip_while(|line| *line != "## Reserved words")
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .filter_map(|line| line.strip_prefix("| `")?.split_once("` |"))
        .map(|(word, _)| word)
        .collect();
    expected.sort_unstable();
    documented.sort_unstable();
    assert_eq!(documented, expected);
}

#[test]
fn lex_all_reserved_keywords() {
    let kinds = lex_kinds(RESERVED_WORDS);
    assert_eq!(
        kinds,
        vec![
            TokenKind::Kw(Keyword::Import),
            TokenKind::Kw(Keyword::Pub),
            TokenKind::Kw(Keyword::Func),
            TokenKind::Kw(Keyword::Static),
            TokenKind::Kw(Keyword::Init),
            TokenKind::Kw(Keyword::Struct),
            TokenKind::Kw(Keyword::Class),
            TokenKind::Kw(Keyword::Enum),
            TokenKind::Kw(Keyword::Case),
            TokenKind::Kw(Keyword::Trait),
            TokenKind::Kw(Keyword::Impl),
            TokenKind::Kw(Keyword::For),
            TokenKind::Kw(Keyword::Associatedtype),
            TokenKind::Kw(Keyword::Typealias),
            TokenKind::Kw(Keyword::Where),
            TokenKind::Kw(Keyword::Let),
            TokenKind::Kw(Keyword::Var),
            TokenKind::Kw(Keyword::Weak),
            TokenKind::Kw(Keyword::Return),
            TokenKind::Kw(Keyword::If),
            TokenKind::Kw(Keyword::Else),
            TokenKind::Kw(Keyword::Guard),
            TokenKind::Kw(Keyword::While),
            TokenKind::Kw(Keyword::In),
            TokenKind::Kw(Keyword::Match),
            TokenKind::Kw(Keyword::Break),
            TokenKind::Kw(Keyword::Continue),
            TokenKind::Kw(Keyword::Par),
            TokenKind::Kw(Keyword::SelfLower),
            TokenKind::Kw(Keyword::SelfUpper),
            TokenKind::Kw(Keyword::Any),
            TokenKind::Kw(Keyword::True),
            TokenKind::Kw(Keyword::False),
            TokenKind::Kw(Keyword::Nil),
            TokenKind::Kw(Keyword::Underscore),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn non_keyword_identifiers_remain_ordinary_idents() {
    let src = "actor move sending type newtype scoped onExit withScope async await try catch throw throws defer mutating";
    let expected: Vec<TokenKind> = [
        "actor",
        "move",
        "sending",
        "type",
        "newtype",
        "scoped",
        "onExit",
        "withScope",
        "async",
        "await",
        "try",
        "catch",
        "throw",
        "throws",
        "defer",
        "mutating",
    ]
    .into_iter()
    .map(|s| TokenKind::Ident(s.to_string()))
    .chain(std::iter::once(TokenKind::Eof))
    .collect();

    assert_eq!(lex_kinds(src), expected);
}

#[test]
fn longest_match_operators_and_punctuation() {
    let src = "?. ?? ? ! &+ &- &* ..< ... -> => += -= *= /= %= == != < <= > >= && || & | ^ ~ << >> = : , . ; @ # ( ) [ ] { }";
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::QuestionDot,
            TokenKind::QuestionQuestion,
            TokenKind::Question,
            TokenKind::Bang,
            TokenKind::AmpPlus,
            TokenKind::AmpMinus,
            TokenKind::AmpStar,
            TokenKind::DotDotLt,
            TokenKind::DotDotDot,
            TokenKind::Arrow,
            TokenKind::FatArrow,
            TokenKind::PlusEq,
            TokenKind::MinusEq,
            TokenKind::StarEq,
            TokenKind::SlashEq,
            TokenKind::PercentEq,
            TokenKind::EqEq,
            TokenKind::BangEq,
            TokenKind::Lt,
            TokenKind::LtEq,
            TokenKind::Gt,
            TokenKind::GtEq,
            TokenKind::AmpAmp,
            TokenKind::PipePipe,
            TokenKind::Amp,
            TokenKind::Pipe,
            TokenKind::Caret,
            TokenKind::Tilde,
            TokenKind::LtLt,
            TokenKind::GtGt,
            TokenKind::Eq,
            TokenKind::Colon,
            TokenKind::Comma,
            TokenKind::Dot,
            TokenKind::Semi,
            TokenKind::At,
            TokenKind::Hash,
            TokenKind::LParen,
            TokenKind::RParen,
            TokenKind::LBracket,
            TokenKind::RBracket,
            TokenKind::LBrace,
            TokenKind::RBrace,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn leading_whitespace_and_newline_metadata_recorded() {
    let tokens = lex_ok("!flag\nuser!\na /* c */ b\nc /* line1\nline2 */ d");
    // `!` at start of file
    assert_eq!(tokens[0].kind, TokenKind::Bang);
    assert!(!tokens[0].has_leading_whitespace);
    assert!(!tokens[0].has_leading_newline);
    // `flag` directly after `!`
    assert_eq!(tokens[1].kind, TokenKind::Ident("flag".into()));
    assert!(!tokens[1].has_leading_whitespace);
    assert!(!tokens[1].has_leading_newline);
    // `user` on new line
    assert_eq!(tokens[2].kind, TokenKind::Ident("user".into()));
    assert!(tokens[2].has_leading_whitespace);
    assert!(tokens[2].has_leading_newline);
    // `!` directly attached to `user`
    assert_eq!(tokens[3].kind, TokenKind::Bang);
    assert!(!tokens[3].has_leading_whitespace);
    assert!(!tokens[3].has_leading_newline);
    // `b` after single-line block comment
    assert_eq!(tokens[5].kind, TokenKind::Ident("b".into()));
    assert!(tokens[5].has_leading_whitespace);
    assert!(!tokens[5].has_leading_newline);
    // `d` after multi-line block comment
    assert_eq!(tokens[7].kind, TokenKind::Ident("d".into()));
    assert!(tokens[7].has_leading_whitespace);
    assert!(tokens[7].has_leading_newline);
}

#[test]
fn lex_integer_bases_and_underscores() {
    let kinds = lex_kinds("0 1_000_000 0xFF_00 0b1010_0101 0o755");
    assert_eq!(
        kinds,
        vec![
            TokenKind::IntLit {
                raw: "0".into(),
                value: 0,
                base: IntBase::Decimal
            },
            TokenKind::IntLit {
                raw: "1_000_000".into(),
                value: 1_000_000,
                base: IntBase::Decimal
            },
            TokenKind::IntLit {
                raw: "0xFF_00".into(),
                value: 0xFF00,
                base: IntBase::Hex
            },
            TokenKind::IntLit {
                raw: "0b1010_0101".into(),
                value: 0b1010_0101,
                base: IntBase::Binary
            },
            TokenKind::IntLit {
                raw: "0o755".into(),
                value: 0o755,
                base: IntBase::Octal
            },
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lex_floats_and_distinguish_ranges_and_methods() {
    let kinds = lex_kinds("3.14 1.0e-5 1_000.5e+2 2e10 0..<4 0...4 42.abs()");
    assert_eq!(
        kinds,
        vec![
            TokenKind::FloatLit { raw: "3.14".into() },
            TokenKind::FloatLit {
                raw: "1.0e-5".into()
            },
            TokenKind::FloatLit {
                raw: "1_000.5e+2".into()
            },
            TokenKind::FloatLit { raw: "2e10".into() },
            TokenKind::IntLit {
                raw: "0".into(),
                value: 0,
                base: IntBase::Decimal
            },
            TokenKind::DotDotLt,
            TokenKind::IntLit {
                raw: "4".into(),
                value: 4,
                base: IntBase::Decimal
            },
            TokenKind::IntLit {
                raw: "0".into(),
                value: 0,
                base: IntBase::Decimal
            },
            TokenKind::DotDotDot,
            TokenKind::IntLit {
                raw: "4".into(),
                value: 4,
                base: IntBase::Decimal
            },
            TokenKind::IntLit {
                raw: "42".into(),
                value: 42,
                base: IntBase::Decimal
            },
            TokenKind::Dot,
            TokenKind::Ident("abs".into()),
            TokenKind::LParen,
            TokenKind::RParen,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn reject_malformed_numbers() {
    for bad in ["0x", "0b102", "0o78", "1.0e", "1.0e+", "1e500", "2e3_08"] {
        let mut bag = DiagnosticBag::new();
        let _ = lex(FileId::new(0), bad, &mut bag);
        assert!(
            bag.has_errors(),
            "expected error for malformed number `{bad}`"
        );
    }
}

#[test]
fn lex_standard_strings_and_escapes() {
    let kinds = lex_kinds(r#""hello\n\r\t\0\\\"" "\u{E9}" "e\u{301}""#);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringLit("hello\n\r\t\0\\\"".into()),
            TokenKind::StringLit("\u{E9}".into()),
            TokenKind::StringLit("e\u{301}".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn reject_invalid_string_escapes_and_unterminated() {
    for bad in [
        r#""bad\q""#,
        r#""\u{D800}""#,
        r#""\u{}""#,
        r#""unterminated"#,
    ] {
        let mut bag = DiagnosticBag::new();
        let _ = lex(FileId::new(0), bad, &mut bag);
        assert!(bag.has_errors(), "expected error for `{bad}`");
    }
}

#[test]
fn lex_raw_strings_single_and_double_hash() {
    let src = r###"#"\d+\.finch"# ##"contains "# safely"##"###;
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringLit(r"\d+\.finch".into()),
            TokenKind::StringLit(r##"contains "# safely"##.into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lex_raw_string_keeps_a_plain_backslash_and_parenthesis() {
    let kinds = lex_kinds(r###"#"\((\d+)\)"# #"name \(name)"#"###);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringLit(r"\((\d+)\)".into()),
            TokenKind::StringLit(r"name \(name)".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lex_nested_string_interpolation() {
    let src = r#"f"outer {f"inner {x + 1}"} end""#;
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringStart,
            TokenKind::StringSegment("outer ".into()),
            TokenKind::FieldStart,
            TokenKind::StringStart,
            TokenKind::StringSegment("inner ".into()),
            TokenKind::FieldStart,
            TokenKind::Ident("x".into()),
            TokenKind::Plus,
            TokenKind::IntLit {
                raw: "1".into(),
                value: 1,
                base: IntBase::Decimal
            },
            TokenKind::FieldEnd,
            TokenKind::StringEnd,
            TokenKind::FieldEnd,
            TokenKind::StringSegment(" end".into()),
            TokenKind::StringEnd,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lex_multiline_string_strips_closing_indentation() {
    let src = "\"\"\"\n    Hello,\n      Indented\n\n    Ready.\n    \"\"\"";
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringLit("Hello,\n  Indented\n\nReady.".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lex_multiline_string_with_interpolation() {
    let src = "f\"\"\"\n    Hello, {name}\n    Ready.\n    \"\"\"";
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::StringStart,
            TokenKind::StringSegment("Hello, ".into()),
            TokenKind::FieldStart,
            TokenKind::Ident("name".into()),
            TokenKind::FieldEnd,
            TokenKind::StringSegment("\nReady.".into()),
            TokenKind::StringEnd,
            TokenKind::Eof,
        ]
    );
}

#[test]
fn reject_under_indented_multiline_string() {
    let src = "\"\"\"\n  too shallow\n    \"\"\"";
    let mut bag = DiagnosticBag::new();
    let _ = lex(FileId::new(0), src, &mut bag);
    assert!(bag.has_errors());
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.message.contains("indentation")),
        "expected indentation diagnostic, got {:?}",
        bag.diagnostics()
    );
}

#[test]
fn lex_comments_doc_comments_and_nested_block_comments() {
    let src = "// line\n//// not a doc\n/// doc line 1\n/// doc line 2\n/* outer /* inner */ outer */ let x = 1";
    let kinds = lex_kinds(src);
    assert_eq!(
        kinds,
        vec![
            TokenKind::DocComment("doc line 1".into()),
            TokenKind::DocComment("doc line 2".into()),
            TokenKind::Kw(Keyword::Let),
            TokenKind::Ident("x".into()),
            TokenKind::Eq,
            TokenKind::IntLit {
                raw: "1".into(),
                value: 1,
                base: IntBase::Decimal
            },
            TokenKind::Eof,
        ]
    );
}

#[test]
fn reject_unterminated_nested_block_comment() {
    let mut bag = DiagnosticBag::new();
    let _ = lex(FileId::new(0), "/* outer /* inner */", &mut bag);
    assert!(bag.has_errors());
}

#[test]
fn newline_virtual_semicolon_rules() {
    // 1. Statement break between two ordinary lines
    let t1 = insert_virtual_semicolons(lex_ok("let a = 1\nlet b = 2"));
    assert!(t1.iter().any(|t| t.kind == TokenKind::VirtualSemi));

    // 2. Suppressed inside (...) and [...]
    let t2 = insert_virtual_semicolons(lex_ok("let x = (\n a\n + b\n)\nlet y = [\n 1,\n 2\n]"));
    let vsemi_count = t2
        .iter()
        .filter(|t| t.kind == TokenKind::VirtualSemi)
        .count();
    assert_eq!(vsemi_count, 1, "only the break between `)` and `let y`");

    // 3. Suppressed after trailing binary/assign/comma/colon/arrow/fat-arrow
    let t3 = insert_virtual_semicolons(lex_ok("let x = a +\n b"));
    assert!(!t3.iter().any(|t| t.kind == TokenKind::VirtualSemi));

    // 4. Suppressed before leading `.`, `?.`, `where`, `->`
    let t4 = insert_virtual_semicolons(lex_ok("foo()\n  .bar()\n  ?.baz"));
    assert!(!t4.iter().any(|t| t.kind == TokenKind::VirtualSemi));

    let t5 = insert_virtual_semicolons(lex_ok(
        "func f<C: Cursor>(_ c: C)\n  -> Int\n  where C.Item == Int {}",
    ));
    assert!(!t5.iter().any(|t| t.kind == TokenKind::VirtualSemi));

    // 5. `return` followed by newline terminates the return statement
    assert!(newline_terminates_stmt(
        &TokenKind::Kw(Keyword::Return),
        &TokenKind::Ident("x".into()),
        0
    ));
}

#[test]
fn keyword_table_round_trips_and_lexes() {
    assert_eq!(Keyword::ALL.len(), 35);
    for &keyword in Keyword::ALL {
        let text = keyword.as_str();
        assert_eq!(Keyword::parse(text), Some(keyword), "`{text}`");
        assert_eq!(TokenKind::Kw(keyword).describe(), text);
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), text, &mut bag);
        assert!(!bag.has_errors(), "`{text}`");
        assert_eq!(
            tokens.first().map(|token| &token.kind),
            Some(&TokenKind::Kw(keyword)),
            "`{text}`"
        );
    }
    assert_eq!(Keyword::parse("actor"), None);
    assert_eq!(Keyword::parse("move"), None);
}

#[test]
fn punctuation_is_described_by_its_quoted_spelling() {
    assert_eq!(PunctKind::ALL.len(), 56);
    for &punct in PunctKind::ALL {
        let kind = TokenKind::from(punct);
        assert_eq!(kind.punct(), Some(punct));
        assert_eq!(kind.describe(), format!("`{}`", punct.text()));
    }
    assert_eq!(TokenKind::LtLtEq.describe(), "`<<=`");
    assert_eq!(TokenKind::Eof.punct(), None);
    assert_eq!(TokenKind::Eof.describe(), "end of file");
    assert_eq!(TokenKind::VirtualSemi.describe(), "newline");
}
