#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_syntax::ast::*;
use finch_syntax::lexer::token::TokenKind;
use finch_syntax::{DiagnosticBag, FileId, TargetEnv, lex, parse_source, parse_with_target};

fn parse_ok(src: &str) -> SourceFile {
    let mut bag = DiagnosticBag::new();
    let ast = parse_source(FileId::new(0), src, &mut bag);
    assert!(
        !bag.has_errors(),
        "unexpected parse errors:\n{:#?}\nsource:\n{src}",
        bag.diagnostics()
    );
    ast
}

fn parse_err(src: &str) -> DiagnosticBag {
    let mut bag = DiagnosticBag::new();
    let _ = parse_source(FileId::new(0), src, &mut bag);
    assert!(
        bag.has_errors(),
        "expected parse error, but parsed cleanly:\n{src}"
    );
    bag
}

fn first_fn_stmts(src: &str) -> Vec<Stmt> {
    let ast = parse_ok(src);
    match &ast.decls[0].kind {
        DeclKind::Func(f) => f.body.as_ref().expect("fn body").stmts.clone(),
        other => panic!("expected Func decl, got {other:?}"),
    }
}

#[test]
fn triple_optional_and_grouped_optional_types() {
    let ast = parse_ok(
        r#"
func f(_ a: String???, _ b: (any Scored)?, _ c: ((Int) -> Int)?) {}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    // String??? => Optional(Optional(Optional(String)))
    let TypeKind::Optional(l2) = &f.params[0].ty.kind else {
        panic!("expected Optional level 1");
    };
    let TypeKind::Optional(l1) = &l2.kind else {
        panic!("expected Optional level 2");
    };
    assert!(matches!(l1.kind, TypeKind::Optional(_)));

    // (any Scored)? => Optional(Existential([Scored]))
    let TypeKind::Optional(ex) = &f.params[1].ty.kind else {
        panic!("expected Optional existential");
    };
    assert!(matches!(ex.kind, TypeKind::Existential(_)));

    // ((Int) -> Int)? => Optional(Func)
    let TypeKind::Optional(fn_ty) = &f.params[2].ty.kind else {
        panic!("expected Optional func");
    };
    assert!(matches!(fn_ty.kind, TypeKind::Func { .. }));
}

#[test]
fn deeply_nested_generic_closing_gtgt_splits() {
    let ast = parse_ok(
        r#"
func deep(_ a: A<B<C<D>>>, _ b: A<B<C<D<E>>>>) {}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    assert_eq!(f.params.len(), 2);
}

#[test]
fn all_closure_parameter_and_return_forms() {
    let stmts = first_fn_stmts(
        r#"
func closures() {
    let a = { 42 }
    let b = { _ in 1 }
    let c = { view, event in view.render(event) }
    let d = { (x: Int, y: Int) -> Int in x + y }
    let e = { () -> Void in () }
    let f = { (x: Int) in x * 2 }
    let g = values.map { x in inner.map { y in x + y } }
}
"#,
    );
    assert_eq!(stmts.len(), 7);
    let StmtKind::Let {
        init: Some(d_init), ..
    } = &stmts[3].kind
    else {
        panic!("expected let d");
    };
    match &d_init.kind {
        ExprKind::Closure { params, ret_ty, .. } => {
            assert_eq!(params.len(), 2);
            assert!(params[0].ty.is_some());
            assert!(ret_ty.is_some());
        }
        other => panic!("expected Closure, got {other:?}"),
    }
}

#[test]
fn multiline_string_edge_cases_empty_continuation_raw_and_interp_boundaries() {
    let mut bag = DiagnosticBag::new();
    let t_empty = lex(FileId::new(0), "\"\"\"\n\"\"\"", &mut bag);
    assert!(!bag.has_errors());
    assert_eq!(t_empty[0].kind, TokenKind::StringLit(String::new()));

    let t_cont = lex(
        FileId::new(0),
        "\"\"\"\n    hello \\\n    world\n    \"\"\"",
        &mut bag,
    );
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    assert_eq!(t_cont[0].kind, TokenKind::StringLit("hello world".into()));

    let t_raw_ml = lex(
        FileId::new(0),
        "#\"\"\"\n    \\d+\\.finch\n    \"\"\"#",
        &mut bag,
    );
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    assert_eq!(t_raw_ml[0].kind, TokenKind::StringLit(r"\d+\.finch".into()));

    let ast = parse_ok(
        r#"
func ml(_ name: String) {
    let a = f"""
        {name}
        """
    let b = f"""
        Hello, {name}
        """
}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected func");
    };
    assert_eq!(f.body.as_ref().unwrap().stmts.len(), 2);
}

#[test]
fn reject_multiline_string_content_on_opening_line_and_unterminated() {
    let mut b1 = DiagnosticBag::new();
    let _ = lex(FileId::new(0), "\"\"\"bad\n\"\"\"", &mut b1);
    assert!(b1.has_errors());

    let mut b2 = DiagnosticBag::new();
    let _ = lex(FileId::new(0), "\"\"\"\n    unterminated", &mut b2);
    assert!(b2.has_errors());
}

#[test]
fn interpolated_string_parses_nested_and_multiline_expressions() {
    let stmts = first_fn_stmts(
        r#"
func interp(_ a: Int, _ b: Int) {
    let s1 = f"sum = {a + b}"
    let s2 = f"outer {f"inner {a}"}"
    let s3 = f"multi {
        a
        + b
    }"
}
"#,
    );
    assert_eq!(stmts.len(), 3);
    let StmtKind::Let { init: Some(s1), .. } = &stmts[0].kind else {
        panic!("expected let s1");
    };
    match &s1.kind {
        ExprKind::InterpolatedString(parts) => {
            assert_eq!(parts.len(), 2);
            assert!(matches!(&parts[0], StringPart::Literal(l) if l == "sum = "));
            assert!(
                matches!(&parts[1], StringPart::Formatted(f) if matches!(f.value.kind, ExprKind::Binary { op: BinaryOp::Add, .. }))
            );
        }
        other => panic!("expected InterpolatedString, got {other:?}"),
    }
}

#[test]
fn newline_statement_boundaries_prevent_accidental_call_subscript_unary_and_return() {
    let stmts = first_fn_stmts(
        r#"
func boundaries() {
    let a = foo()
    (left, right) = (right, left)
    let b = bar
    [1, 2, 3]
    let c = baz
    -1
    let d = 1 +
        2
    let e = (
        a
        + b
    )
    return
    42
}
"#,
    );
    assert_eq!(stmts.len(), 10, "got stmts: {stmts:#?}");
    assert!(matches!(stmts[1].kind, StmtKind::Assign { .. }));
    assert!(matches!(
        &stmts[3].kind,
        StmtKind::Expr { expr, .. } if matches!(expr.kind, ExprKind::ArrayLit(_))
    ));
    assert!(matches!(
        &stmts[5].kind,
        StmtKind::Expr { expr, .. } if matches!(expr.kind, ExprKind::Unary { op: UnaryOp::Neg, .. })
    ));
    assert!(matches!(stmts[8].kind, StmtKind::Return(None)));
    assert!(matches!(
        &stmts[9].kind,
        StmtKind::Expr { expr, .. } if matches!(expr.kind, ExprKind::IntLit { value: 42, .. })
    ));
}

#[test]
fn compact_semicolon_separated_declarations_and_statements() {
    let ast = parse_ok(
        r#"
struct OrderID { let raw: Int }; struct CustomerID { let raw: Int }
func f() { let a = 1; let b = 2; print(a + b) }
"#,
    );
    assert_eq!(ast.decls.len(), 3);
    let DeclKind::Func(f) = &ast.decls[2].kind else {
        panic!("expected func");
    };
    assert_eq!(f.body.as_ref().unwrap().stmts.len(), 3);
}

#[test]
fn array_dict_tuple_trailing_commas_and_subscripts() {
    let stmts = first_fn_stmts(
        r#"
func collections() {
    let a = [1, 2, 3,]
    let d = ["a": 1, "b": 2,]
    let t = (low: 1, high: 2,)
    var scores: [String: Int?] = [:]
    scores["Ada"] = .some(42)
    scores["Ada"] = nil
}
"#,
    );
    assert_eq!(stmts.len(), 6);
}

#[test]
fn if_let_shorthand_if_case_and_guard_expr() {
    let stmts = first_fn_stmts(
        r#"
func checks(_ score: Int?, _ res: Result<Int, Err>) -> Int? {
    guard score != nil else { return nil }
    if let score {
        print(score)
    }
    if case let .ok(v) = res {
        return .some(v)
    }
    return nil
}
"#,
    );
    assert_eq!(stmts.len(), 4);
    assert!(matches!(
        &stmts[0].kind,
        StmtKind::Guard { conditions, .. } if matches!(conditions[0], IfCondition::Expr(_))
    ));
    assert!(matches!(
        &stmts[2].kind,
        StmtKind::Expr { expr, .. }
            if matches!(&expr.kind, ExprKind::If { conditions, .. } if matches!(conditions[0], IfCondition::Case { .. }))
    ));
}

#[test]
fn reject_zero_param_ungrouped_trailing_closure_in_if() {
    let bag = parse_err(r#"func f() { if items.contains { flag } { print("found") } }"#);
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0110"))
    );
}

#[test]
fn match_with_block_arms_and_literal_patterns() {
    let stmts = first_fn_stmts(
        r#"
func classify(_ n: Int) -> String {
    return match n {
        case -1 => "negative"
        case 0 => {
            let label = "zero"
            label
        }
        case 1 | 2 => "small"
        case _ => "other"
    }
}
"#,
    );
    assert_eq!(stmts.len(), 1);
}

#[test]
fn dotted_impl_target_and_nested_member_doc_comments() {
    let ast = parse_ok(
        r#"
/// Module-level struct doc
pub struct Point {
    /// X coordinate
    pub let x: Int
}

impl geometry.Interval {
    /// Creates an interval
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    /// Computes width
    func width() -> Int { self.high - self.low }
}

enum Color {
    /// Red shade
    case red
}
"#,
    );
    assert_eq!(ast.decls.len(), 3);
    let DeclKind::Type(s) = &ast.decls[0].kind else {
        panic!("expected Struct");
    };
    assert_eq!(s.kind, TypeDeclKind::Struct);
    assert_eq!(s.doc.as_deref(), Some("Module-level struct doc"));
    assert_eq!(s.fields[0].doc.as_deref(), Some("X coordinate"));

    let DeclKind::Impl(imp) = &ast.decls[1].kind else {
        panic!("expected Impl");
    };
    assert!(imp.trait_ref.is_none());
    let ImplItem::Init(init) = &imp.items[0] else {
        panic!("expected Init");
    };
    assert_eq!(init.doc.as_deref(), Some("Creates an interval"));
    let ImplItem::Method(m) = &imp.items[1] else {
        panic!("expected Method");
    };
    assert_eq!(m.doc.as_deref(), Some("Computes width"));

    let DeclKind::Enum(e) = &ast.decls[2].kind else {
        panic!("expected Enum");
    };
    assert_eq!(e.cases[0].doc.as_deref(), Some("Red shade"));
}

#[test]
fn reject_invalid_declaration_modifiers_and_attributes() {
    // init inside trait conformance impl
    let b1 = parse_err("impl Scored for Bonus { init() {} }");
    assert!(
        b1.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0120"))
    );

    // pub on impl
    let b2 = parse_err("pub impl Bonus {}");
    assert!(
        b2.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0121"))
    );

    // pub on import
    let b3 = parse_err("pub import scores");
    assert!(
        b3.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0121"))
    );

    // @Test on struct
    let b4 = parse_err("@Test struct S {}");
    assert!(
        b4.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0122"))
    );

    // unknown attribute
    let b5 = parse_err("@Inline func f() {}");
    assert!(
        b5.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0122"))
    );

    // top-level static func
    let b6 = parse_err("static func f() {}");
    assert!(
        b6.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0121"))
    );

    // computed `let` property
    let b7 = parse_err("struct S { let area: Int { 42 } }");
    assert!(
        b7.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0123"))
    );

    // weak computed property
    let b8 = parse_err("class C { weak var area: Int { 42 } }");
    assert!(
        b8.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0105"))
    );
}

#[test]
fn assignment_variants_and_rejections() {
    let stmts = first_fn_stmts(
        r#"
func assigns() {
    var x = 1
    x += 2
    x -= 1
    x *= 3
    x /= 2
    x %= 2
    (x, _) = pair()
}
"#,
    );
    assert_eq!(stmts.len(), 7);

    // Reject `_ += 1`
    let b1 = parse_err("func f() { _ += 1 }");
    assert!(
        b1.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0107"))
    );

    // Reject `(a, b) += (1, 2)`
    let b2 = parse_err("func f() { (a, b) += (1, 2) }");
    assert!(
        b2.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0107"))
    );

    // Reject standalone `_` expression
    let b3 = parse_err("func f() { _ }");
    assert!(
        b3.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0107"))
    );
}

#[test]
fn bitwise_and_shift_precedence() {
    let stmts = first_fn_stmts(
        r#"
func bits(_ a: Int, _ b: Int, _ c: Int) -> Int {
    let x = ~a & b | c ^ 1
    return a << 2 + 1
}
"#,
    );
    let StmtKind::Return(Some(ret)) = &stmts[1].kind else {
        panic!("expected return");
    };
    // `<<` binds tighter than `+`: `(a << 2) + 1`
    match &ret.kind {
        ExprKind::Binary {
            op: BinaryOp::Add,
            lhs,
            ..
        } => assert!(matches!(
            lhs.kind,
            ExprKind::Binary {
                op: BinaryOp::Shl,
                ..
            }
        )),
        other => panic!("expected (a << 2) + 1, got {other:?}"),
    }
}

#[test]
fn cond_compile_inside_function_body_and_malformed_directive_tails() {
    let src = r#"
func pageSize() -> Int {
#if os(macOS) && arch(arm64)
    return 16384
#else
    return 4096
#endif
}
"#;
    let mut bag = DiagnosticBag::new();
    let mac = parse_with_target(
        FileId::new(0),
        src,
        TargetEnv::new("macOS", "arm64"),
        &mut bag,
    );
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    let DeclKind::Func(f) = &mac.decls[0].kind else {
        panic!("expected func");
    };
    let StmtKind::Return(Some(e)) = &f.body.as_ref().unwrap().stmts[0].kind else {
        panic!("expected return");
    };
    assert!(matches!(e.kind, ExprKind::IntLit { value: 16384, .. }));

    // Malformed directive tails
    for bad in [
        "#if\n#endif",
        "#if os(macOS)\n#else extra\n#endif",
        "#if os(macOS)\n#endif extra",
    ] {
        let mut b = DiagnosticBag::new();
        let _ = parse_with_target(
            FileId::new(0),
            bad,
            TargetEnv::new("macOS", "arm64"),
            &mut b,
        );
        assert!(b.has_errors(), "expected error for `{bad}`");
    }
}

#[test]
fn type_apply_distinct_from_zero_arg_generic_call() {
    let stmts = first_fn_stmts(
        r#"
func specVsCall() {
    let a = Result<Int, Never>.ok(42)
    let b = make<Int>().ok(42)
}
"#,
    );
    assert_eq!(stmts.len(), 2);

    // `Result<Int, Never>.ok(42)` => Call(FieldAccess(TypeApply(Result, [Int, Never]), ok), [42])
    let StmtKind::Let {
        init: Some(a_init), ..
    } = &stmts[0].kind
    else {
        panic!("expected let a");
    };
    let ExprKind::Call {
        callee: a_callee, ..
    } = &a_init.kind
    else {
        panic!("expected Call for a");
    };
    let ExprKind::FieldAccess {
        receiver: a_recv,
        field: a_field,
    } = &a_callee.kind
    else {
        panic!("expected FieldAccess for a");
    };
    assert_eq!(a_field.name, "ok");
    match &a_recv.kind {
        ExprKind::TypeApply { target, type_args } => {
            assert!(matches!(&target.kind, ExprKind::Ident(id) if id.name == "Result"));
            assert_eq!(type_args.len(), 2);
        }
        other => panic!("expected TypeApply for Result<Int, Never>, got {other:?}"),
    }

    // `make<Int>().ok(42)` => Call(FieldAccess(Call(make, [Int], []), ok), [42])
    let StmtKind::Let {
        init: Some(b_init), ..
    } = &stmts[1].kind
    else {
        panic!("expected let b");
    };
    let ExprKind::Call {
        callee: b_callee, ..
    } = &b_init.kind
    else {
        panic!("expected Call for b");
    };
    let ExprKind::FieldAccess {
        receiver: b_recv,
        field: b_field,
    } = &b_callee.kind
    else {
        panic!("expected FieldAccess for b");
    };
    assert_eq!(b_field.name, "ok");
    match &b_recv.kind {
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            assert!(matches!(&callee.kind, ExprKind::Ident(id) if id.name == "make"));
            assert_eq!(type_args.len(), 1);
            assert!(args.is_empty());
        }
        other => panic!("expected zero-arg generic Call for make<Int>(), got {other:?}"),
    }
}

#[test]
fn stray_doc_comments_preserve_statement_boundaries_and_continuations() {
    let stmts = first_fn_stmts(
        r#"
func docBetweenStmts() {
    let x = 1
    /// stray doc note
    -2
    let y = foo()
    /// stray doc note before tuple swap
    (a, b) = (b, a)
    let z = 10 +
    /// stray doc note after trailing continuation op
    20
}
"#,
    );
    assert_eq!(stmts.len(), 5, "got stmts: {stmts:#?}");
    assert!(matches!(
        &stmts[0].kind,
        StmtKind::Let { init: Some(e), .. }
            if matches!(e.kind, ExprKind::IntLit { value: 1, .. })
    ));
    assert!(matches!(
        &stmts[1].kind,
        StmtKind::Expr { expr, .. }
            if matches!(expr.kind, ExprKind::Unary { op: UnaryOp::Neg, .. })
    ));
    assert!(matches!(
        &stmts[3].kind,
        StmtKind::Assign {
            target: AssignTarget::Tuple { .. },
            ..
        }
    ));
    assert!(matches!(
        &stmts[4].kind,
        StmtKind::Let { init: Some(e), .. }
            if matches!(e.kind, ExprKind::Binary { op: BinaryOp::Add, .. })
    ));
}
