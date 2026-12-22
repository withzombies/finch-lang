//! The former interpolation, `"\(value)"`, gives one error for each string.

use finch_syntax::{Diagnostic, DiagnosticBag, FileId, lex, lexer::token::TokenKind};

/// Check the code of each error, the text it points at and its help.
fn errors(source: &str) -> Vec<(String, String, String)> {
    let mut bag = DiagnosticBag::new();
    lex(FileId::new(0), source, &mut bag);
    let describe = |d: &Diagnostic| {
        let at = d.primary_span().map(|span| &source[span.range()]);
        (
            d.code.map(|code| code.to_string()).unwrap_or_default(),
            at.unwrap_or_default().to_owned(),
            d.suggestions
                .first()
                .map_or(String::new(), |help| help.message.clone()),
        )
    };
    bag.diagnostics().iter().map(describe).collect()
}

fn rejects(source: &str, at: &str, help: &str) {
    let found = errors(source);
    assert_eq!(found.len(), 1, "{source}: {found:?}");
    let (code, text, message) = &found[0];
    assert_eq!((code.as_str(), text.as_str()), ("E0014", at), "{source}");
    assert!(message.contains(help), "{source}: {message}");
}

#[test]
fn each_kind_of_string_points_at_the_value_and_shows_the_new_form() {
    rejects(
        r#""Hello, \(name)""#,
        r"\(name)",
        r#"write `f"Hello, {name}"`"#,
    );
    rejects(
        "\"\"\"\n    Hello, \\(name)\n    \"\"\"",
        r"\(name)",
        "put `f` before the opening quote",
    );
    rejects(r##"#"path\\#(name)"#"##, r"\#(name)", "no raw f-string");
    rejects(
        r##"f"{n} \(name)""##,
        r"\(name)",
        r#"write `f"{n} {name}"`"#,
    );
}

#[test]
fn the_message_names_the_spelling_that_was_used() {
    let mut bag = DiagnosticBag::new();
    lex(FileId::new(0), r###""\(a)" #"\#(b)"#"###, &mut bag);
    let messages: Vec<_> = bag.diagnostics().iter().map(|d| &d.message).collect();
    assert_eq!(
        messages,
        [
            r"`\(` does not insert a value",
            r"`\#(` does not insert a value"
        ]
    );
}

#[test]
fn a_plain_backslash_and_parenthesis_in_a_raw_string_is_text() {
    assert_eq!(errors(r##"#"\((\d+)\) \(name)"#"##), []);
}

#[test]
fn the_suggestion_keeps_text_and_expressions_intact() {
    for (old, new) in [
        (r#""{\"id\": \(id)}""#, r#"f"{{\"id\": {id}}}""#),
        (r#""\u{301}{\(n)""#, r#"f"\u{301}{{{n}""#),
        (r#""\(f(a, (b))) \([1, 2])""#, r#"f"{f(a, (b))} {[1, 2]}""#),
        (r#""\(name ?? "none")""#, r#"f"{name ?? "none"}""#),
        // Two braces in a row would mean a literal one.
        (r#""\({ 1 }())""#, r#"f"{ { 1 }()}""#),
    ] {
        let found = errors(old);
        assert_eq!(found.len(), 1, "{old}: {found:?}");
        assert_eq!(found[0].2, format!("write `{new}`"));
        assert_eq!(errors(new), [], "{new}");
    }
}

#[test]
fn several_values_in_one_string_share_an_error() {
    let mut bag = DiagnosticBag::new();
    lex(FileId::new(0), r#""\(a) and \(b)""#, &mut bag);
    let [error] = bag.diagnostics() else {
        panic!("{bag:?}")
    };
    let spans: Vec<_> = error.labels.iter().map(|l| l.span.range()).collect();
    assert_eq!(spans, [1..5, 10..14]);
}

#[test]
fn a_nested_string_is_its_own_mistake() {
    let found = errors(r#""a \("b \(n)") c""#);
    let places: Vec<_> = found.iter().map(|(_, at, _)| at.as_str()).collect();
    assert_eq!(places, [r"\(n)", r#"\("b \(n)")"#]);
    assert_eq!(found[0].2, r#"write `f"b {n}"`"#);
    // An inner f-string is already right.
    rejects(
        r#""a \(f"b {n}") c""#,
        r#"\(f"b {n}")"#,
        r#"`f"a {f"b {n}"} c"`"#,
    );
}

#[test]
fn a_missing_parenthesis_does_not_reach_the_following_lines() {
    for source in [
        "print(\"Hello, \\(name\")\nprint(\"next\")\n",
        "print(\"\\(a \\(b\")\nfunc f(_ a: Int) {}\n",
        "let s = \"\"\"\n    \\(name\n    \"\"\"\nprint(\"next\")\n",
    ] {
        rejects(source, r"\(", "put `f` before");
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), source, &mut bag);
        assert!(tokens.iter().any(|t| matches!(&t.kind,
            TokenKind::StringLit(text) if text == "next")
            || t.kind == TokenKind::Ident("f".into())));
    }
    // This string also lacks its closing quote.
    let found = errors("\"Hello, \\(name)\nlet next = 1");
    let codes: Vec<_> = found.iter().map(|(code, ..)| code.as_str()).collect();
    assert_eq!(codes, ["E0014", "E0003"]);
}

#[test]
fn many_unclosed_values_stay_cheap() {
    // Reading each one again at every level would take 2^64 steps.
    let source = r#""\("#.repeat(2_000);
    let found = errors(&source);
    assert!(found.iter().any(|(code, ..)| code == "E0126"), "{found:?}");
}
