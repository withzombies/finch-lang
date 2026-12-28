#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_syntax::ast::visit::{Visitor, walk_expr};
use finch_syntax::ast::*;
use finch_syntax::lexer::newlines::is_trailing_continuation;
use finch_syntax::lexer::token::{PunctKind, TokenKind};
use finch_syntax::{DiagnosticBag, FileId, parse_source};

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

fn parse_single_expr(expr_src: &str) -> Expr {
    let src = format!("func _test() {{\n    {expr_src}\n}}");
    let stmts = first_fn_stmts(&src);
    assert_eq!(stmts.len(), 1, "expected 1 stmt, got {stmts:#?}");
    match &stmts[0].kind {
        StmtKind::Expr { expr, .. } => expr.clone(),
        other => panic!("expected Expr stmt, got {other:?}"),
    }
}

// =========================================================================
// Declarations: imports, functions, labels, defaults, variadics, @Test, doc
// =========================================================================

#[test]
fn parse_imports_and_module_let() {
    let ast = parse_ok(
        r#"
import scores
import Json.Format

let batchSize = 8 * 4
pub let maxRetries: Int = 3
"#,
    );
    assert_eq!(ast.decls.len(), 4);
    assert!(
        matches!(&ast.decls[0].kind, DeclKind::Import(i) if i.path.as_single() == Some("scores"))
    );
    assert!(matches!(&ast.decls[1].kind, DeclKind::Import(i) if i.path.segments.len() == 2));
    assert!(
        matches!(&ast.decls[2].kind, DeclKind::ModuleLet(m) if !m.is_var && m.name.name == "batchSize")
    );
    assert!(
        matches!(&ast.decls[3].kind, DeclKind::ModuleLet(m) if m.vis.is_pub() && m.ty.is_some())
    );
}

#[test]
fn test_imports_are_distinct_and_cover_the_attribute() {
    let src = "import time\n@Test import helpers.data\n@Test\nimport json";
    let file = parse_ok(src);
    assert_eq!(file.decls.len(), 3);
    for (decl, expected) in file.decls.iter().zip([
        "import time",
        "@Test import helpers.data",
        "@Test\nimport json",
    ]) {
        let DeclKind::Import(import) = &decl.kind else {
            panic!("expected import")
        };
        assert_eq!(import.is_test, expected.starts_with("@Test"));
        assert_eq!(&src[import.span.range()], expected);
    }
    parse_err("@Test pub import json");
}

#[test]
fn parse_func_labels_defaults_variadics_doc_and_test_attr() {
    let ast = parse_ok(
        r#"
/// Returns twice the input using checked arithmetic.
pub func doTheThing(withCollection items: [Int], value: Int = 0, _ rest: Int...) -> Int {
    return items.count + value
}

@Test
func doublesAnInteger() {
    #expect(doubled(21) == 42)
}
"#,
    );
    assert_eq!(ast.decls.len(), 2);

    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    assert_eq!(
        f.doc.as_deref(),
        Some("Returns twice the input using checked arithmetic.")
    );
    assert!(f.vis.is_pub());
    assert!(!f.is_test());
    assert_eq!(f.params.len(), 3);
    assert_eq!(f.params[0].external_label(), Some("withCollection"));
    assert_eq!(f.params[0].int_name.name, "items");
    assert_eq!(f.params[1].external_label(), Some("value"));
    assert!(f.params[1].default.is_some());
    assert_eq!(f.params[2].external_label(), None);
    assert_eq!(f.params[2].int_name.name, "rest");
    assert!(f.params[2].is_variadic);

    let DeclKind::Func(t) = &ast.decls[1].kind else {
        panic!("expected @Test Func");
    };
    assert!(t.is_test());
    let body = t.body.as_ref().unwrap();
    let StmtKind::Expr { expr, .. } = &body.stmts[0].kind else {
        panic!("expected expr stmt");
    };
    match &expr.kind {
        ExprKind::Check { source_text, .. } => assert_eq!(source_text, "doubled(21) == 42"),
        other => panic!("expected #expect, got {other:?}"),
    }
}

#[test]
fn parse_set_literals() {
    let ast = parse_ok("func f() { #{1, 2}; #{}; #{\n1,\n2,\n}; #{#{1}, [2]}; #{1}.count }");
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    let counts: Vec<Option<usize>> = f.body.as_ref().unwrap().stmts[..4]
        .iter()
        .map(|stmt| match &stmt.kind {
            StmtKind::Expr { expr, .. } => match &expr.kind {
                ExprKind::SetLit(items) => Some(items.len()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(counts, [Some(2), Some(0), Some(2), Some(2)]);
}

/// One error at the place, and the declaration after it is still read.
#[test]
fn a_wrong_set_literal_gives_one_error() {
    for (body, at, message) in [
        (
            "#{\"a\": 1, \"b\": 2}",
            ": 1",
            "a set holds items and no entries",
        ),
        ("#{:}", ":}", "a set holds items and no entries"),
        (
            "#foo",
            "#foo",
            "expected `#{...}`, `#expect(...)` or `#require(...)`",
        ),
    ] {
        let source = format!("func f() {{ {body} }}\nfunc g() {{}}");
        let mut bag = DiagnosticBag::new();
        let ast = parse_source(FileId::new(0), &source, &mut bag);
        let [error] = bag.diagnostics() else {
            panic!("{body}: {:#?}", bag.diagnostics());
        };
        assert_eq!(error.message, message, "{body}");
        let start = error.labels[0].span.start.to_usize();
        assert_eq!(start, source.find(at).unwrap(), "{body}");
        assert_eq!(ast.decls.len(), 2, "{body}");
    }
}

#[test]
fn parse_contextual_keyword_labels_for_and_in() {
    let ast = parse_ok(
        r#"
pub func readScore(for id: Int) -> Score? {
    return lookup(for: id)
}
func iterate(_ src: Scores, in scope: Scope) {
    let c = src.cursor(in: scope)
}
"#,
    );
    assert_eq!(ast.decls.len(), 2);
    let DeclKind::Func(f0) = &ast.decls[0].kind else {
        panic!("expected func");
    };
    assert_eq!(f0.params[0].external_label(), Some("for"));
    assert_eq!(f0.params[0].int_name.name, "id");

    let DeclKind::Func(f1) = &ast.decls[1].kind else {
        panic!("expected func");
    };
    assert_eq!(f1.params[1].external_label(), Some("in"));
    assert_eq!(f1.params[1].int_name.name, "scope");
}

#[test]
fn contextual_actor_declarations_and_move_arguments_preserve_names_and_spans() {
    let src = r#"
/// State owned by one actor.
pub actor Queue<T> { var actor: T }
class Job {}
func move(_ actor: Job) -> Job { actor }
func send(actor: Job, move: Job) {
    actor.run()
    queue.submit(move actor, job: move move, actor: move(actor), move: move) { done() }
}
"#;
    let ast = parse_ok(src);
    let DeclKind::Type(queue) = &ast.decls[0].kind else {
        panic!("expected actor");
    };
    assert!(queue.kind == TypeDeclKind::Actor && queue.vis.is_pub());
    assert_eq!(queue.fields[0].name.name, "actor");
    assert_eq!(queue.generics.len(), 1);
    assert_eq!(queue.doc.as_deref(), Some("State owned by one actor."));
    assert!(matches!(&ast.decls[1].kind, DeclKind::Type(c) if c.kind == TypeDeclKind::Class));
    let DeclKind::Func(send) = &ast.decls[3].kind else {
        panic!("expected function");
    };
    let body = send.body.as_ref().unwrap();
    assert_eq!(body.stmts.len(), 2);
    let StmtKind::Expr { expr, .. } = &body.stmts[1].kind else {
        panic!("expected call");
    };
    let ExprKind::Call { args, .. } = &expr.kind else {
        panic!("expected call arguments");
    };
    assert_eq!(args.len(), 5);
    assert_eq!(&src[args[0].span.range()], "move actor");
    assert_eq!(&src[args[1].span.range()], "job: move move");
    for arg in &args[..2] {
        let marker = arg.move_span.unwrap();
        assert_eq!(&src[marker.range()], "move");
        assert!(marker.end < arg.value.span.start);
    }
    assert!(args[2..].iter().all(|a| a.move_span.is_none()));
    assert!(matches!(&args[2].value.kind, ExprKind::Call { .. }));
    assert!(args[4].is_trailing_closure);
}

#[test]
fn move_requires_a_whole_name_at_a_call_site() {
    for stmt in [
        "take(move self.job)",
        "take(move jobs[0])",
        "take(move makeJob())",
        "take(move job + 1)",
        "take(move 3)",
        "let other = move job",
        "return move job",
    ] {
        let bag = parse_err(&format!("func run() {{ {stmt} }}"));
        assert!(
            bag.diagnostics()
                .iter()
                .any(|d| d.code.map(|c| c.as_str()) == Some("E0113")),
            "{stmt}: {bag:?}"
        );
    }
    parse_ok("func run() { let x = move\nprint(x)\nmove(x) }");
    parse_err("actor Job { weak var next: Node? }");
}

#[test]
fn parse_struct_synthesized_traits_defaults_and_computed_property() {
    let ast = parse_ok(
        r#"
pub struct Ticket: Encode, Debug {
    pub let title: String
    let formatVersion: Int = 1
    var revision: Int = 0
    var summary: String { self.title }
}
"#,
    );
    let DeclKind::Type(s) = &ast.decls[0].kind else {
        panic!("expected Struct");
    };
    assert_eq!(s.kind, TypeDeclKind::Struct);
    assert!(s.vis.is_pub());
    assert_eq!(s.synthesized_traits.len(), 2);
    assert_eq!(s.synthesized_traits[0].as_single(), Some("Encode"));
    assert_eq!(s.synthesized_traits[1].as_single(), Some("Debug"));
    assert_eq!(s.fields.len(), 3);
    assert!(s.fields[0].vis.is_pub() && !s.fields[0].is_var);
    assert!(!s.fields[1].vis.is_pub() && s.fields[1].default.is_some());
    assert!(s.fields[2].is_var && s.fields[2].default.is_some());
    assert_eq!(s.computed_props.len(), 1);
    assert_eq!(s.computed_props[0].name.name, "summary");
    assert!(s.computed_props[0].body.single_expr().is_some());
}

#[test]
fn parse_class_with_weak_var_property() {
    let ast = parse_ok(
        r#"
class Node {
    let name: String
    var children: [Node]
    weak var parent: Node?
}
"#,
    );
    let DeclKind::Type(c) = &ast.decls[0].kind else {
        panic!("expected Class");
    };
    assert_eq!(c.kind, TypeDeclKind::Class);
    assert_eq!(c.fields.len(), 3);
    assert!(!c.fields[0].is_weak);
    assert!(c.fields[1].is_var && !c.fields[1].is_weak);
    assert!(c.fields[2].is_var && c.fields[2].is_weak);
}

#[test]
fn parse_enum_with_payloads_synthesis_and_empty_never() {
    let ast = parse_ok(
        r#"
pub enum Never {}

enum Lookup<T>: Debug {
    case found(T)
    case absent
    case stale(T, Int)
}
"#,
    );
    assert_eq!(ast.decls.len(), 2);
    let DeclKind::Enum(never) = &ast.decls[0].kind else {
        panic!("expected Enum Never");
    };
    assert!(never.vis.is_pub());
    assert!(never.cases.is_empty());

    let DeclKind::Enum(lookup) = &ast.decls[1].kind else {
        panic!("expected Enum Lookup");
    };
    assert_eq!(lookup.generics.len(), 1);
    assert_eq!(lookup.synthesized_traits.len(), 1);
    assert_eq!(lookup.cases.len(), 3);
    assert_eq!(lookup.cases[0].payload.len(), 1);
    assert_eq!(lookup.cases[1].payload.len(), 0);
    assert_eq!(lookup.cases[2].payload.len(), 2);
}

#[test]
fn parse_trait_with_associatedtype_default_body_and_static_func() {
    let ast = parse_ok(
        r#"
trait Iterable {
    associatedtype Iter: Cursor
    func cursor(in scope: Scope) -> Iter
}

trait Decode {
    static func decode<D: Decoder>(from reader: D) -> Result<Self, DecodeError>
}

trait Scored {
    func points() -> Int
    func label() -> String {
        f"{self.points()} points"
    }
}
"#,
    );
    assert_eq!(ast.decls.len(), 3);

    let DeclKind::Trait(it) = &ast.decls[0].kind else {
        panic!("expected Trait Iterable");
    };
    assert_eq!(it.assoc_types.len(), 1);
    assert_eq!(it.assoc_types[0].name.name, "Iter");
    assert_eq!(it.assoc_types[0].bounds.len(), 1);
    assert_eq!(it.methods.len(), 1);
    assert!(it.methods[0].body.is_none());

    let DeclKind::Trait(dec) = &ast.decls[1].kind else {
        panic!("expected Trait Decode");
    };
    assert!(dec.methods[0].is_static);

    let DeclKind::Trait(scored) = &ast.decls[2].kind else {
        panic!("expected Trait Scored");
    };
    assert!(scored.methods[0].body.is_none());
    assert!(scored.methods[1].body.is_some());
}

#[test]
fn parse_inherent_and_conformance_impls_and_typealias() {
    let ast = parse_ok(
        r#"
pub typealias Map<K, V> = Dictionary<K, V>

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}

impl<T: Json.Serialize> Json.Serialize for Array<T> {
    func toJson() -> String {
        let parts = self.map { element in element.toJson() }
        return "[" + parts.join(",") + "]"
    }
}
"#,
    );
    assert_eq!(ast.decls.len(), 3);
    assert!(matches!(&ast.decls[0].kind, DeclKind::TypeAlias(ta) if ta.generics.len() == 2));

    let DeclKind::Impl(inherent) = &ast.decls[1].kind else {
        panic!("expected inherent Impl");
    };
    assert!(inherent.trait_ref.is_none());
    assert_eq!(inherent.items.len(), 2);
    assert!(matches!(inherent.items[0], ImplItem::Init(_)));
    assert!(matches!(&inherent.items[1], ImplItem::Method(m) if m.is_static && m.vis.is_pub()));

    let DeclKind::Impl(conf) = &ast.decls[2].kind else {
        panic!("expected conformance Impl");
    };
    assert_eq!(conf.generics.len(), 1);
    assert!(conf.trait_ref.is_some());
    assert_eq!(conf.trait_ref.as_ref().unwrap().path.segments.len(), 2);
}

// =========================================================================
// Types & where clauses
// =========================================================================

#[test]
fn legacy_sending_annotations_point_to_the_call_site() {
    for decl in [
        "func f(_ value: sending Job) {}",
        "func f() -> sending Job { make() }",
        "typealias Callback = (sending Job) -> Int",
        "typealias Callback = (Int) -> sending [Job]",
        "typealias JobList = Array<sending Job>",
    ] {
        let bag = parse_err(decl);
        assert_eq!(bag.len(), 1, "{bag:?}");
        assert_eq!(bag.diagnostics()[0].code.map(|c| c.as_str()), Some("E0108"));
    }
    parse_ok("func sending(_ value: Int) -> Int { value }");
}

#[test]
fn parse_all_type_expressions_and_nested_generics() {
    let ast = parse_ok(
        r#"
func checkTypes<A: Iterable, B: Iterable>(
    _ a: Int?,
    _ b: String??,
    _ c: [Int],
    _ d: [String: Int?],
    _ e: (),
    _ f: (Int, String),
    _ g: (low: Int, high: Int),
    _ h: (Int, String) -> Bool,
    _ i: any Scored & Send,
    _ j: Result<Int, CancellationError<DbError>>
) -> (A.Iter.Item, B.Iter.Item)
    where A.Iter.Item == B.Iter.Item, A.Iter.Item: Scored & Send {
    return ()
}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    assert_eq!(f.params.len(), 10);
    assert!(matches!(f.params[0].ty.kind, TypeKind::Optional(_)));
    assert!(matches!(
        &f.params[1].ty.kind,
        TypeKind::Optional(inner) if matches!(inner.kind, TypeKind::Optional(_))
    ));
    assert!(matches!(f.params[2].ty.kind, TypeKind::Array(_)));
    assert!(matches!(f.params[3].ty.kind, TypeKind::Dict { .. }));
    assert!(matches!(&f.params[4].ty.kind, TypeKind::Tuple(v) if v.is_empty()));
    assert!(matches!(&f.params[5].ty.kind, TypeKind::Tuple(v) if v.len() == 2));
    assert!(
        matches!(&f.params[6].ty.kind, TypeKind::Tuple(v) if v[0].label.as_ref().unwrap().name == "low")
    );
    assert!(matches!(&f.params[7].ty.kind, TypeKind::Func { params, .. } if params.len() == 2));
    assert!(matches!(&f.params[8].ty.kind, TypeKind::Existential(b) if b.len() == 2));
    assert!(matches!(
        &f.params[9].ty.kind,
        TypeKind::Path { segments } if segments[0].name.name == "Result" && segments[0].args.len() == 2
    ));

    let wc = f.where_clause.as_ref().expect("where clause");
    assert_eq!(wc.predicates.len(), 2);
    assert!(matches!(wc.predicates[0], WherePredicate::Equal { .. }));
    assert!(matches!(&wc.predicates[1], WherePredicate::Bound { bounds, .. } if bounds.len() == 2));
}

#[test]
fn parse_multiline_return_arrow_and_where_clause() {
    let ast = parse_ok(
        r#"
func readValue<T: Decode, D: Decoder>(from reader: D)
    -> Result<T, DecodeError> {
    T.decode(from: reader)
}

func drain<C: Cursor, D: Sink>(_ cursor: C, into sink: D)
    where C.Item == D.Input {
    while let item = cursor.next() {
        sink.write(item)
    }
}
"#,
    );
    assert_eq!(ast.decls.len(), 2);
    let DeclKind::Func(f0) = &ast.decls[0].kind else {
        panic!("expected func");
    };
    assert!(f0.ret_ty.is_some());
    let DeclKind::Func(f1) = &ast.decls[1].kind else {
        panic!("expected func");
    };
    assert!(f1.where_clause.is_some());
}

// =========================================================================
// Pratt precedence, optional chaining vs grouped propagation, selectors
// =========================================================================

#[test]
fn pratt_precedence_and_associativity() {
    // 1 + 2 * 3 => 1 + (2 * 3)
    let e = parse_single_expr("1 + 2 * 3");
    match e.kind {
        ExprKind::Binary {
            op: BinaryOp::Add,
            rhs,
            ..
        } => assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: BinaryOp::Mul,
                ..
            }
        )),
        other => panic!("unexpected expr: {other:?}"),
    }

    // Right-associative `??`: a ?? b ?? c => a ?? (b ?? c)
    let c = parse_single_expr("a ?? b ?? c");
    match c.kind {
        ExprKind::Binary {
            op: BinaryOp::Coalesce,
            rhs,
            ..
        } => assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                ..
            }
        )),
        other => panic!("unexpected coalesce: {other:?}"),
    }

    // Wrapping arithmetic `&+`, `&-`, `&*`
    let w = parse_single_expr("a &+ b &* c &- d");
    assert!(matches!(
        w.kind,
        ExprKind::Binary {
            op: BinaryOp::WrapSub,
            ..
        }
    ));

    // Comparison vs logical: `value < 1 || value > 65535`
    let cmp = parse_single_expr("value < 1 || value > 65535");
    assert!(matches!(
        cmp.kind,
        ExprKind::Binary {
            op: BinaryOp::Or,
            ..
        }
    ));

    // Range binds looser than addition: `0..<limit + 1`
    let rng = parse_single_expr("0..<limit + 1");
    match rng.kind {
        ExprKind::Binary {
            op: BinaryOp::RangeHalfOpen,
            rhs,
            ..
        } => assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: BinaryOp::Add,
                ..
            }
        )),
        other => panic!("unexpected range: {other:?}"),
    }
}

#[test]
fn optional_chaining_vs_grouped_propagation() {
    // `fetchUser()?.name` MUST parse strictly as OptionalChain
    let chain = parse_single_expr("fetchUser()?.name");
    match chain.kind {
        ExprKind::OptionalChain { receiver, member } => {
            assert!(matches!(receiver.kind, ExprKind::Call { .. }));
            assert!(matches!(member, OptionalMember::Field(id) if id.name == "name"));
        }
        other => panic!("expected OptionalChain, got {other:?}"),
    }

    // `(fetchUser()?).name` MUST parse as FieldAccess over Grouped(Propagate(Call))
    let grouped = parse_single_expr("(fetchUser()?).name");
    match grouped.kind {
        ExprKind::FieldAccess { receiver, field } => {
            assert_eq!(field.name, "name");
            match receiver.kind {
                ExprKind::Grouped(inner) => {
                    assert!(matches!(inner.kind, ExprKind::Propagate(_)));
                }
                other => panic!("expected Grouped(Propagate), got {other:?}"),
            }
        }
        other => panic!("expected FieldAccess, got {other:?}"),
    }

    // Reject `fetchUser()? .name` (whitespace cannot substitute for grouping)
    let bag = parse_err("func f() { let x = fetchUser()? .name }");
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.message.contains("parentheses")),
        "expected parentheses diagnostic, got {:?}",
        bag.diagnostics()
    );
}

#[test]
fn postfix_force_unwrap_vs_prefix_not() {
    let e = parse_single_expr("!user.active");
    assert!(matches!(
        e.kind,
        ExprKind::Unary {
            op: UnaryOp::Not,
            ..
        }
    ));

    let u = parse_single_expr("child.parent!");
    assert!(matches!(u.kind, ExprKind::ForceUnwrap(_)));

    // Chained tuple index `nested.0.1`
    let t = parse_single_expr("nested.0.1");
    match t.kind {
        ExprKind::TupleIndex {
            receiver, index: 1, ..
        } => assert!(matches!(
            receiver.kind,
            ExprKind::TupleIndex { index: 0, .. }
        )),
        other => panic!("expected nested TupleIndex, got {other:?}"),
    }

    // Each `?.` handles one layer: `b?.0.1` is an optional `.0` and a plain
    // `.1`, as `b?.first.second` is.
    let t = parse_single_expr("b?.0.1");
    match t.kind {
        ExprKind::TupleIndex {
            receiver, index: 1, ..
        } => match receiver.kind {
            ExprKind::OptionalChain { receiver, member } => {
                assert!(matches!(receiver.kind, ExprKind::Ident(name) if name.name == "b"));
                assert!(matches!(
                    member,
                    OptionalMember::TupleIndex { index: 0, .. }
                ));
            }
            other => panic!("expected an optional `.0`, got {other:?}"),
        },
        other => panic!("expected a plain `.1`, got {other:?}"),
    }
}

/// Every binary operator continues the expression on the next line, and the
/// parser reads the same table.
#[test]
fn every_binary_operator_continues_a_line() {
    let mut operators = 0;
    for &punct in PunctKind::ALL {
        let kind = TokenKind::from(punct);
        if BinaryOp::from_token(&kind).is_none() {
            continue;
        }
        operators += 1;
        assert!(is_trailing_continuation(&kind), "{}", kind.describe());
        let source = format!("a {}\n    b", punct.text());
        assert!(
            matches!(parse_single_expr(&source).kind, ExprKind::Binary { .. }),
            "{source}"
        );
    }
    assert_eq!(operators, 24);
    assert!(is_trailing_continuation(&TokenKind::Tilde));
}

/// The messages and places of the errors in `source`.
fn errors_of(source: &str) -> Vec<(&'static str, String, u32)> {
    parse_err(source)
        .diagnostics()
        .iter()
        .map(|d| {
            let at = d.primary_span().unwrap().start.0;
            (d.code.unwrap().0, d.message.clone(), at)
        })
        .collect()
}

/// A list that the file ends in reports its closing token once, and no item.
#[test]
fn a_list_cut_off_by_the_end_of_the_file_reports_its_closing_token() {
    assert_eq!(
        errors_of("let a = ["),
        [("E0100", "expected `]`, found end of file".to_string(), 9)]
    );
    assert_eq!(
        errors_of("let a = [1"),
        [("E0100", "expected `]`, found end of file".to_string(), 10)]
    );
    assert_eq!(
        errors_of("let a = f("),
        [("E0100", "expected `)`, found end of file".to_string(), 10)]
    );
    // An entry needs its colon and its value where the first item had them.
    assert_eq!(
        errors_of("let a = [1: 2, 3]"),
        [
            ("E0100", "expected `:`, found `]`".to_string(), 16),
            ("E0106", "expected expression, found `]`".to_string(), 16),
        ]
    );
    assert_eq!(
        errors_of("let a = [1, 2: 3]").first(),
        Some(&("E0100", "expected `]`, found `:`".to_string(), 13))
    );
}

/// Both generic lists report a missing `>` in the same words.
#[test]
fn a_generic_list_reports_its_missing_close() {
    assert_eq!(
        errors_of("func f<T, U(x: T) {}"),
        [(
            "E0101",
            "expected `>` to close generic parameter list, found `(`".to_string(),
            11
        )]
    );
    let errors = errors_of("let a: Box<Int, String = 1");
    assert_eq!(
        errors.first(),
        Some(&(
            "E0101",
            "expected `>` to close generic argument list, found `=`".to_string(),
            23
        ))
    );
}

#[test]
fn oversized_tuple_index_labels_only_the_bad_position() {
    for (expr, bad) in [
        ("a.4294967296", "4294967296"),
        ("b?.0x1_0000_0001", "0x1_0000_0001"),
        ("c.4294967297.1", "4294967297"),
        ("d.0.4294967298", "4294967298"),
    ] {
        let source = format!("func test() {{ let _ = {expr} }}");
        let errors = parse_err(&source);
        let [error] = errors.diagnostics() else {
            panic!("expected a single error for {expr}: {errors:?}")
        };
        assert_eq!(error.code.unwrap().0, "E0127");
        assert_eq!(&source[error.primary_span().unwrap().range()], bad);
    }
}

#[test]
fn generic_call_disambiguation_vs_less_than() {
    let gen_call = parse_single_expr("conn.queryOne<User>(sql)");
    match gen_call.kind {
        ExprKind::Call {
            type_args, args, ..
        } => {
            assert_eq!(type_args.len(), 1);
            assert_eq!(args.len(), 1);
        }
        other => panic!("expected generic Call, got {other:?}"),
    }

    // `a < b && c > d` must NOT be misparsed as a generic argument list!
    let cmp = parse_single_expr("a < b && c > d");
    assert!(matches!(
        cmp.kind,
        ExprKind::Binary {
            op: BinaryOp::And,
            ..
        }
    ));
}

#[test]
fn parse_bound_and_unbound_method_selectors() {
    let bound = parse_single_expr("cache.lookup(for:)");
    match bound.kind {
        ExprKind::MethodSelector {
            receiver,
            name,
            labels,
        } => {
            assert!(receiver.is_some());
            assert_eq!(name.name, "lookup");
            assert_eq!(labels.len(), 1);
            assert!(matches!(&labels[0], SelectorLabel::Named(id) if id.name == "for"));
        }
        other => panic!("expected MethodSelector, got {other:?}"),
    }

    let unbound = parse_single_expr("scoped(_:onExit:)");
    match unbound.kind {
        ExprKind::MethodSelector {
            receiver,
            name,
            labels,
        } => {
            assert!(receiver.is_none());
            assert_eq!(name.name, "scoped");
            assert_eq!(labels.len(), 2);
            assert!(matches!(labels[0], SelectorLabel::Unnamed(_)));
            assert!(matches!(&labels[1], SelectorLabel::Named(id) if id.name == "onExit"));
        }
        other => panic!("expected MethodSelector, got {other:?}"),
    }

    let self_bound = parse_single_expr("self.render(_:)");
    assert!(matches!(self_bound.kind, ExprKind::MethodSelector { .. }));
}

// =========================================================================
// Trailing closures & control-flow brace rule
// =========================================================================

#[test]
fn parse_multiple_trailing_closures_with_outer_propagate() {
    // From historical design archive: `book/plan.md` line 402: trailing `?` wraps the ENTIRE call!
    let e = parse_single_expr(
        r#"retry(attempts: 3) {
            fetchPage(id)
        } when: { err in
            err.isTransient
        }?"#,
    );
    match e.kind {
        ExprKind::Propagate(inner) => match inner.kind {
            ExprKind::Call { callee, args, .. } => {
                assert!(matches!(callee.kind, ExprKind::Ident(id) if id.name == "retry"));
                assert_eq!(args.len(), 3);
                assert_eq!(args[0].label.as_ref().unwrap().name, "attempts");
                assert!(!args[0].is_trailing_closure);
                assert!(args[1].label.is_none());
                assert!(args[1].is_trailing_closure);
                assert_eq!(args[2].label.as_ref().unwrap().name, "when");
                assert!(args[2].is_trailing_closure);
            }
            other => panic!("expected Call inside Propagate, got {other:?}"),
        },
        other => panic!("expected outer Propagate, got {other:?}"),
    }
}

#[test]
fn parse_scoped_and_chained_methods_after_trailing_closure() {
    let scoped_expr = parse_single_expr(
        r#"scoped(acquire: tracer.startSpan) { span in
            span.record(request.id)
            return handle(request)
        } onExit: { span in
            span.finish()
        }"#,
    );
    match scoped_expr.kind {
        ExprKind::Call { args, .. } => {
            assert_eq!(args.len(), 3);
            assert_eq!(args[0].label.as_ref().unwrap().name, "acquire");
            assert!(args[1].label.is_none() && args[1].is_trailing_closure);
            assert_eq!(args[2].label.as_ref().unwrap().name, "onExit");
            assert!(args[2].is_trailing_closure);
        }
        other => panic!("expected scoped Call, got {other:?}"),
    }

    // Method chain across newline after trailing closure (`guide/src/green-threads.md:245`)
    let chained = parse_single_expr(
        r#"profiles.call { cache in cache.lookup(for: profile.id) }
            .mapError { reason in AppError.service(reason) }?"#,
    );
    assert!(matches!(chained.kind, ExprKind::Propagate(_)));
}

#[test]
fn reject_unlabeled_second_trailing_closure() {
    let bag = parse_err(
        r#"
func f() {
    let page = retry { fetchPage(id) } { error in error.isTransient }
}
"#,
    );
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.message.contains("label")),
        "expected missing label diagnostic, got {:?}",
        bag.diagnostics()
    );
}

#[test]
fn control_flow_brace_rule_accepts_parenthesized_and_next_line_braces() {
    let ast = parse_ok(
        r#"
func testBraces() {
    if ready() { start() }
    if users.contains({ user in user.active }) {
        print("found")
    }
    if (users.contains { user in user.active }) {
        print("found")
    }
    if users.contains(x)
    {
        print("next line")
    }
    while (items.contains { item in item.ready })
    {
        step()
    }
    for item in (items.filter { x in x.ok })
    {
        print(item)
    }
    match (lookup(id))
    {
        case .none => 0
        case let .some(v) => v
    }
}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected func");
    };
    assert_eq!(f.body.as_ref().unwrap().stmts.len(), 7);
}

#[test]
fn control_flow_brace_rule_rejects_ungrouped_trailing_closure_with_suggestion() {
    let cases = [
        "func f() { if users.contains { user in user.active } { print(\"found\") } }",
        "func f() { while users.contains { user in user.active } { step() } }",
        "func f() { for x in users.filter { user in user.active } { print(x) } }",
        "func f() { match users.find { user in user.active } { case .none => 0 } }",
    ];
    for src in cases {
        let bag = parse_err(src);
        let has_targeted = bag.diagnostics().iter().any(|d| {
            d.code.map(|c| c.as_str()) == Some("E0110")
                && d.suggestions
                    .iter()
                    .any(|s| s.message.contains("parentheses"))
        });
        assert!(
            has_targeted,
            "expected E0110 parentheses suggestion for `{src}`, got: {:#?}",
            bag.diagnostics()
        );
    }
}

// =========================================================================
// Statements: par let, guard, if let chains, while let, for, match, swaps
// =========================================================================

#[test]
fn parse_par_let_with_and_without_propagation() {
    let stmts = first_fn_stmts(
        r#"
func checkout() -> Result<Order, CheckoutError> {
    par let user = fetchUser(for: id)?
    par let cart = fetchCart(for: id)
    return .ok(Checkout(user: user, cart: cart))
}
"#,
    );
    assert_eq!(stmts.len(), 3);
    match &stmts[0].kind {
        StmtKind::ParLet {
            name,
            init,
            propagate_span,
            ..
        } => {
            assert_eq!(name.name, "user");
            assert!(propagate_span.is_some());
            assert!(matches!(init.kind, ExprKind::Call { .. }));
        }
        other => panic!("expected ParLet, got {other:?}"),
    }
    match &stmts[1].kind {
        StmtKind::ParLet {
            name,
            propagate_span,
            ..
        } => {
            assert_eq!(name.name, "cart");
            assert!(propagate_span.is_none());
        }
        other => panic!("expected ParLet, got {other:?}"),
    }
}

#[test]
fn parse_guard_if_let_chains_while_let_and_for() {
    let stmts = first_fn_stmts(
        r#"
func controlFlow(_ score: Int?, _ scores: [String: Int]) -> String {
    guard let score else { return "No score" }
    guard let found = lookup(for: score), found > 0 else { return "Invalid" }
    if let a = first(), let b = second(), a < b {
        print(a)
    } else if score == 0 {
        print("zero")
    } else {
        print("other")
    }
    while let delivery = jobs.next()? {
        if delivery.skip { continue }
        break
    }
    for (name, value) in scores {
        print(name)
    }
    return "done"
}
"#,
    );
    assert_eq!(stmts.len(), 6);
    assert!(matches!(
        &stmts[0].kind,
        StmtKind::Guard { conditions, .. }
            if matches!(&conditions[0], IfCondition::Let { pattern, value: None, .. } if matches!(&pattern.kind, PatternKind::Binding { name, .. } if name.name == "score"))
    ));
    assert!(matches!(
        &stmts[1].kind,
        StmtKind::Guard { conditions, .. } if conditions.len() == 2
    ));
    assert!(matches!(
        &stmts[3].kind,
        StmtKind::While { conditions, .. }
            if matches!(&conditions[0], IfCondition::Let { value: Some(v), .. } if matches!(v.kind, ExprKind::Propagate(_)))
    ));
    assert!(matches!(
        &stmts[4].kind,
        StmtKind::For { pattern, .. } if matches!(pattern.kind, PatternKind::Tuple(_))
    ));
}

#[test]
fn parse_match_with_nested_patterns_literals_or_and_guards() {
    let e = parse_single_expr(
        r#"match findUser(for: id) {
            case let .ok(.some(user)) if user.active => user.name
            case .ok(.some(_)) => "Inactive"
            case .ok(.none) => "Guest"
            case .err(.timeout) | .err(.busy) => "Retry"
            case let .err(reason) => describe(reason)
        }"#,
    );
    let ExprKind::Match { arms, .. } = e.kind else {
        panic!("expected Match");
    };
    assert_eq!(arms.len(), 5);
    assert!(arms[0].guard.is_some());
    assert!(matches!(
        &arms[0].pattern.kind,
        PatternKind::EnumCase {
            case_name,
            has_leading_let: true,
            ..
        } if case_name.name == "ok"
    ));
    assert!(matches!(&arms[3].pattern.kind, PatternKind::Or(alts) if alts.len() == 2));
}

#[test]
fn parse_tuple_destructuring_swap_and_wildcard_discard() {
    let stmts = first_fn_stmts(
        r#"
func swaps() {
    let (minimum, maximum) = bounds(9, 2)
    var left = minimum
    var right = maximum
    (left, right) = (right, left)
    _ = mine.add(1)
    left += 1
}
"#,
    );
    assert_eq!(stmts.len(), 6);
    assert!(matches!(
        &stmts[0].kind,
        StmtKind::Let { pattern, .. } if matches!(pattern.kind, PatternKind::Tuple(_))
    ));
    assert!(matches!(
        &stmts[3].kind,
        StmtKind::Assign {
            target: AssignTarget::Tuple { elems, .. },
            op: AssignOp::Assign,
            ..
        } if elems.len() == 2
    ));
    assert!(matches!(
        &stmts[4].kind,
        StmtKind::Assign {
            target: AssignTarget::Wildcard(_),
            op: AssignOp::Assign,
            ..
        }
    ));
    assert!(matches!(
        &stmts[5].kind,
        StmtKind::Assign {
            op: AssignOp::AddAssign,
            ..
        }
    ));
}

#[test]
fn parse_non_keyword_identifier_bindings_from_plan() {
    let stmts = first_fn_stmts(
        r#"
func nonKeywords() {
    let type = 42
    let newtype = 42
    let scoped = true
    let onExit = 1
    let withScope = 2
    let async = 3
    let await = 4
    let try = 5
    let catch = 6
    let throw = 7
    let throws = 8
    let defer = 9
    let mutating = 10
}
"#,
    );
    assert_eq!(stmts.len(), 13);
}

// =========================================================================
// Explicit syntax Reject cases from brief and book
// =========================================================================

#[test]
fn reject_type_in_trait_suggests_associatedtype() {
    let bag = parse_err(
        r#"
trait Cursor {
    type Item
    func next() -> Item?
}
"#,
    );
    let diag = bag
        .diagnostics()
        .iter()
        .find(|d| d.code.map(|c| c.as_str()) == Some("E0124"))
        .expect("expected E0124 diagnostic");
    assert!(
        diag.suggestions
            .iter()
            .any(|s| s.message.contains("associatedtype Item")),
        "expected suggestion to use `associatedtype Item`, got {diag:?}"
    );
}

#[test]
fn reject_explicit_associatedtype_in_impl() {
    let bag = parse_err(
        r#"
impl Cursor for ScoreCursor {
    associatedtype Item = Int
    func next() -> Int? { nil }
}
"#,
    );
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0125"))
    );
}

#[test]
fn reject_standalone_pub_init_outside_impl() {
    let bag = parse_err(
        r#"
pub init(x: Int) {
    self.x = x
}
"#,
    );
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0120"))
    );
}

#[test]
fn reject_invalid_weak_usages() {
    // weak in parameter type
    let b1 = parse_err("func show(_ node: weak Node) {}");
    assert!(
        b1.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0105"))
    );

    // weak in struct
    let b2 = parse_err("struct S { weak var parent: Node? }");
    assert!(
        b2.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0105"))
    );

    // weak let in class
    let b3 = parse_err("class C { weak let parent: Node? }");
    assert!(
        b3.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0105"))
    );

    // weak local
    let b4 = parse_err("func f() { weak var x: Node? = nil }");
    assert!(
        b4.diagnostics()
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some("E0105"))
    );
}

// =========================================================================
// Error recovery, Visitor, and full realistic Finch programs
// =========================================================================

fn recover_match(src: &str) -> (Vec<MatchArm>, DiagnosticBag) {
    let mut bag = DiagnosticBag::new();
    let ast = parse_source(FileId::new(0), src, &mut bag);
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected function")
    };
    let statements = &f.body.as_ref().unwrap().stmts;
    assert_eq!(statements.len(), 1, "{src}");
    let StmtKind::Expr { expr, .. } = &statements[0].kind else {
        panic!("expected expression in {src}")
    };
    let ExprKind::Match { arms, .. } = &expr.kind else {
        panic!("expected match in {src}")
    };
    (arms.clone(), bag)
}

fn recover_missing_case(src: &str) -> Vec<MatchArm> {
    let (arms, bag) = recover_match(src);
    let errors = bag.diagnostics();
    assert_eq!(errors.len(), 1, "{src}\n{errors:#?}");
    assert!(errors[0].message.contains("expected case"));
    assert_eq!(&src[errors[0].primary_span().unwrap().range()], "x");
    arms
}

#[test]
fn ambiguous_match_range_and_else_each_get_one_actionable_error() {
    let src = "func f() { match myVar { case 0..5 => .first case 6 => .second else => .third } }";
    let (arms, bag) = recover_match(src);
    let errors = bag.diagnostics();
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert_eq!(&src[errors[0].primary_span().unwrap().range()], "..");
    let help = &errors[0].suggestions;
    assert_eq!(help.len(), 2);
    assert!(
        help[0]
            .message
            .contains("case let n if (0...5).contains(n) =>")
    );
    assert!(
        help[1]
            .message
            .contains("case let n if (0..<5).contains(n) =>")
    );
    assert_eq!(&src[errors[1].primary_span().unwrap().range()], "else");
    let fix = &errors[1].suggestions[0];
    assert!(fix.message.contains("case _ =>"));
    assert_eq!(fix.edits[0].text, "case _");
    assert_eq!(&src[fix.edits[0].span.range()], "else");
    assert_eq!(arms.len(), 2);
    assert_eq!(&src[arms[0].span.range()], "case 6 => .second");
    assert!(matches!(arms[1].pattern.kind, PatternKind::Error));
    assert_eq!(&src[arms[1].body.span.range()], ".third");
}

#[test]
fn range_guard_help_preserves_the_written_bounds_and_inclusivity() {
    for (range, operator) in [
        ("0...5", "..."),
        ("0..<6", "..<"),
        ("-4...-1", "..."),
        ("0x10..<0x20", "..<"),
    ] {
        let src = format!("func f() {{ match n {{ case {range} => 1\n case _ => 2 }} }}");
        let (arms, bag) = recover_match(&src);
        let errors = bag.diagnostics();
        assert_eq!(errors.len(), 1, "{src}\n{errors:#?}");
        assert_eq!(&src[errors[0].primary_span().unwrap().range()], operator);
        let guard = format!("case let n if ({range}).contains(n) =>");
        assert_eq!(errors[0].suggestions.len(), 1);
        assert!(errors[0].suggestions[0].message.contains(&guard));
        assert_eq!(arms.len(), 1);
        assert_eq!(&src[arms[0].span.range()], "case _ => 2");
        parse_ok(&src.replace(&format!("case {range} =>"), &guard));
    }
}

#[test]
fn match_recovery_reports_neighboring_fallback_and_skips_nested_cases() {
    let src = "func f() {
        match input {
            case 0... => match inner { case 1 => 42 case _ => 0 }
            else => if ready { 2 } else { 3 }
            case _ => 4
        }
    }";
    let (arms, bag) = recover_match(src);
    let errors = bag.diagnostics();
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert_eq!(&src[errors[0].primary_span().unwrap().range()], "...");
    assert_eq!(&src[errors[1].primary_span().unwrap().range()], "else");
    assert_eq!(arms.len(), 1);
    assert_eq!(&src[arms[0].span.range()], "case _ => 4");
}

#[test]
fn missing_case_recovers_the_next_arm_at_the_same_depth() {
    for invalid in [
        "\n x => 1\n",
        "x => 1, ",
        "x => 1; ",
        "\n x => if\n",
        "\n x => match nested { case 1 => 9 case _ => 3 }\n",
        "\n x => if case .some(_) = nested { 1 } else { 0 }\n",
        "\n x => { match nested { case _ => 1 } }\n",
    ] {
        let src = format!("func f() {{ match input {{{invalid}case _ => 2 }} }}");
        let arms = recover_missing_case(&src);
        assert_eq!(arms.len(), 1, "{src}");
        assert_eq!(&src[arms[0].span.range()], "case _ => 2");
    }
}

#[test]
fn nested_match_recovers_before_the_outer_arm() {
    let src = "func f() {
        match first {
            case 0 => match second {
                x => 1
                case _ => 2
            }
            case _ => 3
        }
    }";
    let outer = recover_missing_case(src);
    assert_eq!(outer.len(), 2);
    let ExprKind::Match { arms, .. } = &outer[0].body.kind else {
        panic!("expected nested match")
    };
    assert_eq!(arms.len(), 1);
    assert_eq!(&src[arms[0].span.range()], "case _ => 2");
    assert_eq!(&src[outer[1].span.range()], "case _ => 3");
}

#[test]
fn error_recovery_across_declarations_and_statements() {
    let src = r#"
??? broken top level
func firstValid() -> Int {
    let x = 1
    let y = +
    return x
}
func secondValid() -> Int { 42 }
"#;
    let mut bag = DiagnosticBag::new();
    let ast = parse_source(FileId::new(0), src, &mut bag);
    assert!(bag.has_errors());
    // Both valid functions should still be parsed despite errors before and inside firstValid!
    let fn_names: Vec<&str> = ast
        .decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Func(f) => Some(f.name.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(fn_names, vec!["firstValid", "secondValid"]);
}

#[test]
fn visitor_walks_full_ast() {
    struct ExprCounter(usize);
    impl<'ast> Visitor<'ast> for ExprCounter {
        fn visit_expr(&mut self, expr: &'ast Expr) {
            self.0 += 1;
            walk_expr(self, expr);
        }
    }

    let ast = parse_ok(
        r#"
func add(_ a: Int, _ b: Int) -> Int {
    let sum = a + b
    return sum
}
"#,
    );
    let mut counter = ExprCounter(0);
    counter.visit_source_file(&ast);
    // `a + b` (1) + `a` (1) + `b` (1) + `sum` (1) = 4
    assert_eq!(counter.0, 4);
}

#[test]
fn parse_complete_book_program_retry_and_service() {
    let src = r###"
import sync
import Json

/// Retries fallible work according to `when:`.
pub func retry<T, E>(
    attempts: Int = 3,
    _ work: () -> Result<T, E>,
    when shouldRetry: (E) -> Bool
) -> Result<T, E> {
    var attempt = 1
    while true {
        let result = work()
        if attempt >= attempts { return result }
        let again = match result {
            case .ok(_) => false
            case let .err(reason) => shouldRetry(reason)
        }
        if !again { return result }
        pauseWithJitter(attempt)
        attempt += 1
    }
}

pub struct User: Debug {
    pub let userID: Int
    let token: AccessToken
}

impl Encode for User {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("User")?
        encoder.field("user_id", value: self.userID)?
        return encoder.endRecord()
    }
}

func run() -> Result<String, AppError> {
    let welcome = f"""
        Hello, {name}
        Ready.
        """
    let pattern = #"\d+\.finch"#
    let quoted = f"The name is \"{name}\"."
    let scores: [String: Int?] = [:]
    let empty: [Int] = []
    let page = retry(attempts: 3) {
        fetchPage(id)
    } when: { error in
        error.isTransient
    }?
    return .ok((fetchUser()?).name)
}
"###;
    let ast = parse_ok(src);
    assert_eq!(ast.decls.len(), 6);
}

#[test]
fn panic_free_recovery_on_malformed_tokens_and_ast_edge_cases() {
    use finch_diagnostics::Span;
    use finch_syntax::lexer::token::{Token, TokenKind};
    use finch_syntax::parser::Parser;

    let malformed_sources = [
        // Qualified enum pattern with trailing dot and no case name (previously panicked!)
        "func f(_ x: Int) { match x { Foo. => {} } }",
        "func f(_ x: Int) { match x { Foo.Bar. => {} } }",
        "func f(_ x: Int) { match x { Foo.(1) => {} } }",
        // Malformed conditional compilation directives
        "#if\n#elseif\n#else extra tokens here\n#endif trailing tokens",
        "#if os(Windows) && (\nfunc f() {}\n",
        "#else\n#endif\n#elseif arch(arm64)",
        // Unterminated strings, raw strings, interpolations, block comments
        "func f() { let s = f\"hello {1 + 2 }",
        "func f() { let s = #\"unterminated }",
        "func f() { /* nested /* unterminated",
        // Malformed tuples, types, closures, weak fields, selectors
        "struct S { weak var x: Int { 1 } }",
        "func f(_ a: (x: , : Int), _ b: ()) -> (->) { (label: ) }",
        "func f() { foo { (x: , ) -> in } label: { }",
        "func f() { x.m(_::) }",
        "func f() { let a: A<B<C>> = 1; let b: A<B< }",
        // Truncated/garbage token soup
        "@ # $ % ^ & * ( ) [ ] { } < > << >> ..< ... => -> ?? ?.",
    ];

    for src in malformed_sources {
        let mut bag = DiagnosticBag::new();
        let _ast = parse_source(FileId::new(0), src, &mut bag);
        assert!(
            bag.has_errors(),
            "expected diagnostics on malformed input:\n{src}"
        );
    }

    // Synthetic 0-width `>>` token fed directly to Parser::eat_gt via nested generics must not panic.
    let file = FileId::new(0);
    let tokens = vec![
        Token::new(
            TokenKind::Kw(finch_syntax::lexer::token::Keyword::Typealias),
            Span::DUMMY,
            false,
            false,
        ),
        Token::new(TokenKind::Ident("T".into()), Span::DUMMY, true, false),
        Token::new(TokenKind::Eq, Span::DUMMY, true, false),
        Token::new(TokenKind::Ident("A".into()), Span::DUMMY, true, false),
        Token::new(TokenKind::Lt, Span::DUMMY, false, false),
        Token::new(TokenKind::Ident("B".into()), Span::DUMMY, false, false),
        Token::new(TokenKind::Lt, Span::DUMMY, false, false),
        Token::new(TokenKind::Ident("C".into()), Span::DUMMY, false, false),
        Token::new(TokenKind::GtGt, Span::DUMMY, false, false),
        Token::new(TokenKind::Eof, Span::DUMMY, false, false),
    ];
    let mut bag = DiagnosticBag::new();
    let mut parser = Parser::new(file, "", tokens);
    let _ast = parser.parse_source_file(&mut bag);
    assert!(!bag.has_errors());
}

#[test]
fn f_strings_preserve_exact_labels_flags_and_ordered_dimensions() {
    let src = r#"let result = f"{{{ cost + tax = !s:👩🏽‍💻^{width - 2}.{digits}s}}}""#;
    let ast = parse_ok(src);
    let DeclKind::ModuleLet(binding) = &ast.decls[0].kind else {
        panic!("binding")
    };
    let ExprKind::InterpolatedString(parts) = &binding.init.kind else {
        panic!("interpolation")
    };
    assert_eq!(parts.len(), 3);
    assert!(matches!(&parts[0], StringPart::Literal(s) if s == "{"));
    assert!(matches!(&parts[2], StringPart::Literal(s) if s == "}"));
    let StringPart::Formatted(field) = &parts[1] else {
        panic!("format field")
    };
    let slice = |span: finch_syntax::Span| &src[span.range()];
    let (label, span) = field.label.as_ref().unwrap();
    assert_eq!(label, " cost + tax = ");
    assert_eq!(slice(*span), label);
    assert_eq!(slice(field.conversion.unwrap().1), "!s");
    assert_eq!(slice(field.spec.fill.as_ref().unwrap().1), "👩🏽‍💻");
    assert_eq!(slice(field.spec.align.unwrap().1), "^");
    assert_eq!(slice(field.spec.kind.unwrap().1), "s");
    assert_eq!(
        parts[1]
            .expressions()
            .map(|e| slice(e.span))
            .collect::<Vec<_>>(),
        ["cost + tax", "width - 2", "digits"]
    );
}

#[test]
fn f_strings_parse_native_expressions_and_escaped_multiline_text() {
    for source in [
        r#"let n = f"{foo(label: ["key": "value"])}""#,
        r#"let n = f"{items.map { x in x + 1 }!r:>10}""#,
        r#"let n = f"{f"{42:#06X}"}""#,
        r#"let n = f"{n == 2}, {n != 2}, {value!!r}, {!ready}""#,
        r#"let n = f"{scoped { 1 } onExit: { clean() }=:04d}""#,
        r#"let n = f"{cost:{width + 1}.{precision}f}""#,
        r#"let n = f"{42:0=+6d}""#,
        r#"let f = "{foo}""#,
    ] {
        parse_ok(source);
    }
    let ast = parse_ok("let line = f\"\"\"\n    a\\u{301} {{hi}} {n}\n    b\n    \"\"\"");
    let DeclKind::ModuleLet(binding) = &ast.decls[0].kind else {
        panic!("binding")
    };
    let ExprKind::InterpolatedString(parts) = &binding.init.kind else {
        panic!("interpolation")
    };
    assert!(matches!(&parts[0], StringPart::Literal(s) if s == "a\u{301} {hi} "));
    assert!(matches!(&parts[2], StringPart::Literal(s) if s == "\nb"));
}

#[test]
fn f_string_errors_have_local_spans_and_recover() {
    for literal in [
        r#"f"{}""#,
        r#"f"bad }""#,
        r#"f"{n""#,
        r#"f"{n!q}""#,
        r#"f"{n:>2.}""#,
        r#"f"{n:{w:04d}}""#,
        r#"f"{n:{}}""#,
        r#"f"{n:1234567890123456789012345}""#,
    ] {
        let input = format!("let n = {literal}\nlet next = 1");
        let bag = parse_err(&input);
        assert!(
            bag.diagnostics().iter().any(|d| {
                d.labels.iter().any(|l| {
                    l.span.start.to_usize() > 8 && l.span.end.to_usize() <= 8 + literal.len()
                })
            }),
            "{input}: {bag:?}"
        );
    }
}

#[test]
fn selector_lookahead_preserves_long_receiver_chains_locations_and_ids() {
    use finch_syntax::{Parser, lex};
    let links = 128;
    let chain = format!("root{}", ".next()".repeat(links));
    let source = format!("{chain}.lookup(for: 42).render(_:where:)");
    let file = FileId::new(0);
    let mut bag = DiagnosticBag::new();
    let tokens = lex(file, &source, &mut bag);
    let expr = Parser::new(file, &source, tokens.as_slice()).parse_expr(&mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    assert_eq!(expr.span.range(), 0..source.len());
    // Each next() introduces exactly one field access and one call.
    assert_eq!(expr.id.raw() as usize, 2 * links + 5);

    let ExprKind::MethodSelector {
        receiver: Some(receiver),
        name,
        labels,
    } = expr.kind
    else {
        panic!("expected bound selector");
    };
    assert_eq!(name.name, "render");
    assert!(
        matches!(labels.as_slice(), [SelectorLabel::Unnamed(_), SelectorLabel::Named(id)] if id.name == "where")
    );
    assert_eq!(
        &source[receiver.span.range()],
        format!("{chain}.lookup(for: 42)")
    );
    let ExprKind::Call { callee, args, .. } = receiver.kind else {
        panic!("expected labeled call")
    };
    assert_eq!(args[0].label.as_ref().unwrap().name, "for");
    let ExprKind::FieldAccess {
        mut receiver,
        field,
    } = callee.kind
    else {
        panic!("expected member")
    };
    assert_eq!(field.name, "lookup");
    for _ in 0..links {
        let ExprKind::Call { callee, args, .. } = receiver.kind else {
            panic!("expected next()")
        };
        assert!(args.is_empty());
        let ExprKind::FieldAccess {
            receiver: base,
            field,
        } = callee.kind
        else {
            panic!("expected .next")
        };
        assert_eq!(field.name, "next");
        receiver = base;
    }
    assert!(matches!(receiver.kind, ExprKind::Ident(id) if id.name == "root"));
}

#[test]
fn malformed_selector_still_reports_a_missing_argument_at_the_comma() {
    let src = "func demo() { root.next().lookup(for:, other: 1) }";
    let bag = parse_err(src);
    let diag = &bag.diagnostics()[0];
    assert_eq!(diag.code.as_ref().map(|c| c.0), Some("E0106"));
    assert_eq!(&src[diag.labels[0].span.range()], ",");
}

#[test]
fn a_function_type_takes_a_bound_after_its_parentheses() {
    let ast = parse_ok(
        "func hold(
    _ a: ((Int) -> Int) & Send,
    _ b: (((Int) -> Int) & Send)?,
    _ c: [((Int) -> Int) & Send],
    _ d: ((Int) -> Int) & Send?,
    _ e: () -> any Step & Send
) {}
",
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    let sendable =
        |ty: &TypeExpr| matches!(&ty.kind, TypeKind::Func { bounds, .. } if bounds.len() == 1);
    assert!(sendable(&f.params[0].ty));
    for param in [&f.params[1], &f.params[3]] {
        assert!(matches!(&param.ty.kind, TypeKind::Optional(inner) if sendable(inner)));
    }
    assert!(matches!(&f.params[2].ty.kind, TypeKind::Array(inner) if sendable(inner)));
    // Here the bound belongs to the result.
    assert!(matches!(&f.params[4].ty.kind,
        TypeKind::Func { ret, bounds, .. } if bounds.is_empty()
            && matches!(&ret.kind, TypeKind::Existential(b) if b.len() == 2)));
}

#[test]
fn a_trait_has_no_where_clause() {
    let src = "trait Cmp: Src where Self.Item: Equatable { func e(_ x: Self.Item) -> Bool }";
    let bag = parse_err(src);
    let [error] = bag.diagnostics() else {
        panic!("{:#?}", bag.diagnostics());
    };
    assert_eq!(error.code.map(|c| c.0), Some("E0130"));
    let marked = &src[error.labels[0].span.range()];
    assert_eq!(marked, "where Self.Item: Equatable");
    assert!(error.suggestions[0].message.contains("after each method"));
}

#[test]
fn a_property_of_a_trait_is_a_requirement_or_a_default() {
    let ast = parse_ok(
        "trait Sized { var count: Int
    pub var isEmpty: Bool { self.count == 0 }
    var name: String; func f() }
impl Sized for Shelf { var count: Int { 1 } }",
    );
    let DeclKind::Trait(t) = &ast.decls[0].kind else {
        panic!("expected Trait");
    };
    let shape = t.methods.iter().map(|m| (m.is_property, m.body.is_some()));
    let expected = [(true, false), (true, true), (true, false), (false, false)];
    assert_eq!(shape.collect::<Vec<_>>(), expected);
    let DeclKind::Impl(imp) = &ast.decls[1].kind else {
        panic!("expected Impl");
    };
    assert!(matches!(&imp.items[0], ImplItem::Method(m) if m.is_property));
}

/// The marked text and the help of each error for a local declaration.
fn local_declarations(src: &str) -> Vec<(String, String)> {
    let bag = parse_err(src);
    bag.diagnostics()
        .iter()
        .map(|d| {
            assert_eq!(d.code.map(|c| c.0), Some("E0129"), "{d:?}\n{src}");
            let place = &src[d.primary_span().unwrap().range()];
            (place.to_string(), format!("{:?}", d.suggestions))
        })
        .collect()
}

#[test]
fn declarations_inside_a_function_are_refused_at_their_names() {
    let src = "func main() {
    func add(_ a: Int, to b: [Int]) -> Int { a }
    func hello() {}
    func same<T>(_ v: T) -> T { v }
    if true { struct Point { let x: Int } }
    let f = { (n: Int) -> Int in
        class Node { let next: Int }
        return n
    }
    enum Color { case red }
    actor Bank { var n: Int = 0 }
    trait Named { func name() -> String }
    typealias Id = Int
    impl Named for Int { func name() -> String { \"\" } }
}
";
    let found = local_declarations(src);
    let places: Vec<_> = found.iter().map(|(place, _)| place.as_str()).collect();
    assert_eq!(
        places,
        [
            "func add",
            "func hello",
            "func same",
            "struct Point",
            "class Node",
            "enum Color",
            "actor Bank",
            "trait Named",
            "typealias Id",
            "impl Named for Int",
        ]
    );
    assert!(
        found[0]
            .1
            .contains("`let add = { (a: Int, b: [Int]) -> Int in ... }`")
    );
    assert!(found[1].1.contains("`let hello = { ... }`"));
    // A closure has no type parameters.
    assert!(!found[2].1.contains("closure"));

    parse_ok(
        "typealias Id = Int
func add(_ a: Int, to b: [Int]) -> Int { a }
func main() {
    let add = { (a: Int, b: [Int]) -> Int in a }
    let actor = 1
    print(add(actor, []))
}
",
    );
}

#[test]
fn a_syntax_error_is_the_only_error_about_a_local_declaration() {
    for src in [
        // The brace of `first` is missing, so the rest seems to be inside it.
        "func first(_ n: Int) -> Int {
    if n > 1 { return 2
    return 1
}
func second() -> Int { 2 }
struct Third { let x: Int }
",
        "func main() { func twice(_ n Int) -> Int { n * 2 } }",
    ] {
        let bag = parse_err(src);
        let codes: Vec<_> = bag
            .diagnostics()
            .iter()
            .map(|d| d.code.map(|c| c.0))
            .collect();
        assert_eq!(codes, [Some("E0100")], "{src}");
    }
}

#[test]
fn doc_comment_after_constant_expression_is_preserved_across_rewind() {
    let ast = parse_ok(
        r#"
pub let base = 10 + 20

/// Doubles an integer.
/// Preserves multiline docs.
pub func double(_ x: Int) -> Int { x * 2 }
"#,
    );
    assert_eq!(ast.decls.len(), 2);
    let DeclKind::Func(double) = &ast.decls[1].kind else {
        panic!("expected func");
    };
    assert_eq!(
        double.doc.as_deref(),
        Some("Doubles an integer.\nPreserves multiline docs.")
    );
}

/// Every operator whose result can be stored in its left side has an
/// assignment. A new operator fails here until it has one, or until this test
/// says why it has none.
#[test]
fn every_operator_has_its_assignment() {
    let statement = |source: &str| {
        let mut bag = DiagnosticBag::new();
        let file = parse_source(FileId::new(0), source, &mut bag);
        let DeclKind::Func(func) = file.decls.into_iter().next()?.kind else {
            return None;
        };
        let statement = func.body?.stmts.into_iter().next()?.kind;
        (!bag.has_errors()).then_some(statement)
    };
    let mut assignments = Vec::new();
    for punct in PunctKind::ALL {
        let text = punct.text();
        let binary = match statement(&format!("func f() {{ a {text} b }}")) {
            Some(StmtKind::Expr { expr, .. }) => match expr.kind {
                ExprKind::Binary { op, .. } => op,
                _ => continue,
            },
            _ => continue,
        };
        // A comparison has another type and a lazy operator can skip `b`.
        let has_none = binary.is_lazy()
            || matches!(
                binary,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::RangeHalfOpen
                    | BinaryOp::RangeClosed
            );
        let assignment = match statement(&format!("func f() {{ a {text}= b }}")) {
            Some(StmtKind::Assign { op, .. }) => op.binary(),
            _ => None,
        };
        assert_eq!(assignment, (!has_none).then_some(binary), "`{text}=`");
        if has_none {
            continue;
        }
        let kinds: Vec<_> = PunctKind::ALL
            .iter()
            .filter(|kind| kind.text() == format!("{text}="))
            .map(|&kind| TokenKind::from(kind))
            .collect();
        let [kind] = kinds.as_slice() else {
            panic!("`{text}=` is one token")
        };
        assert_eq!(kind.describe(), format!("`{text}=`"));
        assert!(is_trailing_continuation(kind), "`{text}=`");
        assignments.push(AssignOp::from_token(kind));
    }
    assert_eq!(assignments.len(), 13);
    assert!(assignments.iter().all(Option::is_some));
}

/// The longest match joins the end of a type with the `=` after it.
#[test]
fn a_type_can_touch_the_equals_sign_of_its_default() {
    let types = [
        "Box<Int>",
        "Box<Box<Int>>",
        "Box<Box<Box<Int>>>",
        "Box<Box<Box<Box<Int>>>>",
        "Int?",
        "Int??",
        "Int???",
        "Int????",
        "Box<Box<Int?>>??",
        "[Box<Box<Int>>]",
    ];
    for ty in types {
        for (before, after) in [
            ("func f() { let x: ", " y }"),
            ("func f() { var x: ", "nil }"),
            ("func f(x: ", " nil) {}"),
            ("struct S { let x: ", " nil }"),
            ("let x: ", " 1"),
        ] {
            let (joined, spaced) = (
                format!("{before}{ty}={after}"),
                format!("{before}{ty} ={after}"),
            );
            // The same tree, apart from the numbers in its spans.
            let tree = |source: &str| {
                let kind = &parse_ok(source).decls[0].kind;
                format!("{kind:?}").replace(|c: char| c.is_ascii_digit(), "")
            };
            assert_eq!(tree(&joined), tree(&spaced), "{joined}");
        }
    }
    parse_ok("typealias Pair<T>= (T, T)");
    // Outside a type the same characters are one operator.
    for (statement, op) in [
        ("x >>= y", BinaryOp::Shr),
        ("x>>=y", BinaryOp::Shr),
        ("x[i<j]>>=y", BinaryOp::Shr),
        ("x&=y", BinaryOp::BitAnd),
        ("x&=-y", BinaryOp::BitAnd),
        ("x&-=y", BinaryOp::WrapSub),
    ] {
        let ast = parse_ok(&format!("func f() {{ {statement} }}"));
        let DeclKind::Func(func) = &ast.decls[0].kind else {
            panic!("function")
        };
        let found = &func.body.as_ref().unwrap().stmts[0].kind;
        assert!(
            matches!(found, StmtKind::Assign { op: found, .. } if found.binary() == Some(op)),
            "{statement}: {found:?}"
        );
    }
    parse_ok("func f() -> Bool { a <= b && b >= a }");
    parse_err("func f() { a <== b }");
}

#[test]
fn named_items_list_a_declaration_and_every_member_once() {
    let ast = parse_ok(
        r#"import io
pub struct Crate<T> {
    let width: T
    var size: Int { 1 }
}
actor Counter { var hits: Int }
enum Side {
    case left
    case right(Int)
}
pub trait Shelf {
    associatedtype Volume
    func first() -> Self.Volume
}
impl Crate {
    init() { self.width = 1 }
    func grow() {}
    static let limit = 4
}
typealias Width = Int
let depth = 2
func main() {}
"#,
    );
    let listed: Vec<Vec<(String, usize, String)>> = ast
        .decls
        .iter()
        .map(|decl| {
            let items = decl.named_items();
            if let Some(first) = items.first().filter(|item| !item.is_member()) {
                assert_eq!(first.span, decl.span);
            }
            items
                .iter()
                .map(|item| {
                    let name = item.name.map_or("init", |name| name.name.as_str());
                    assert_eq!(item.name_span(), item.name.map_or(item.span, |n| n.span));
                    let parent = match item.parent {
                        ItemParent::Module => String::new(),
                        ItemParent::Type(owner) => owner.name.clone(),
                        ItemParent::Impl(_) => "impl".to_string(),
                    };
                    (name.to_string(), item.index, parent)
                })
                .collect()
        })
        .collect();
    let row =
        |name: &str, index: usize, parent: &str| (name.to_string(), index, parent.to_string());
    assert_eq!(
        listed,
        [
            vec![],
            vec![
                row("Crate", 0, ""),
                row("width", 0, "Crate"),
                row("size", 0, "Crate")
            ],
            vec![row("Counter", 0, ""), row("hits", 0, "Counter")],
            vec![
                row("Side", 0, ""),
                row("left", 0, "Side"),
                row("right", 1, "Side")
            ],
            vec![
                row("Shelf", 0, ""),
                row("Volume", 0, "Shelf"),
                row("first", 0, "Shelf")
            ],
            vec![
                row("init", 0, "impl"),
                row("grow", 1, "impl"),
                row("limit", 2, "impl")
            ],
            vec![row("Width", 0, "")],
            vec![row("depth", 0, "")],
            vec![row("main", 0, "")],
        ]
    );

    let headers: Vec<Option<(&str, bool, usize)>> = ast
        .decls
        .iter()
        .map(|decl| {
            let (name, vis, generics) = decl.kind.type_header()?;
            Some((name.name.as_str(), vis.is_pub(), generics.len()))
        })
        .collect();
    assert_eq!(
        headers,
        [
            None,
            Some(("Crate", true, 1)),
            Some(("Counter", false, 0)),
            Some(("Side", false, 0)),
            Some(("Shelf", true, 0)),
            None,
            Some(("Width", false, 0)),
            None,
            None,
        ]
    );
}

#[test]
fn a_minus_in_a_pattern_negates_one_number_and_rejects_anything_else() {
    let source = "func f(_ n: Int, _ x: Float64) {\n    match n { case -1 => {} case 2 => {} case _ => {} }\n    match x { case -0.5 => {} case 1.5 => {} case _ => {} }\n}";
    let tree = format!("{:?}", parse_ok(source));
    for literal in [
        r#"Int { raw: "1", value: 1, base: Decimal, negated: true }"#,
        r#"Int { raw: "2", value: 2, base: Decimal, negated: false }"#,
        r#"Float { raw: "0.5", negated: true }"#,
        r#"Float { raw: "1.5", negated: false }"#,
    ] {
        assert!(tree.contains(literal), "missing {literal} in {tree}");
    }

    let source = "func f(_ n: Int) { match n { case -x => {} case _ => {} } }";
    let bag = parse_err(source);
    let diagnostic = &bag.diagnostics()[0];
    assert_eq!(diagnostic.code.map(|code| code.as_str()), Some("E0104"));
    assert_eq!(
        diagnostic.message,
        "expected numeric literal after `-` in pattern, found identifier"
    );
    let span = diagnostic.primary_span().expect("primary label");
    let at = source.find("-x").expect("pattern") as u32 + 1;
    assert_eq!((span.start.0, span.end.0), (at, at + 1));
}
