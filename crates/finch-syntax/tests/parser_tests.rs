#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_syntax::ast::visit::{Visitor, walk_expr};
use finch_syntax::ast::*;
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
    assert!(!f.is_test);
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
    assert!(t.is_test);
    let body = t.body.as_ref().unwrap();
    let StmtKind::Expr { expr, .. } = &body.stmts[0].kind else {
        panic!("expected expr stmt");
    };
    match &expr.kind {
        ExprKind::Expect { source_text, .. } => assert_eq!(source_text, "doubled(21) == 42"),
        other => panic!("expected #expect, got {other:?}"),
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
    let DeclKind::Struct(s) = &ast.decls[0].kind else {
        panic!("expected Struct");
    };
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
    let DeclKind::Class(c) = &ast.decls[0].kind else {
        panic!("expected Class");
    };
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
        "\(self.points()) points"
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
    _ j: sending Node,
    _ k: Channel<sending Node>,
    _ l: Result<Int, CancellationError<DbError>>
) -> (A.Iter.Item, B.Iter.Item)
    where A.Iter.Item == B.Iter.Item, A.Iter.Item: Scored & Send {
    return ()
}
"#,
    );
    let DeclKind::Func(f) = &ast.decls[0].kind else {
        panic!("expected Func");
    };
    assert_eq!(f.params.len(), 12);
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
    assert!(matches!(f.params[9].ty.kind, TypeKind::Sending(_)));
    assert!(matches!(
        &f.params[10].ty.kind,
        TypeKind::Path { segments } if matches!(segments[0].args[0].kind, TypeKind::Sending(_))
    ));
    assert!(matches!(
        &f.params[11].ty.kind,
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
            propagates,
            propagate_span,
            ..
        } => {
            assert_eq!(name.name, "user");
            assert!(*propagates);
            assert!(propagate_span.is_some());
            assert!(matches!(init.kind, ExprKind::Call { .. }));
        }
        other => panic!("expected ParLet, got {other:?}"),
    }
    match &stmts[1].kind {
        StmtKind::ParLet {
            name, propagates, ..
        } => {
            assert_eq!(name.name, "cart");
            assert!(!*propagates);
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
            if matches!(&conditions[0], IfCondition::Let { name, value: None, .. } if name.name == "score")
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
    let welcome = """
        Hello, \(name)
        Ready.
        """
    let pattern = #"\d+\.finch"#
    let quoted = #"The name is "\#(name)"."#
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
        "func f() { let s = \"hello \\(1 + 2 }",
        "func f() { let s = #\"unterminated \\#(x }",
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
