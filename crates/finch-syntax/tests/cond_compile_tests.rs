use finch_syntax::ast::DeclKind;
use finch_syntax::lexer::token::TokenKind;
use finch_syntax::{DiagnosticBag, FileId, TargetEnv, lex, parse_with_target, preprocess};

fn preprocess_idents(src: &str, env: TargetEnv<'_>) -> Vec<String> {
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId::new(0), src, &mut bag);
    let filtered = preprocess(tokens, env, &mut bag);
    assert!(
        !bag.has_errors(),
        "unexpected diagnostics: {:?}",
        bag.diagnostics()
    );
    filtered
        .into_iter()
        .filter_map(|t| match t.kind {
            TokenKind::Ident(s) => Some(s),
            _ => None,
        })
        .collect()
}

#[test]
fn cond_compile_os_macos_and_linux() {
    let src = "\
#if os(macOS)
macos_only
#elseif os(Linux)
linux_only
#else
other_os
#endif
common
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["macos_only", "common"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x64")),
        vec!["linux_only", "common"]
    );
}

#[test]
fn cond_compile_arch_arm64_and_x64() {
    let src = "\
#if arch(arm64)
neon_path
#elseif arch(x64)
sse_path
#endif
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["neon_path"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x64")),
        vec!["sse_path"]
    );
}

#[test]
fn x64_and_legacy_spelling_agree_in_source_and_target_environments() {
    let src = "#if arch(x64) && arch(x86_64)\nwide\n#else\nother\n#endif";
    for arch in ["x64", "x86_64"] {
        assert_eq!(
            preprocess_idents(src, TargetEnv::new("Linux", arch)),
            vec!["wide"]
        );
    }
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "arm64")),
        vec!["other"]
    );
}

#[test]
fn cond_compile_boolean_logic_not_and_or_parens() {
    let src = "\
#if os(macOS) && arch(arm64)
apple_silicon
#endif
#if !os(macOS) || arch(x64)
non_apple
#endif
#if !(os(Linux) && arch(x64))
not_linux_x64
#endif
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["apple_silicon", "not_linux_x64"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x64")),
        vec!["non_apple"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "arm64")),
        vec!["non_apple", "not_linux_x64"]
    );
}

#[test]
fn cond_compile_nested_blocks() {
    let src = "\
#if os(Linux)
    #if arch(arm64)
    linux_arm
    #else
    linux_other
    #endif
#else
    #if arch(arm64)
    mac_arm
    #endif
#endif
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "arm64")),
        vec!["linux_arm"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x64")),
        vec!["linux_other"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["mac_arm"]
    );
}

#[test]
fn cond_compile_rejects_unknown_predicates_and_targets() {
    for bad in [
        "#if debug()\nx\n#endif",
        "#if os(Windows)\nx\n#endif",
        "#if arch(riscv64)\nx\n#endif",
        "#if foo\nx\n#endif",
    ] {
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), bad, &mut bag);
        let _ = preprocess(tokens, TargetEnv::new("macOS", "arm64"), &mut bag);
        assert!(
            bag.has_errors(),
            "expected unknown condition error for `{bad}`"
        );
    }
}

#[test]
fn cond_compile_rejects_unclosed_and_mismatched_directives() {
    for bad in [
        "#if os(macOS)\nlet x = 1",
        "#else\nlet x = 1\n#endif",
        "#endif",
        "#if os(macOS)\na\n#else\nb\n#else\nc\n#endif",
        "#if os(macOS)\na\n#else\nb\n#elseif os(Linux)\nc\n#endif",
    ] {
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), bad, &mut bag);
        let _ = preprocess(tokens, TargetEnv::new("macOS", "arm64"), &mut bag);
        assert!(
            bag.has_errors(),
            "expected directive structure error for `{bad}`"
        );
    }
}

#[test]
fn cond_compile_integrates_with_parser() {
    let src = r#"
#if os(macOS)
func poller() -> String { "kqueue" }
#elseif os(Linux)
func poller() -> String { "epoll" }
#endif
"#;
    let mut bag = DiagnosticBag::new();
    let mac_ast = parse_with_target(
        FileId::new(0),
        src,
        TargetEnv::new("macOS", "arm64"),
        &mut bag,
    );
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    assert_eq!(mac_ast.decls.len(), 1);
    assert!(matches!(mac_ast.decls[0].kind, DeclKind::Func(_)));

    let mut bag2 = DiagnosticBag::new();
    let linux_ast = parse_with_target(
        FileId::new(1),
        src,
        TargetEnv::new("Linux", "x64"),
        &mut bag2,
    );
    assert!(!bag2.has_errors(), "{:?}", bag2.diagnostics());
    assert_eq!(linux_ast.decls.len(), 1);
}

#[test]
fn preprocessing_preserves_token_storage_spans_trivia_and_eof() {
    use finch_syntax::cond_compile::has_directives;
    let file = FileId::new(0);
    let mut bag = DiagnosticBag::new();
    let env = TargetEnv::new("Linux", "arm64");
    let plain = lex(file, "#expect(foo == 1)\n#\"#if\"#", &mut bag);
    assert!(!has_directives(&plain));
    let before = plain.clone();
    let storage = plain.as_ptr();
    let same = preprocess(plain, env, &mut bag);
    assert_eq!(same.as_ptr(), storage);
    assert_eq!(same, before);

    let src = "start\n#if os(macOS)\nignored\n#else\nchosen\n#endif\nend";
    let raw = lex(file, src, &mut bag);
    assert!(has_directives(&raw));
    let storage = raw.as_ptr();
    let expected: Vec<_> = raw.iter().filter(|t| {
        matches!(&t.kind, TokenKind::Eof)
            || matches!(&t.kind, TokenKind::Ident(s) if matches!(s.as_str(), "start" | "chosen" | "end"))
    }).cloned().collect();
    let active = preprocess(raw, env, &mut bag);
    assert_eq!(active.as_ptr(), storage);
    assert_eq!(active, expected);
    assert!(!bag.has_errors());
}
