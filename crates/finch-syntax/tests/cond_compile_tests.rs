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
        preprocess_idents(src, TargetEnv::new("Linux", "x86_64")),
        vec!["linux_only", "common"]
    );
}

#[test]
fn cond_compile_arch_arm64_and_x86_64() {
    let src = "\
#if arch(arm64)
neon_path
#elseif arch(x86_64)
sse_path
#endif
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["neon_path"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x86_64")),
        vec!["sse_path"]
    );
}

#[test]
fn cond_compile_boolean_logic_not_and_or_parens() {
    let src = "\
#if os(macOS) && arch(arm64)
apple_silicon
#endif
#if !os(macOS) || arch(x86_64)
non_apple
#endif
#if !(os(Linux) && arch(x86_64))
not_linux_x64
#endif
";
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("macOS", "arm64")),
        vec!["apple_silicon", "not_linux_x64"]
    );
    assert_eq!(
        preprocess_idents(src, TargetEnv::new("Linux", "x86_64")),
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
        preprocess_idents(src, TargetEnv::new("Linux", "x86_64")),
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
        TargetEnv::new("Linux", "x86_64"),
        &mut bag2,
    );
    assert!(!bag2.has_errors(), "{:?}", bag2.diagnostics());
    assert_eq!(linux_ast.decls.len(), 1);
}
