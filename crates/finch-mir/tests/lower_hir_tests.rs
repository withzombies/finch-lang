//! Comprehensive end-to-end TDD integration tests for HIR -> Monomorphized MIR lowering
//! (`finch_sema::check_source` / `check_package` -> `finch_mir::lower_typed_package` -> `verify_module`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_mir::{
    HandoffMode, LowerOptions, MirCallee, MirModule, StatementKind, TerminatorKind, format_module,
    lower_typed_package, verify_module,
};
use finch_sema::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ModuleInput, PackageInput,
    SemaConfig, Ty, check_package, check_source,
};

fn lower_ok(source: &str) -> (MirModule, String) {
    lower_with_opts(source, LowerOptions::default())
}

fn lower_with_opts(source: &str, opts: LowerOptions) -> (MirModule, String) {
    let sema = check_source("test.finch", source);
    assert!(
        sema.is_ok(),
        "expected valid Finch program, got sema diagnostics:\n{:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &opts)
        .unwrap_or_else(|bag| panic!("HIR -> MIR lowering failed:\n{:?}", bag.diagnostics()))
        .into_module();
    verify_module(&module).unwrap_or_else(|errs| {
        panic!(
            "MIR verification failed:\n{errs:#?}\n\nMIR:\n{}",
            format_module(&module)
        )
    });
    let dump = format_module(&module);
    (module, dump)
}

// ---------------------------------------------------------------------------
// 1. Milestone 1 & Core Arithmetic
// ---------------------------------------------------------------------------

#[test]
fn t01_hello_42_milestone1_lowers_and_verifies() {
    let src = r#"
func add(_ a: Int, _ b: Int) -> Int {
    a + b
}

func main() {
    let answer = add(19, 23)
    print(answer)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(m.entry_fn.is_some(), "entry_fn must be set for main");
    assert!(
        dump.contains("fn finch_main("),
        "expected finch_main:\n{dump}"
    );
    assert!(
        dump.contains("rt_print_i64"),
        "expected rt_print_i64:\n{dump}"
    );
}

#[test]
fn result_entry_reports_an_error_and_releases_the_returned_payload_on_both_paths() {
    let (_, dump) = lower_ok(
        r#"
func main() -> Result<String, String> { .err("no file") }
"#,
    );
    let (_, entry) = dump.split_once("fn finch_main(").expect("entry adapter");
    assert!(entry.contains("Discriminant("), "{entry}");
    assert!(entry.contains("runtime::rt_term_write("), "{entry}");
    // The same owned enum local is live on success and on failure.
    let (before, _) = entry.split_once(" = call ").expect("main call");
    let dest = before.lines().last().expect("call destination").trim();
    assert_eq!(
        entry.matches(&format!("RcDec({dest},")).count(),
        2,
        "{entry}"
    );
}

#[test]
fn t02_checked_and_wrapping_arithmetic_and_numeric_casts() {
    let src = r#"
func math(_ a: Int, _ b: Int) -> Int {
    let c1 = a + b
    let c2 = c1 - b
    let c3 = c2 * 2
    let c4 = c3 / 2
    let c5 = c4 % 7
    let w1 = a &+ b
    let w2 = w1 &- b
    let w3 = w2 &* 3
    return w3 + c5
}

func main() {
    print(math(10, 5))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(dump.contains("&+"), "expected wrapping add:\n{dump}");
    assert!(dump.contains("&-"), "expected wrapping sub:\n{dump}");
    assert!(dump.contains("&*"), "expected wrapping mul:\n{dump}");
}

#[test]
fn t03_checked_and_saturating_int_methods_never_trap_on_overflow() {
    let src = r#"
func main() {
    let a = 100.checkedAdd(200)
    let b = 100.checkedSubtract(50)
    let c = 100.checkedMultiply(3)
    let d = 100.saturatingAdd(200)
    let e = 100.saturatingSubtract(50)
    let f = (-100).saturatingMultiply(-1)
    print(d + e + f)
    if let x = a { print(x) }
    if let y = b { print(y) }
    if let z = c { print(z) }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("Optional<Int>"),
        "expected Optional<Int>:\n{dump}"
    );
    assert!(
        dump.contains("&+"),
        "expected wrapping add inside checked/sat:\n{dump}"
    );
    assert!(
        dump.contains("&*"),
        "expected wrapping mul inside checked/sat:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 2. Structs, Copy Snapshots, Explicit Inits, Computed Properties
// ---------------------------------------------------------------------------

#[test]
fn t04_struct_memberwise_init_defaults_and_copy_snapshot_order() {
    let src = r#"
struct Point {
    let x: Int
    let y: Int = 10
}

func main() {
    var p = Point(x: 3)
    p = p.copy(x: p.y, y: p.x)
    print(p.x + p.y)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.structs.iter().any(|s| s.name == "Point"),
        "expected Point struct def"
    );
    // Both fields are read before the new value is stored in `p`.
    let line = dump.lines().find(|line| line.ends_with("// p"));
    let local = line.and_then(|line| line.trim().strip_prefix("var ")?.split(':').next());
    let store = format!("{} = Move(", local.expect("declaration of p"));
    let store = dump.rfind(&store).expect("assignment to p");
    for field in [".0)", ".1)"] {
        assert!(
            dump[..store].contains(field),
            "expected a read of {field} before the store:\n{dump}"
        );
    }
}

#[test]
fn t05_explicit_struct_and_class_init_with_field_defaults() {
    let src = r#"
struct Counter {
    let start: Int = 1
    let step: Int
}

impl Counter {
    init(step: Int) {
        self.step = step
    }
    func next() -> Int {
        self.start + self.step
    }
}

class Boxed {
    var value: Int = 5
    var tag: String
}

impl Boxed {
    init(tag: String) {
        self.tag = tag
    }
}

func main() {
    let c = Counter(step: 4)
    let b = Boxed(tag: "ok")
    b.value = c.next()
    print(b.value)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(m.structs.iter().any(|s| s.name == "Counter"));
    assert!(m.classes.iter().any(|c| c.name == "Boxed"));
    assert!(
        dump.contains("AllocClass"),
        "expected AllocClass for Boxed:\n{dump}"
    );
}

#[test]
fn t06_computed_properties_on_struct_and_class() {
    let src = r#"
struct Rect {
    let w: Int
    let h: Int
    var area: Int {
        self.w * self.h
    }
}

func main() {
    let r = Rect(w: 6, h: 7)
    print(r.area)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("get_area"),
        "expected computed prop getter:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 3. Generics, Traits, Default Bodies, Associated Types, Existentials
// ---------------------------------------------------------------------------

#[test]
fn t07_generic_functions_and_generic_structs_monomorphize_per_instantiation() {
    let src = r#"
struct Pair<A, B> {
    let first: A
    let second: B
}

func identity<T>(_ x: T) -> T {
    x
}

func main() {
    let p1 = Pair<Int, Bool>(first: identity(10), second: identity(true))
    let p2 = Pair<String, Int>(first: identity("hi"), second: identity(20))
    print(p1.first + p2.second)
}
"#;
    let (m, dump) = lower_ok(src);
    let pair_defs: Vec<_> = m
        .structs
        .iter()
        .filter(|s| s.name.starts_with("Pair<"))
        .collect();
    assert!(
        pair_defs.len() >= 2,
        "expected 2 monomorphized Pair<...> defs, got {pair_defs:?}\n{dump}"
    );
}

/// The owner of a method can be `T?` or `Result<T, E>`. Its body is lowered
/// once for each owner, with the parameters of the implementation bound.
#[test]
fn methods_of_optional_and_result_owners_are_lowered_for_each_owner() {
    let src = r#"
trait Labeled { func label() -> String }
impl Labeled for Int { func label() -> String { "int" } }
impl Labeled for String { func label() -> String { "text" } }
impl<T: Labeled> Labeled for T? {
    func label() -> String {
        if let value = self { return value.label() }
        return "none"
    }
}
impl<T: Labeled, E: Labeled> Labeled for Result<T, E> {
    func label() -> String {
        match self {
            case .ok(let value) => value.label()
            case .err(let error) => error.label()
        }
    }
}

func main() {
    let number: Int? = .some(3)
    let text: String? = nil
    let outcome: Result<Int, String> = .err("late")
    let nested: Result<Int?, String> = .ok(nil)
    print(number.label())
    print(text.label())
    print(outcome.label())
    print(nested.label())
}
"#;
    let (_, dump) = lower_ok(src);
    // Symbols end in a declaration number, so compare the receivers.
    let mut owners: Vec<_> = (dump.lines())
        .filter_map(|line| line.trim_start().strip_prefix("fn label$"))
        .filter_map(|line| line.split_once("_1: ")?.1.split_once(" /* self */"))
        .map(|(owner, _)| owner)
        .collect();
    owners.sort_unstable();
    let expected = [
        "Int",
        "Optional<Int>",
        "Optional<String>",
        "Result<Int, String>",
        "Result<Int?, String>",
        "String",
    ];
    assert_eq!(owners, expected, "{dump}");
}

#[test]
fn t08_handwritten_trait_impl_default_body_and_associated_type() {
    let src = r#"
trait Describable {
    func label() -> String
    func tagged() -> String {
        "[" + self.label() + "]"
    }
}

struct Item {
    let name: String
}

impl Describable for Item {
    func label() -> String {
        self.name
    }
}

func show<T: Describable>(_ x: T) -> String {
    x.tagged()
}

func main() {
    let s = show(Item(name: "apple"))
    print(s)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("tagged"),
        "expected default trait method `tagged`:\n{dump}"
    );
    assert!(
        dump.contains("label"),
        "expected impl method `label`:\n{dump}"
    );
}

#[test]
fn concrete_trait_calls_keep_the_checked_witness() {
    let mut sema = check_source(
        "witness_index.finch",
        r#"
trait Tag { func tag() -> Int }
struct A {}
struct B {}
impl Tag for A { func tag() -> Int { 1 } }
impl Tag for B { func tag() -> Int { 2 } }
func main() {
    let n = A().tag()
    print(n)
}
"#,
    );
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    lower_typed_package(&sema.package, &LowerOptions::default()).unwrap();
    // Corrupt the stored witness after sema. A new search by method name
    // would silently recover A.tag and miss the inconsistent package.
    let module = sema
        .package
        .modules
        .get_mut(&sema.package.root_module)
        .unwrap();
    let stmt = &mut module.functions[0].body.as_mut().unwrap().stmts[0];
    let finch_sema::HirStmtKind::Let {
        init: Some(init), ..
    } = &mut stmt.kind
    else {
        panic!("expected a let binding")
    };
    let finch_sema::HirExprKind::Call {
        target:
            finch_sema::CallTarget::TraitConformance {
                conformance,
                trait_def,
                ..
            },
        ..
    } = &mut init.kind
    else {
        panic!("expected a checked concrete method call")
    };
    let other = sema
        .package
        .conformances
        .iter()
        .find(|c| c.trait_def == *trait_def && c.id != *conformance)
        .expect("two implementations");
    *conformance = other.id;
    let errors = lower_typed_package(&sema.package, &LowerOptions::default()).unwrap_err();
    assert!(
        errors
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("no witness for `A.tag`")),
        "{:?}",
        errors.diagnostics()
    );
}

#[test]
fn missing_static_trait_witness_cannot_call_a_requirement_or_another_overload() {
    let mut sema = check_source(
        "missing_witness.finch",
        r#"
trait Tag {
    static func tag() -> Int
    static func tag(other: Int) -> Int
}
struct Item { let n: Int }
impl Tag for Item {
    static func tag() -> Int { 7 }
    static func tag(other: Int) -> Int { other }
}
func tagged<T: Tag>(_ x: T) -> Int { T.tag() }
func main() { print(tagged(Item(n: 3))) }
"#,
    );
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    // Simulate a missing witness after checking. Neither a different label
    // sequence nor a bodyless requirement can supply executable code.
    for conf in &mut sema.package.conformances {
        conf.method_impls.retain(|key, _| !key.labels.is_empty());
    }
    for remove_table in [false, true] {
        if remove_table {
            sema.package.conformances.clear();
        }
        let errors = lower_typed_package(&sema.package, &LowerOptions::default())
            .expect_err("missing witness must fail lowering");
        assert!(
            errors
                .diagnostics()
                .iter()
                .any(|d| d.message.contains("no witness for `Item.tag`")),
            "{:?}",
            errors.diagnostics()
        );
    }
}

#[test]
fn t09_synthesized_equatable_hashable_debug_on_struct_and_enum() {
    let src = r#"
struct User: Equatable, Hashable, Debug {
    let id: Int
    let name: String
}

enum Status: Equatable, Debug {
    case ready
    case code(Int)
}

func main() {
    let a = User(id: 1, name: "Ada")
    let b = User(id: 1, name: "Ada")
    let eq = a == b
    print(eq)
    print(a.debugDescription())
    let s1 = Status.code(200)
    let s2 = Status.ready
    print(s1 == s2)
    print(s1.debugDescription())
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("synth$User$Equatable"),
        "expected synth Equatable:\n{dump}"
    );
    assert!(
        dump.contains("synth$User$Debug"),
        "expected synth Debug:\n{dump}"
    );
    assert!(
        dump.contains("synth$Status$Debug"),
        "expected synth Status Debug:\n{dump}"
    );
}

#[test]
fn t10_synthesized_encode_decode_json_codecs() {
    let src = r#"
import json
import codec

struct Config: Encode, Decode {
    let host: String
    let port: Int
}

func main() {
    let cfg = Config(host: "localhost", port: 8080)
    let j = json.encode(cfg)
    let q = json.quote("hello")
    let t = codec.encodeWithJsonWriter(cfg)
    let n = json.decodeInt("42")
    let nested: Int?? = nil
    let j2 = json.encode(nested)
    print(q)
    match j {
        case .ok(let s) => print(s)
        case .err(_) => print("err")
    }
    match t {
        case .ok(let s) => print(s)
        case .err(_) => print("err")
    }
    match n {
        case .ok(let v) => print(v)
        case .err(_) => print("err")
    }
    match j2 {
        case .ok(let s) => print(s)
        case .err(_) => print("ambiguous")
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_codec_enc_new") && dump.contains("rt_codec_parse_json"),
        "expected trait-dispatched JSON runtime codec calls:\n{dump}"
    );
    assert!(
        dump.contains("ambiguousNull"),
        "expected nested optional ambiguousNull handling:\n{dump}"
    );
}

#[test]
fn t11_existential_boxing_and_witness_table_dispatch() {
    let src = r#"
trait Greeter {
    func greet() -> String
}

struct Robot {
    let id: Int
}

impl Greeter for Robot {
    func greet() -> String {
        "beep"
    }
}

func run(_ g: any Greeter) -> String {
    g.greet()
}

func main() {
    let g: any Greeter = Robot(id: 7)
    print(run(g))
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        !m.witness_tables.is_empty(),
        "expected WitnessTableDef for Robot: Greeter:\n{dump}"
    );
    assert!(
        dump.contains("BoxExistential"),
        "expected BoxExistential:\n{dump}"
    );
    assert!(dump.contains("witness"), "expected witness call:\n{dump}");
}

// ---------------------------------------------------------------------------
// 4. Classes, Drop, Weak Var, Cycles
// ---------------------------------------------------------------------------

#[test]
fn t12_class_drop_weak_var_and_cycle_flags() {
    let src = r#"
class Resource {
    var active: Bool
}

impl Drop for Resource {
    func drop() {
        self.active = false
    }
}

class Node {
    var next: Node?
    weak var parent: Node?
}

func main() {
    let r = Resource(active: true)
    let a = Node(next: nil, parent: nil)
    let b = Node(next: .some(a), parent: .some(a))
    a.next = .some(b)
    if let p = b.parent {
        let _ = p
    }
    let _ = r
}
"#;
    let (m, dump) = lower_ok(src);
    let res_cls = m
        .classes
        .iter()
        .find(|c| c.name == "Resource")
        .expect("Resource class");
    assert!(res_cls.has_drop, "Resource must have has_drop=true");
    assert!(
        res_cls.drop_fn.is_some(),
        "Resource must link Drop.drop FuncId"
    );

    let node_cls = m
        .classes
        .iter()
        .find(|c| c.name == "Node")
        .expect("Node class");
    assert!(node_cls.can_cycle, "Node must have can_cycle=true");
    assert!(
        node_cls
            .fields
            .iter()
            .any(|f| f.name == "parent" && f.is_weak),
        "Node.parent must be weak"
    );
    assert!(
        dump.contains("WeakLoad"),
        "expected WeakLoad for weak read:\n{dump}"
    );
}

/// The runtime skips the private bookkeeping of an object that is marked
/// `Send`, so the mark has to follow the arguments that the class stores.
#[test]
fn a_generic_class_is_send_only_with_send_arguments() {
    let (module, dump) = lower_ok(
        r#"
class Counter { var n: Int }
class Hold<T> { let value: T }
class Tag<T> { let number: Int }
actor Desk<T: Send> { var last: T? = nil }
func main() {
    let number = Hold(value: 1)
    let nested = Hold(value: Hold(value: Counter(n: 1)))
    let tag = Tag<Counter>(number: 1)
    let desk = Desk<Int>()
}
"#,
    );
    for (name, is_send) in [
        ("Hold<Int>", true),
        ("Hold<Counter>", false),
        ("Hold<Hold<Counter>>", false),
        ("Tag<Counter>", true),
        ("Desk<Int>", true),
        ("Counter", false),
    ] {
        let class = module.classes.iter().find(|class| class.name == name);
        assert_eq!(class.map(|c| c.is_send), Some(is_send), "{name}\n{dump}");
    }
}

/// A type inside a recursive one reads the mark of the outer type before the
/// fields of that are known. The verifier compares each mark with the fields.
#[test]
fn a_recursive_generic_value_is_send_only_with_send_arguments() {
    for (source, names) in [
        (
            r#"
class Counter { var n: Int }
struct Tree<T> { let value: T; let children: [Tree<T>]? }
func main() {
    let leaf = Tree(value: Counter(n: 1), children: nil)
    let root = Tree(value: Counter(n: 2), children: .some([leaf]))
    let plain = Tree(value: 1, children: nil)
}
"#,
            ["Tree<$>", "Optional<[Tree<$>]>"],
        ),
        (
            r#"
class Counter { var n: Int }
enum Link<T> {
    case end
    case more([Tree<T>])
}
struct Tree<T> { let value: T; let next: Link<T> }
func main() {
    let leaf = Tree(value: Counter(n: 1), next: .end)
    let root = Tree(value: Counter(n: 2), next: .more([leaf]))
    let plain = Tree(value: 1, next: .end)
}
"#,
            ["Tree<$>", "Link<$>"],
        ),
        (
            r#"
class Counter { var n: Int }
enum Even<T> {
    case end
    case next(T, [Odd<T>])
}
enum Odd<T> {
    case last(T)
    case next([Even<T>])
}
func main() {
    let even: Even<Counter> = .next(Counter(n: 2), [.last(Counter(n: 1))])
    let plain: Even<Int> = .next(2, [.last(1)])
}
"#,
            ["Even<$>", "Odd<$>"],
        ),
    ] {
        let (module, dump) = lower_ok(source);
        let structs = module.structs.iter().map(|def| (&def.name, def.is_send));
        let enums = module.enums.iter().map(|def| (&def.name, def.is_send));
        let found: std::collections::HashMap<_, _> = structs.chain(enums).collect();
        for name in names {
            for (argument, is_send) in [("Int", true), ("Counter", false)] {
                let name = name.replace('$', argument);
                assert_eq!(found.get(&name), Some(&is_send), "{name}\n{dump}");
            }
        }
    }
}

/// A generic type and a plain one that stores the same have the same mark. The
/// checker gives one answer for both, and lowering stores it.
#[test]
fn a_generic_type_has_the_mark_of_a_plain_one() {
    // The declaration, with `$N` for the name and `$T` for what it stores, and
    // the marks with `Int` and with `Counter`.
    let table = [
        ("class $N { let value: $T }", true, false),
        ("class $N { var value: $T }", false, false),
        ("struct $N { let value: $T }", true, false),
        ("struct $N { let value: [Int: $T?] }", true, false),
        ("enum $N { case none; case some(Int, $T) }", true, false),
        ("struct $N { let value: $T; let next: [$N] }", true, false),
        ("enum $N { case end; case more($T, [$N]) }", true, false),
        ("class $N { let value: $T; let next: $N? }", true, false),
        ("struct $N { let run: ($T) -> Int }", false, false),
        ("struct $N { let run: (($T) -> Int) & Send }", true, true),
        ("class $N { let run: (() -> $T) & Send }", true, true),
    ];
    for (shape, with_int, with_counter) in table {
        let plain = |name, stored| shape.replace("$N", name).replace("$T", stored);
        // The head declares the parameter, and a use inside passes it on.
        let generic = plain("Generic<T>", "T");
        let source = format!(
            "class Counter {{ var n: Int }}
{generic}
{}
{}
func main() {{
    let a: Generic<Int>? = nil
    let b: Generic<Counter>? = nil
    let c: PlainInt? = nil
    let d: PlainCounter? = nil
}}",
            plain("PlainInt", "Int"),
            plain("PlainCounter", "Counter"),
        );
        for (name, is_send) in [
            ("Generic<Int>", with_int),
            ("PlainInt", with_int),
            ("Generic<Counter>", with_counter),
            ("PlainCounter", with_counter),
        ] {
            assert_eq!(mark(&source, name), Some(is_send), "{name}\n{source}");
        }
    }
}

/// A mutex holds only what is `Send`, so there is no private argument to
/// compare. The mutable field of an actor would make any other type private.
#[test]
fn the_owner_of_a_mutex_has_the_mark() {
    for shape in [
        "class $N { let value: Mutex<$T> }",
        "actor $N { var turns: Int = 0; let value: Mutex<$T> }",
    ] {
        let plain = |name, stored| shape.replace("$N", name).replace("$T", stored);
        let source = format!(
            "{}
{}
func main() {{
    let a: Generic<Int>? = nil
    let b: Plain? = nil
}}",
            plain("Generic<T: Send>", "T"),
            plain("Plain", "Int"),
        );
        for name in ["Generic<Int>", "Plain"] {
            assert_eq!(mark(&source, name), Some(true), "{name}\n{source}");
        }
    }
}

/// Nobody can make this mutex (E0370), but a declaration may name its type. The
/// mark of its storage then follows the private value that it would hold.
#[test]
fn a_mutex_of_a_private_type_can_be_declared() {
    let source = "class Counter { var n: Int }
class Holder { let value: Mutex<Counter> }
func main() { let a: Holder? = nil }";
    assert_eq!(mark(source, "MutexBox"), Some(false));
}

/// Only the use of a generic type names the implementation that chooses its
/// associated type. The mark has to follow that choice, as the checker does.
#[test]
fn a_stored_associated_type_decides_the_mark() {
    for shape in [
        "class $N { let value: $T }",
        "struct $N { let value: $T? }",
        "enum $N { case none; case some($T) }",
        // The chosen type can store the generic one again.
        "struct $N { let value: [$T] }",
    ] {
        for (chosen, is_send) in [
            ("Int", true),
            ("Counter", false),
            ("Fixed", true),
            ("Back", true),
        ] {
            let generic = shape
                .replace("$N", "Generic<E: Endpoint>")
                .replace("$T", "E.Conn");
            let plain = shape.replace("$N", "Plain").replace("$T", chosen);
            let source = format!(
                "trait Endpoint {{ associatedtype Conn
    func open() -> Self.Conn? }}
class Counter {{ var n: Int }}
class Fixed {{ let n: Int }}
class Back {{ let all: [Generic<Notes>] }}
struct Notes {{ let n: Int }}
impl Endpoint for Notes {{ func open() -> {chosen}? {{ nil }} }}
{generic}
{plain}
struct Owner {{ let stored: Generic<Notes> }}
func main() {{
    let a: Generic<Notes>? = nil
    let b: Plain? = nil
    let c: Owner? = nil
}}"
            );
            for name in ["Generic<Notes>", "Plain", "Owner"] {
                assert_eq!(mark(&source, name), Some(is_send), "{name}\n{source}");
            }
        }
    }
}

/// The mark of the struct, enum or class called `name`.
fn mark(source: &str, name: &str) -> Option<bool> {
    let (module, _) = lower_ok(source);
    let structs = module.structs.iter().map(|def| (&def.name, def.is_send));
    let enums = module.enums.iter().map(|def| (&def.name, def.is_send));
    let classes = module.classes.iter().map(|def| (&def.name, def.is_send));
    let mut all = structs.chain(enums).chain(classes);
    all.find(|(found, _)| *found == name).map(|(_, mark)| mark)
}

#[test]
fn cycle_membership_depends_on_concrete_storage() {
    let (module, dump) = lower_ok(
        r#"
class Cell<T> { var value: T? = nil }
impl Drop for Cell<Int> { func drop() {} }
class Owner { let inner: Cell<Owner> }
class Node { var next: Node? = nil }
class Watch { weak var current: Cell<Owner>? = nil }
class Tag<T> { let number: Int }
class Index { let tag: Tag<() -> Int> }
impl Drop for Index { func drop() {} }
func main() {
    let owner = Owner(inner: Cell<Owner>())
    owner.inner.value = .some(owner)
    let plain = Cell<Int>()
    let callback = Cell<() -> Int>()
    let list = Cell<Node>()
    let observer = Watch()
    let index = Index(tag: Tag<() -> Int>(number: 1))
}
"#,
    );
    for (name, member, reaches, drop) in [
        ("Cell<Owner>", true, true, false),
        ("Cell<Int>", false, false, true),
        ("Cell<() -> Int>", true, true, false),
        ("Cell<Node>", false, true, false),
        ("Watch", false, false, false),
        ("Index", false, false, true),
    ] {
        let def = module
            .classes
            .iter()
            .find(|c| c.name == name)
            .expect("class");
        assert_eq!(
            (def.can_cycle, def.reaches_cycle, def.has_drop),
            (member, reaches, drop),
            "{name}: {dump}"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Control Flow, Tuple Swap, Pattern Matching
// ---------------------------------------------------------------------------

#[test]
fn t13_if_guard_while_break_continue() {
    let src = r#"
func countUp(_ limit: Int?) -> Int {
    guard let n = limit else {
        return 0
    }
    var i = 0
    var sum = 0
    while i < n {
        i += 1
        if i == 3 {
            continue
        }
        if i > 6 {
            break
        }
        sum += i
    }
    return sum
}

func main() {
    print(countUp(.some(10)))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_poll_check"),
        "while loop must poll:\n{dump}"
    );
}

#[test]
fn t14_tuple_destructuring_swap_and_compound_assignments() {
    let src = r#"
func swapTest(_ x: Int, _ y: Int) -> Int {
    var (a, b) = (x, y)
    (a, b) = (b, a)
    a += 10
    b -= 2
    return a * 100 + b
}

func main() {
    print(swapTest(3, 7))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("swap_rhs"),
        "expected tuple swap temp:\n{dump}"
    );
}

/// Sema proves that the pattern of a `let` or `for` matches every value.
/// MIR tests the case all the same and traps on the other side, so that a
/// payload is never read from a value of another case.
#[test]
fn a_let_or_for_pattern_tests_its_case_before_reading_the_payload() {
    let src = r#"
enum Wrapper { case value(Int, String) }

func first(_ w: Wrapper) -> Int {
    let .value(n, _) = w
    return n
}

func sum(_ items: [(Int, Wrapper)]) -> Int {
    var total = 0
    for (i, .value(n, _)) in items { total += i * n }
    return total
}

func names(_ pairs: [(Int, Int)]) -> Int {
    var total = 0
    for pair in pairs {
        let (a, _) = pair
        total += a
    }
    return total
}

func main() {
    print(first(.value(4, "four")) + sum([(2, .value(3, "three"))]) + names([(1, 2)]))
}
"#;
    let (_, dump) = lower_ok(src);
    let body = |name: &str| {
        let start = dump.find(&format!("fn {name}$")).unwrap_or(dump.len());
        let rest = &dump[start..];
        &rest[..rest.find("\n  }\n").unwrap_or(rest.len())]
    };
    for name in ["first", "sum"] {
        let function = body(name);
        assert!(function.contains("Discriminant("), "{name}:\n{function}");
        assert_eq!(
            function.matches("trap(unreachable)").count(),
            1,
            "{name}:\n{function}"
        );
    }
    // A name has no test. A tuple of names has one block for a failure
    // that nothing reaches.
    let function = body("names");
    assert!(!function.contains("Discriminant("), "{function}");
    assert_eq!(
        function.matches("trap(unreachable)").count(),
        1,
        "{function}"
    );
}

#[test]
fn t15_nested_pattern_matching_with_guards_and_or_patterns() {
    let src = r#"
enum Packet {
    case ping
    case data(Int, String)
    case err(Int)
}

func classify(_ p: Packet) -> Int {
    match p {
        case .ping => 0
        case .data(let n, _) if n > 10 => n
        case .data(let n, _) => n + 1
        case .err(1) | .err(2) => -1
        case .err(let code) => -code
    }
}

func main() {
    print(classify(.data(15, "hi")))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("Discriminant("),
        "expected Discriminant:\n{dump}"
    );
    assert!(dump.contains("switchInt"), "expected switchInt:\n{dump}");
}

#[test]
fn t16_never_zero_variant_enum_in_result() {
    let src = r#"
func infallible() -> Result<Int, Never> {
    .ok(42)
}

func main() {
    let ans: Result<Int, Never> = infallible()
    print(ans.unwrapOr(0))
}
"#;
    let (m, _) = lower_ok(src);
    let never_def = m.enums.iter().find(|e| e.name == "Never");
    assert!(never_def.is_some(), "expected Never enum def in MirModule");
    assert!(
        never_def.unwrap().variants.is_empty(),
        "Never must have 0 variants"
    );
}

// ---------------------------------------------------------------------------
// 6. Optionals (`?.`, `??`, `!`) & Result (`?`, combinators)
// ---------------------------------------------------------------------------

#[test]
fn t17_optional_chaining_lazy_coalesce_and_force_unwrap() {
    let src = r#"
struct Profile {
    let bio: String?
    let age: Int
}

func fallback() -> Int {
    99
}

func main() {
    let p: Profile? = .some(Profile(bio: .some("hello"), age: 30))
    let ageOpt: Int? = p?.age
    let bioOpt: String? = p?.bio
    let age = ageOpt ?? fallback()
    let bio = bioOpt!
    print(age)
    print(bio)
}
"#;
    use finch_mir::{Operand, Projection, Rvalue, StatementKind};
    let (module, dump) = lower_ok(src);
    let main = &module.functions[module.entry_fn.unwrap().index()];
    let mut fields: Vec<_> = main
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|stmt| {
            let StatementKind::Assign {
                value: Rvalue::Use(Operand::Copy(src)),
                ..
            } = &stmt.kind
            else {
                return None;
            };
            match src.projections.as_slice() {
                [Projection::Field(index)] => Some(*index),
                _ => None,
            }
        })
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, [0, 1], "read each profile field once:\n{dump}");
    assert!(
        !dump.contains("Optional<Optional<String>>"),
        "flatten the optional bio:\n{dump}"
    );
    assert!(
        dump.contains("coal_res"),
        "expected lazy ?? lowering:\n{dump}"
    );
    assert!(
        dump.contains("force_unwrap_nil"),
        "expected ! force-unwrap trap:\n{dump}"
    );
}

#[test]
fn t18_result_propagate_and_combinators_plus_optional_combinators() {
    let src = r#"
enum MyErr {
    case bad
}

func parse(_ x: Int) -> Result<Int, MyErr> {
    if x < 0 {
        return .err(.bad)
    }
    return .ok(x * 2)
}

func pipeline(_ x: Int) -> Result<Int, MyErr> {
    let a = parse(x)?
    let b = parse(a)?
    return .ok(b + 1)
}

func main() {
    let r = pipeline(5)
        .map { v in v + 10 }
        .andThen { v in parse(v) }
        .unwrapOr(0)
    print(r)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("try_res"),
        "expected ? propagation lowering:\n{dump}"
    );
    assert!(
        dump.contains("res_comb"),
        "expected Result combinator lowering:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 7. Closures (Snapshot, SharedMutableBox, FuncRef & Bound Methods)
// ---------------------------------------------------------------------------

#[test]
fn t19_closures_shared_mutable_box_and_snapshot_captures() {
    let src = r#"
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}

func main() {
    let next = makeCounter()
    let alias = next
    print(next())
    print(alias())
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.classes.iter().any(|c| c.name == "MutableBox"),
        "expected MutableBox class for shared mutable var:\n{dump}"
    );
    assert!(
        dump.contains("AllocClosure"),
        "expected AllocClosure:\n{dump}"
    );
}

#[test]
fn scalar_updates_use_the_environments_cell_without_an_extra_arc_claim() {
    let (_, dump) = lower_ok(
        r#"
func main() {
    var x = 10
    let step: () -> Void = { x += 1 }
    step()
    print(x)
}
"#,
    );
    assert!(
        dump.contains("->0->0 = "),
        "expected direct cell write:\n{dump}"
    );
    assert!(
        !dump.contains("RcInc(_1->0)"),
        "unexpected cell retain:\n{dump}"
    );
}

#[test]
fn t20_func_ref_and_bound_method_values() {
    use finch_mir::{Rvalue, StatementKind};

    let src = r#"
func double(_ x: Int) -> Int {
    x * 2
}

struct Adder {
    let base: Int
}

impl Adder {
    func add(_ x: Int) -> Int {
        self.base + x
    }
}

actor Counter { let base: Int }
impl Counter { func add(_ x: Int) -> Int { self.base + x } }

func apply(_ f: (Int) -> Int, _ v: Int) -> Int {
    f(v)
}

func main() {
    let f = double
    let a = Adder(base: 10)
    let g = a.add
    let b = Adder(base: 20)
    let h = b.add
    let counter = Counter(base: 2)
    let i = counter.add
    let j = counter.add
    precondition(apply(g, 1) + apply(h, 2) == 33)
    precondition(apply(i, 2) + apply(j, 4) == apply(f, 5))
}
"#;
    let (module, dump) = lower_ok(src);
    assert!(
        dump.contains("fnref_wrap"),
        "expected FuncRef wrapper:\n{dump}"
    );
    let mut bound = Vec::new();
    for block in module.functions.iter().flat_map(|f| &f.blocks) {
        for stmt in &block.statements {
            if let StatementKind::Assign {
                value: Rvalue::AllocClosure { func, captures },
                ..
            } = &stmt.kind
                && let [receiver] = captures.as_slice()
            {
                bound.push((*func, receiver.place(), stmt.span));
            }
        }
    }
    assert_eq!(bound.len(), 4, "{dump}");
    assert_eq!(bound[0].0, bound[1].0, "same method needs one adapter");
    assert_ne!(bound[0].1, bound[1].1, "the captures must stay distinct");
    for &(func, _, site) in &bound[2..] {
        assert_eq!(module.functions[func.index()].span, site);
    }
    assert_ne!(bound[2].2, bound[3].2, "keep both actor call sites");
}

// ---------------------------------------------------------------------------
// 8. For Loops & Cursor SROA (`Range`, `ClosedRange`, `Array`, `String`, Custom `Iterable`)
// ---------------------------------------------------------------------------

#[test]
fn t21_for_range_sroa_eliminates_cursor_alloc_and_preserves_poll() {
    let src = r#"
func sumRange(_ n: Int) -> Int {
    var total = 0
    for i in 0..<n {
        total += i
    }
    for j in 1...5 {
        total += j
    }
    return total
}

func main() {
    print(sumRange(10))
}
"#;
    let (_, opt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: true,
            ..LowerOptions::default()
        },
    );
    assert!(
        !opt_dump.contains("AllocClass RangeCursor")
            && !opt_dump.contains("AllocClass ClosedRangeCursor"),
        "SROA must eliminate RangeCursor heap allocation:\n{opt_dump}"
    );
    assert!(
        !opt_dump.contains("rt_scope_begin"),
        "SROA must elide unused traversal scope:\n{opt_dump}"
    );
    assert!(
        opt_dump.contains("rt_poll_check"),
        "back-edge poll must be preserved:\n{opt_dump}"
    );

    // Without optimization, RangeCursor AllocClass remains (baseline path) and
    // `rt_scope_begin` passes its 1-arg `const null` parent pointer matching `finch-rt`.
    let (_, unopt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        unopt_dump.contains("AllocClass RangeCursor"),
        "unoptimized path should keep RangeCursor AllocClass:\n{unopt_dump}"
    );
    assert!(
        unopt_dump.contains("rt_scope_begin(const null)"),
        "unoptimized range loop must pass 1-arg parent pointer to rt_scope_begin:\n{unopt_dump}"
    );
    assert!(
        !unopt_dump.contains("rt_scope_begin()"),
        "rt_scope_begin must never be called with 0 args:\n{unopt_dump}"
    );
}

#[test]
fn utf8_cursor_reads_its_string_snapshot_without_materializing_an_array() {
    let src = r#"
func first<S: Iterable>(_ source: S) -> S.Item? {
    for item in source { return .some(item) }
    return nil
}
func main() {
    let text = "café"
    precondition(first(text.utf8) == .some(99))
}
"#;
    for optimize in [false, true] {
        let (_, dump) = lower_with_opts(
            src,
            LowerOptions {
                optimize,
                ..LowerOptions::default()
            },
        );
        assert!(!dump.contains("rt_string_utf8_to_array"), "{dump}");
        assert!(dump.contains("rt_string_byte_at"), "{dump}");
        assert_eq!(dump.contains("AllocClass Utf8Cursor"), !optimize, "{dump}");
    }
}

#[test]
fn string_cursor_sroa_keeps_aliases_on_one_position_and_respects_escape() {
    let (_, local) = lower_ok(
        r#"
func main() {
    let text = "ab"
    let a = text.iter()
    let b = a.iter()
    precondition(a.next() == .some("a"))
    precondition(b.next() == .some("b"))
}
"#,
    );
    assert!(!local.contains("AllocClass StringCursor"), "{local}");
    assert!(local.contains("rt_string_cluster_at"), "{local}");

    let (_, escaped) = lower_ok(
        r#"
func read<C: Cursor>(_ cursor: C) -> C.Item? { cursor.next() }
func main() {
    let text = "ab"
    let a = text.utf8.iter()
    let b = a.iter()
    precondition(read(b) == .some(97))
    precondition(a.next() == .some(98))
}
"#,
    );
    assert!(escaped.contains("AllocClass Utf8Cursor"), "{escaped}");
}

#[test]
fn t22_for_array_sroa_eliminates_cursor_alloc_and_preserves_snapshot_arc() {
    let src = r#"
func sumArray(_ items: [Int]) -> Int {
    var total = 0
    for x in items {
        total += x
    }
    return total
}

func main() {
    let nums = [1, 2, 3, 4]
    print(sumArray(nums))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        !dump.contains("AllocClass ArrayCursor"),
        "SROA must eliminate ArrayCursor heap allocation:\n{dump}"
    );
    assert!(
        dump.contains("rt_poll_check"),
        "Array loop must preserve back-edge poll:\n{dump}"
    );
    assert!(
        dump.contains("RcDec("),
        "Array snapshot ARC release must be preserved:\n{dump}"
    );

    let (_, unopt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        unopt_dump.contains("rt_scope_begin(const null)"),
        "unoptimized array loop must pass 1-arg parent pointer to rt_scope_begin:\n{unopt_dump}"
    );
    assert!(
        !unopt_dump.contains("rt_scope_begin()"),
        "rt_scope_begin must never be called with 0 args:\n{unopt_dump}"
    );
}

#[test]
fn recursive_associated_layout_cannot_be_lowered_as_void() {
    let mut sema = check_source(
        "recursive_projection.finch",
        r#"
trait Reader {
    associatedtype Item
    func read() -> Self.Item
}
struct Port { let value: String }
impl Reader for Port { func read() -> String { self.value } }
func relay<S: Reader>(_ source: S) -> S.Item { source.read() }
func main() { print(relay(Port(value: "ok"))) }
"#,
    );
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    lower_typed_package(&sema.package, &LowerOptions::default()).expect("valid association");
    // Simulate a broken conformance table after checking. The projection
    // must stop at the cycle and the unresolved result must block codegen.
    let conf = sema
        .package
        .conformances
        .iter_mut()
        .find(|c| c.assoc_bindings.contains_key("Item"))
        .expect("Reader conformance");
    conf.assoc_bindings.insert(
        "Item".into(),
        Ty::AssocProj {
            base: Box::new(conf.target_ty.clone()),
            trait_def: conf.trait_def,
            assoc_name: "Item".into(),
        },
    );
    let errors = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect_err("an unresolved associated type cannot be a result slot");
    assert!(
        errors
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("cannot determine layout")),
        "{:?}",
        errors.diagnostics()
    );
}

#[test]
fn implicit_cursor_requires_the_declared_in_label() {
    let mut sema = check_source(
        "cursor_label.finch",
        r#"
class Position { var n: Int = 0 }
impl Cursor for Position { func next() -> Int? { nil } }
struct Numbers { let count: Int }
impl Iterable for Numbers {
    func cursor(in scope: Scope) -> Position { Position() }
}
func main() { for n in Numbers(count: 0) { print(n) } }
"#,
    );
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    lower_typed_package(&sema.package, &LowerOptions::default()).expect("valid cursor(in:)");
    // Keep the name, arity, and target function. Only the label is wrong.
    let conf = sema
        .package
        .conformances
        .iter_mut()
        .find(|c| c.trait_def == finch_sema::WellKnown::Iterable.def_id())
        .expect("Numbers is Iterable");
    let key = finch_sema::CallableKey::new("cursor", vec![Some("in".into())]);
    let method = conf.method_impls.remove(&key).expect("cursor(in:)");
    conf.method_impls.insert(
        finch_sema::CallableKey::new("cursor", vec![Some("from".into())]),
        method,
    );
    let errors = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect_err("cursor(from:) cannot stand in for cursor(in:)");
    assert!(
        errors
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("missing `cursor` implementation")),
        "{:?}",
        errors.diagnostics()
    );
}

#[test]
fn t23_for_string_graphemes_and_custom_iterable_cursor() {
    let src = r#"
class StepCursor {
    var cur: Int
    let limit: Int
}

impl Cursor for StepCursor {
    func next() -> Int? {
        if self.cur >= self.limit {
            return nil
        }
        let v = self.cur
        self.cur += 1
        return .some(v)
    }
}

struct CounterSeq {
    let limit: Int
}

impl Iterable for CounterSeq {
    func cursor(in scope: Scope) -> StepCursor {
        StepCursor(cur: 0, limit: self.limit)
    }
}

func main() {
    var clusters = 0
    for ch in "hello" {
        let _ = ch
        clusters += 1
    }
    var sum = 0
    for n in CounterSeq(limit: 4) {
        sum += n
    }
    print(clusters + sum)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_string_cluster_at"),
        "String for-loop must iterate grapheme clusters:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "Custom Iterable for-loop must drain traversal scope:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 9. Concurrency: `par let`, `par let ...?`, `withScope`, `scoped`, indirect `scoped`
// ---------------------------------------------------------------------------

#[test]
fn repeated_parallel_results_are_fresh_even_when_the_parent_reuses_its_binding() {
    let src = r#"
class Counter { var n: Int }
func increment(_ c: Counter) -> Counter {
    c.n += 1
    return c
}
func main() {
    var c = Counter(n: 0)
    for _ in 0..<3 {
        par let next = increment(move c)
        c = next
    }
    print(c.n)
}
"#;
    for optimize in [false, true] {
        let (_, dump) = lower_with_opts(
            src,
            LowerOptions {
                optimize,
                ..LowerOptions::default()
            },
        );
        assert!(dump.contains("joined("), "{dump}");
    }
}

#[test]
fn t24_par_let_plain_and_propagating_with_immediate_signal_err() {
    let src = r#"
enum FetchErr {
    case failed
}

func fetchA(_ x: Int) -> Result<Int, FetchErr> {
    .ok(x + 1)
}

func fetchB(_ y: Int) -> Int {
    y * 2
}

func load(_ n: Int) -> Result<Int, FetchErr> {
    par let a = fetchA(n)?
    par let b = fetchB(n)
    return .ok(a + b)
}

func main() {
    match load(10) {
        case .ok(let v) => print(v)
        case .err(_) => print(-1)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("par_thunk_"),
        "expected par let child thunk:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_signal_err"),
        "par let ...? must signal err inside child thunk:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected rt_scope_spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_task_join"),
        "expected lazy rt_task_join:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected scope drain:\n{dump}"
    );
}

#[test]
fn par_let_captures_must_match_the_child_entry() {
    use finch_mir::{MirConst, Operand, TerminatorKind};

    let (module, _) = lower_ok(
        r#"
func plusOne(_ x: Int) -> Int { x + 1 }
func compute(_ input: Int) -> Int {
    par let result = plusOne(input)
    return result
}
func main() { precondition(compute(41) == 42) }
"#,
    );
    for (captures, reason) in [
        (vec![], "capture count"),
        (
            vec![Operand::const_i64(1), Operand::const_i64(2)],
            "capture count",
        ),
        (vec![Operand::const_bool(true)], "capture #0"),
    ] {
        let mut edited = module.clone();
        let args = edited
            .functions
            .iter_mut()
            .flat_map(|f| &mut f.blocks)
            .find_map(|b| match &mut b.terminator.as_mut()?.kind {
                TerminatorKind::Call { callee, args, .. }
                    if callee.runtime_name() == Some(finch_abi::symbols::RT_SCOPE_SPAWN)
                        && matches!(args.get(1), Some(Operand::Const(MirConst::FnPtr(_)))) =>
                {
                    Some(args)
                }
                _ => None,
            })
            .expect("par let spawn");
        assert_eq!(args.len(), 3);
        args.truncate(2);
        args.extend(captures);
        let errors = verify_module(&edited).expect_err("invalid child capture list");
        assert!(
            errors.iter().any(|e| e.message.contains(reason)),
            "{errors:?}"
        );
    }
}

#[test]
fn t25_with_scope_and_spawn_drains_children() {
    let src = r#"
func main() {
    let v: Int = withScope { scope in
        scope.spawn {
            print(1)
        }
        return 2
    }
    print(v)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_scope_begin"),
        "expected rt_scope_begin:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected rt_scope_spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_cancel"),
        "expected rt_scope_cancel:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected rt_scope_drain:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_end"),
        "expected rt_scope_end:\n{dump}"
    );
}

fn publication_modes(m: &MirModule) -> Vec<HandoffMode> {
    m.functions
        .iter()
        .flat_map(|f| f.handoffs())
        .flat_map(|(_, meta)| meta.args.iter().map(|arg| arg.mode))
        .collect()
}

#[test]
fn reusable_publication_arguments_keep_their_sender_claim() {
    for source in [
        r#"
func main() {
    withScope { scope in
        let label = "hello"
        let work: () -> Void = { print(label) }
        scope.spawn(work)
        scope.spawn(work)
    }
}
"#,
        r#"
import sync
class Counter { var value: Int }
let counter = Service<Counter>()
func main() {
    let offset = 1
    let read: (Counter) -> Int = { state in state.value + offset }
    let _: Result<Int, ServiceError> = counter.call(read)
    let _: Result<Int, ServiceError> = counter.call(read)
}
"#,
    ] {
        let (m, dump) = lower_ok(source);
        assert_eq!(publication_modes(&m), [HandoffMode::ShareCopy; 2], "{dump}");
        assert_eq!(dump.matches("MakeShared(").count(), 2, "{dump}");
    }
}

#[test]
fn explicit_move_can_transfer_a_shareable_value() {
    let (m, dump) = lower_ok(
        r#"
func size(_ text: String) -> Int { text.count }
func main() {
    let message = "hello"
    par let first = size(message)
    par let second = size(move message)
    print(first + second)
}
"#,
    );
    assert_eq!(
        publication_modes(&m),
        [HandoffMode::ShareCopy, HandoffMode::Transfer],
        "{dump}"
    );
}

#[test]
fn a_child_task_still_requires_exclusive_private_state() {
    let source = r#"
class Job { var attempts: Int }
func finish(_ job: Job) -> Int { job.attempts }
func main() {
    let job = Job(attempts: 3)
    par let attempts = finish(move job)
    print(attempts)
}
"#;
    let (m, dump) = lower_ok(source);
    assert_eq!(publication_modes(&m), [HandoffMode::Transfer], "{dump}");
    let invalid = check_source("no-move.finch", source.replace("move job", "job"));
    let codes: Vec<_> = invalid
        .diagnostics
        .diagnostics()
        .iter()
        .filter_map(|d| d.code.map(|code| code.as_str().to_owned()))
        .collect();
    assert_eq!(codes, ["E0421"], "{:?}", invalid.diagnostics.diagnostics());
}

#[test]
fn named_work_still_rejects_mutable_captures_at_a_task_boundary() {
    let invalid = check_source(
        "mutable.finch",
        r#"
func main() {
    withScope { scope in
        var total = 0
        let work: () -> Void = { total += 1 }
        scope.spawn(work)
    }
}
"#,
    );
    assert!(
        invalid
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|code| code.as_str() == "E0421"))
    );
}

#[test]
fn t26_scoped_direct_acquire_and_indirect_funcref_arm_before_poll() {
    let src = r#"
func acquireToken() -> Int {
    42
}

func releaseToken(_ tok: Int) {
    let _ = tok
}

func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ print(1) }, { releaseToken(1) })
}

func main() {
    let a = scoped {
        10
    } onExit: {
        releaseToken(0)
    }

    let b = scoped(acquire: { acquireToken() }) { tok in
        tok + 1
    } onExit: { tok in
        releaseToken(tok)
    }

    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
    print(a + b)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        dump.contains("ArmExitAction("),
        "expected ArmExitAction:\n{dump}"
    );
    assert!(
        dump.contains("ConsumeExitAction("),
        "expected ConsumeExitAction:\n{dump}"
    );
    assert!(
        dump.contains("SetCancelMask(true)"),
        "expected masked onExit:\n{dump}"
    );
    assert!(
        dump.contains("$builtin_ref_Scoped_"),
        "indirect scoped FuncRef must keep scoped cleanup on its callable entry:\n{dump}"
    );
    // Every `MirCallee::Closure` call (including masked `onExit:` and `$builtin_ref_Scoped_*`)
    // MUST carry `err.is_some() || cancel.is_some()` so Cranelift emits `FuncAbiMode::ThreeExit`!
    for func in &m.functions {
        for blk in &func.blocks {
            if let Some(term) = &blk.terminator
                && let finch_mir::TerminatorKind::Call {
                    callee: finch_mir::MirCallee::Closure(_),
                    err,
                    cancel,
                    ..
                } = &term.kind
            {
                assert!(
                    err.is_some() || cancel.is_some(),
                    "Closure call in `{}` at {} must use ThreeExit ABI (err or cancel edge required):\n{dump}",
                    func.symbol,
                    blk.id
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 10. `assert` (debug_assertions on/off), `precondition`, `@Test` + `#expect`
// ---------------------------------------------------------------------------

#[test]
fn t27_assert_evaluates_arg_even_when_debug_assertions_disabled() {
    let src = r#"
func checkFlag() -> Bool {
    print(1)
    return true
}

func main() {
    assert(checkFlag())
    precondition(true)
}
"#;
    let (_, dbg_dump) = lower_with_opts(
        src,
        LowerOptions {
            debug_assertions: true,
            ..LowerOptions::default()
        },
    );
    assert!(
        dbg_dump.contains("rt_assert_fail"),
        "debug mode must emit rt_assert_fail:\n{dbg_dump}"
    );
    assert!(
        dbg_dump.contains("rt_precondition_fail"),
        "precondition must always emit rt_precondition_fail:\n{dbg_dump}"
    );

    let (_, rel_dump) = lower_with_opts(
        src,
        LowerOptions {
            debug_assertions: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        !rel_dump.contains("rt_assert_fail"),
        "release mode must omit rt_assert_fail:\n{rel_dump}"
    );
    assert!(
        rel_dump.contains("checkFlag"),
        "assert must STILL evaluate its argument in release mode:\n{rel_dump}"
    );
    assert!(
        rel_dump.contains("rt_precondition_fail"),
        "precondition must still check in release mode:\n{rel_dump}"
    );
}

#[test]
fn t28_test_mode_generates_finch_main_harness_with_expect() {
    let src = r#"
@Test
func testAddition() {
    let x = 2 + 2
    #expect(x == 4)
}

@Test
func testStrings() {
    let s = "hi" + "!"
    #expect(s == "hi!")
}
"#;
    let (m, dump) = lower_with_opts(
        src,
        LowerOptions {
            test_mode: true,
            ..LowerOptions::default()
        },
    );
    assert!(m.entry_fn.is_some(), "test harness must set entry_fn");
    assert!(
        dump.contains("fn finch_main("),
        "expected synthesized finch_main:\n{dump}"
    );
    assert!(
        dump.contains("testAddition"),
        "harness must call testAddition:\n{dump}"
    );
    assert!(
        dump.contains("testStrings"),
        "harness must call testStrings:\n{dump}"
    );
    assert!(
        dump.contains("rt_test_note"),
        "#expect must call rt_test_note:\n{dump}"
    );
    assert!(
        dump.contains("#expect(x == 4)"),
        "#expect must embed source text:\n{dump}"
    );
}

/// A test without a limit of memory pays nothing for those that have one.
#[test]
fn only_a_test_with_memory_asks_for_the_limit() {
    let calls = |source: &str| {
        let options = LowerOptions {
            test_mode: true,
            ..LowerOptions::default()
        };
        let (_, dump) = lower_with_opts(source, options);
        dump.matches("rt_test_memory_limit").count()
    };
    assert_eq!(calls("@Test(limit: .seconds(5)) func a() {}"), 0);
    let both = "@Test(memory: .mib(64)) func a() {}\n@Test func b() {}";
    assert_eq!(calls(both), 1);
}

#[test]
fn the_entry_of_a_test_program_only_selects_a_case() {
    let entry = |cases: usize| {
        let tests = (0..cases).map(|n| format!("@Test func number{n}() {{ #expect({n} >= 0) }}\n"));
        let (module, dump) = lower_with_opts(
            &tests.collect::<String>(),
            LowerOptions {
                test_mode: true,
                ..LowerOptions::default()
            },
        );
        for n in 0..cases {
            let case = format!("fn finch_main$case{n}(");
            assert_eq!(dump.matches(&case).count(), 1, "{case}:\n{dump}");
        }
        let entry = &module.functions[module.entry_fn.unwrap().index()];
        (entry.blocks.len(), entry.locals.len())
    };
    let ((blocks, locals), (more_blocks, same_locals)) = (entry(2), entry(12));
    // The passes keep a state for each local in each block.
    assert_eq!(same_locals, locals);
    assert_eq!(more_blocks, blocks + 10);
}

// ---------------------------------------------------------------------------
// 11. Module State (`Atomic`, `Service`), Strings, Collections, Sync, Tasks
// ---------------------------------------------------------------------------

#[test]
fn t29_module_let_atomic_and_service() {
    let src = r#"
import sync

let hits = Atomic(0)
let limit = 100

func main() {
    let n1 = hits.add(1)
    let prev = hits.fetchAdd(2)
    let cur = hits.read()
    print(n1 + prev + cur + limit)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_module_atomic") && !dump.contains("rt_atomic_new"),
        "expected reuse of rt_module_atomic:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_add"),
        "expected rt_atomic_add:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_fetch_add"),
        "expected rt_atomic_fetch_add:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_read"),
        "expected rt_atomic_read:\n{dump}"
    );
}

#[test]
fn t30_string_interpolation_utf8_clusters_normalize_slice() {
    let src = r#"
func main() {
    let name = "Finch"
    let n = 42
    let msg = f"Hello, {name}! answer={n}"
    let c = msg.count
    let b = msg.utf8.count
    let p = msg.prefix(5)
    let norm = msg.normalized(.nfc)
    let sl = msg.slice(utf8: 0..<5)
    print(c + b)
    print(p)
    print(norm)
    if let s = sl {
        print(s)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_string_from_i64"),
        "expected interpolation i64 conv:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_concat"),
        "expected string concat:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_cluster_count"),
        "expected cluster count:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_byte_len"),
        "expected utf8 byte len:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_prefix"),
        "expected prefix:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_normalize"),
        "expected normalize:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_slice_utf8"),
        "expected slice_utf8:\n{dump}"
    );
}

#[test]
fn source_and_generated_loops_poll_and_drain_active_children_on_cancellation() {
    use finch_abi::symbols;
    use finch_mir::TerminatorKind;

    for (operation, expected_loops) in [
        ("a.forEach { x in print(x) }", 1),
        ("_ = a.map { x in x + x }", 1),
        ("_ = a.filter { x in x == \"a\" }", 1),
        ("_ = a.compactMap { x in keep(x) }", 1),
        // The results are joined in one step each.
        ("_ = a.flatMap { x in [x, x] }", 1),
        ("_ = a.reduce(\"\") { acc, x in acc + x }", 1),
        ("_ = a.enumerated()", 1),
        ("_ = a.allSatisfy { x in x == \"a\" }", 1),
        ("_ = a.contains(\"b\")", 1),
        ("_ = a.contains(where: { x in x == \"b\" })", 1),
        // An update cannot stop halfway, since the variable it will be stored
        // in may be empty until then.
        ("_ = a.appending(contentsOf: a)", 0),
        ("_ = a.inserting(\"c\", at: 1)", 0),
        ("_ = a.removing(at: 1)", 0),
        ("_ = a.removingFirst()", 0),
        ("_ = a.removingLast()", 0),
        ("_ = a.reversed()", 1),
        ("_ = a.sorted()", 2),
        ("_ = a.sorted(by: { x, y in x < y })", 2),
        ("_ = Set.from(a)", 1),
        ("_ = [\"a\": 1].mapValues { x in x + 1 }", 1),
        ("_ = [\"a\": 1].filter { k, v in v > 0 }", 1),
        ("var i = 0\n    while i < 2 { i += 1 }", 1),
        ("for _ in 0..<8 { continue }", 1),
        ("for s in a { print(s) }", 1),
        ("for s in a.stream() { print(s) }", 1),
        ("_ = streams.merge([a, a])", 1),
    ] {
        let source = format!(
            r#"
import streams
func work() -> Int {{ 7 }}
func keep(_ x: String) -> String? {{ .some(x) }}
func main() {{
    par let child = work()
    let a = ["a", "b"]
    {operation}
    print(child)
}}
"#
        );
        for optimize in [false, true] {
            let (module, dump) = lower_with_opts(
                &source,
                LowerOptions {
                    optimize,
                    borrow: finch_mir::Borrow::Off,
                    debug_assertions: !optimize,
                    test_mode: false,
                    holds_changes: false,
                },
            );
            let main = &module.functions[module.entry_fn.unwrap().index()];
            let mut polls = 0;
            for block in &main.blocks {
                let TerminatorKind::Call { callee, cancel, .. } =
                    &block.terminator.as_ref().unwrap().kind
                else {
                    continue;
                };
                if callee.runtime_name() != Some(symbols::RT_POLL_CHECK) {
                    continue;
                }
                polls += 1;
                // A poll cannot bypass the outstanding child. Follow the cancellation
                // edge through any ARC cleanup blocks until it reaches the drain.
                let mut pending = vec![cancel.expect("poll must handle cancellation")];
                let mut visited = std::collections::HashSet::new();
                let mut drains = false;
                while let Some(id) = pending.pop() {
                    if !visited.insert(id) {
                        continue;
                    }
                    let term = &main.blocks[id.index()].terminator.as_ref().unwrap().kind;
                    if matches!(term, TerminatorKind::Call { callee, .. }
                        if callee.runtime_name() == Some(symbols::RT_SCOPE_DRAIN))
                    {
                        drains = true;
                        continue;
                    }
                    let next = term.successors();
                    assert!(
                        !next.is_empty(),
                        "exit before drain for {operation}:\n{dump}"
                    );
                    pending.extend(next);
                }
                assert!(drains, "missing drain for {operation}:\n{dump}");
            }
            assert_eq!(polls, expected_loops, "{operation}, optimize={optimize}");
        }
    }
}

#[test]
fn t31_array_dict_set_operations_and_par_map() {
    let src = r#"
func main() {
    var nums = [1, 2, 3]
    nums[0] = 10
    let more = nums.appending(4)
    let doubled = more.map { x in x * 2 }
    let has4 = doubled.contains(4)
    let hasBig = doubled.contains(where: { x in x > 10 })
    let mapped = nums.parMap(limit: 2) { x in x + 1 }
    var dict: [String: Int] = ["a": 1]
    dict["b"] = 2
    let dict2 = dict.removing("a")
    print(doubled.count + mapped.count + dict2.count)
    print(has4)
    print(hasBig)
}
"#;
    let (m, dump) = lower_ok(src);
    // Array subscript writes lower to `Place::index` assignment so `finch-codegen` passes
    // `&val_tmp` to `rt_array_set` and handles CoW write-back safely!
    let has_index_assign = m.functions.iter().any(|f| {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| {
                matches!(
                    &s.kind,
                    finch_mir::StatementKind::Assign { dest, .. }
                        if dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::Index(_)))
                )
            })
        })
    });
    assert!(
        has_index_assign,
        "expected Place::index assignment for `nums[0] = 10`:\n{dump}"
    );
    assert!(
        !dump.contains("runtime::rt_array_set("),
        "must not emit raw scalar call to rt_array_set:\n{dump}"
    );
    assert!(
        dump.contains("rt_array_push"),
        "expected rt_array_push:\n{dump}"
    );
    assert!(
        dump.contains("rt_dict_insert"),
        "expected rt_dict_insert:\n{dump}"
    );
    assert!(
        dump.contains("rt_dict_remove"),
        "expected rt_dict_remove:\n{dump}"
    );
    assert!(
        dump.contains("rt_array_par_map"),
        "parMap must lower to rt_array_par_map:\n{dump}"
    );
}

#[test]
fn cancelled_codec_calls_free_their_arena_before_propagating() {
    use finch_mir::{MirCallee, TerminatorKind};

    let source = r#"
import json
struct Point: Encode, Decode { let n: Int }
func main() {
    _ = json.encode(Point(n: 3))
    let value: Result<Point, JsonError> = json.decode("{}")
    _ = value
}
"#;
    for optimize in [false, true] {
        let (module, dump) = lower_with_opts(
            source,
            LowerOptions {
                optimize,
                ..LowerOptions::default()
            },
        );
        let main = &module.functions[module.entry_fn.unwrap().index()];
        let mut cleanups = Vec::new();
        for block in &main.blocks {
            let TerminatorKind::Call {
                callee: MirCallee::Direct(_),
                cancel,
                ..
            } = &block.terminator.as_ref().unwrap().kind
            else {
                continue;
            };
            // ARC may split the path into conditional releases. Follow all
            // branches, remembering which arena (if any) each path released.
            let mut pending = vec![(cancel.expect("codec cancellation edge"), None)];
            let mut seen = std::collections::BTreeSet::new();
            while let Some((next, mut cleanup)) = pending.pop() {
                if !seen.insert((next, cleanup)) {
                    continue;
                }
                let term = &main.blocks[next.index()].terminator.as_ref().unwrap().kind;
                match term {
                    TerminatorKind::Goto(_) | TerminatorKind::SwitchInt { .. } => {}
                    TerminatorKind::Call { callee, .. } => {
                        let name = callee.runtime_name().expect("cancellation cleanup");
                        assert!(cleanup.replace(name).is_none(), "double cleanup: {dump}");
                    }
                    TerminatorKind::PropagateCancel => {
                        cleanups.push(cleanup.expect("codec arena leaked on cancellation"));
                    }
                    term => panic!("unexpected cancellation edge {term:?}: {dump}"),
                }
                pending.extend(term.successors().into_iter().map(|bb| (bb, cleanup)));
            }
        }
        cleanups.sort_unstable();
        assert_eq!(
            cleanups,
            ["rt_codec_dec_free", "rt_codec_enc_free"],
            "{dump}"
        );
    }
}

#[test]
fn t32_mutex_with_locks_and_semaphore() {
    let src = r#"
import sync

func main() {
    let m1 = Mutex(10)
    let v = m1.read()
    let old = m1.update { x in x + 1 }
    let reply = m1.withLock { x in (x + 2, x) }
    let sem = Semaphore(2)
    let got = sem.withPermit { 7 }
    let attempt = sem.tryAcquire()
    match attempt {
        case .granted => sem.release()
        case .busy => print(0)
    }
    print(v + old + reply + got)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.opaques
            .iter()
            .any(|h| h.name == "Semaphore" && h.needs_arc),
        "{dump}"
    );
    assert!(
        dump.contains("rt_mutex_lock"),
        "expected rt_mutex_lock:\n{dump}"
    );
    assert!(
        dump.contains("rt_mutex_unlock"),
        "expected rt_mutex_unlock:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_acquire"),
        "expected rt_semaphore_acquire:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_try_acquire"),
        "expected rt_semaphore_try_acquire:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_release"),
        "expected rt_semaphore_release:\n{dump}"
    );
    assert!(
        dump.contains("ArmExitAction("),
        "mutex/semaphore must arm scoped exit action:\n{dump}"
    );
}

#[test]
fn t33_tasks_sleep_yield_and_with_timeout() {
    let src = r#"
import tasks
import time

enum WorkErr {
    case boom
}

func work() -> Result<Int, WorkErr> {
    tasks.sleep(time.Duration.milliseconds(5))
    return .ok(123)
}

func main() {
    let res = tasks.withTimeout(time.Duration.milliseconds(100)) {
        work()
    }
    match res {
        case .ok(let v) => print(v)
        case .err(_) => print(0)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_sleep_ms"),
        "expected rt_sleep_ms:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_with_timeout"),
        "expected rt_scope_with_timeout:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 12. Multi-Module Packages & External Rust FFI Calls
// ---------------------------------------------------------------------------

#[test]
fn t34_multi_module_package_lowering() {
    let input = PackageInput {
        package_name: "multi_app".to_string(),
        root_module_name: "app".to_string(),
        modules: vec![
            ModuleInput {
                name: "math".to_string(),
                package_name: None,
                files: vec![(
                    "math/ops.finch".to_string(),
                    r#"
pub struct Vec2 {
    pub let x: Int
    pub let y: Int
}

pub func dot(_ a: Vec2, _ b: Vec2) -> Int {
    a.x * b.x + a.y * b.y
}
"#
                    .to_string(),
                )],
            },
            ModuleInput {
                name: "app".to_string(),
                package_name: None,
                files: vec![(
                    "app/main.finch".to_string(),
                    r#"
import math

func main() {
    let a = math.Vec2(x: 2, y: 3)
    let b = math.Vec2(x: 4, y: 5)
    print(math.dot(a, b))
}
"#
                    .to_string(),
                )],
            },
        ],
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    };

    let sema = check_package(&input, SemaConfig::default());
    assert!(
        sema.is_ok(),
        "sema errors: {:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect("multi-module lowering must succeed")
        .into_module();
    verify_module(&module).expect("multi-module MIR must verify");
    let dump = format_module(&module);
    assert!(
        dump.contains("fn finch_main("),
        "expected finch_main:\n{dump}"
    );
    assert!(dump.contains("dot"), "expected imported math.dot:\n{dump}");
}

#[test]
fn t35_external_rust_ffi_call_with_buffer_pinning() {
    let input = PackageInput {
        package_name: "ffi_app".to_string(),
        root_module_name: "app".to_string(),
        modules: vec![ModuleInput {
            name: "app".to_string(),
            package_name: None,
            files: vec![(
                "app/main.finch".to_string(),
                r#"
import stats

func main() {
    let n = stats.hashLen("payload")
    print(n)
}
"#
                .to_string(),
            )],
        }],
        external_modules: vec![ExternalModuleSummary {
            package_name: "stats".to_string(),
            module_name: "stats".to_string(),
            origin: finch_sema::ExternalOrigin::Rust(Box::default()),
            types: Vec::new(),
            traits: Vec::new(),
            unselected_hints: Vec::new(),
            functions: vec![ExternalFuncSummary {
                name: "hashLen".to_string(),
                owner_type: None,
                is_static: false,
                params: vec![ExternalParamSummary {
                    external_label: None,
                    internal_name: "s".to_string(),
                    ty: Ty::String,
                    is_sending: false,
                    has_default: false,
                }],
                ret_ty: Ty::int(),
                ret_sending: false,
                c_symbol: Some("finch_ffi_stats_hash_len".to_string()),
                is_blocking: false,
                is_audited_exit_safe: true,
                callback_summaries: Vec::new(),
                ownership_summary: None,
                exit_summary: None,
            }],
        }],
        packed_modules: Vec::new(),
    };

    let sema = check_package(&input, SemaConfig::default());
    assert!(
        sema.is_ok(),
        "sema errors: {:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect("FFI lowering must succeed")
        .into_module();
    verify_module(&module).expect("FFI MIR must verify");
    let dump = format_module(&module);
    assert!(
        dump.contains("finch_ffi_stats_hash_len"),
        "expected foreign C symbol:\n{dump}"
    );
    assert!(
        dump.contains("rt_buffer_borrow_pin"),
        "expected buffer pin before FFI:\n{dump}"
    );
    assert!(
        dump.contains("rt_buffer_borrow_unpin"),
        "expected buffer unpin after FFI:\n{dump}"
    );
}

#[test]
fn t36_service_serve_and_call_with_handoff() {
    use finch_abi::symbols;
    use finch_mir::{BasicBlock, Operand, StatementKind, TerminatorKind, VerifyErrorKind};

    let src = r#"
import sync

class CounterState {
    var value: Int
}

let counter = Service<CounterState>()

func runService(_ scope: Scope) -> Result<Void, StartupError<Never>> {
    let seed = [10, 20]
    let make: () -> Result<CounterState, Never> = {
        .ok(CounterState(value: seed[0]))
    }
    scope.serve(counter, make)?
    precondition(make().isOk)
    let reply: Result<Int, ServiceError> = counter.call { state in
        state.value
    }
    match reply {
        case .ok(let v) => print(v)
        case .err(_) => print(-1)
    }
    return .ok(())
}

func main() {
    let _: Result<Void, StartupError<Never>> = withScope { scope in
        runService(scope)
    }
}
"#;
    let (mut m, dump) = lower_ok(src);
    assert!(
        m.opaques
            .iter()
            .any(|h| h.name.starts_with("Service") && h.needs_arc),
        "{dump}"
    );
    assert!(
        dump.contains("rt_module_service") && !dump.contains("rt_service_new"),
        "expected reuse of rt_module_service:\n{dump}"
    );

    fn call<'a>(m: &'a mut MirModule, name: &str) -> &'a mut BasicBlock {
        m.functions
            .iter_mut()
            .flat_map(|f| &mut f.blocks)
            .find(|block| {
                matches!(block.terminator.as_ref().map(|term| &term.kind),
                Some(TerminatorKind::Call { callee, .. }) if callee.runtime_name() == Some(name))
            })
            .expect("service call")
    }

    // Startup borrows the scope and client, then shares a reusable factory.
    // Requests transfer a fresh closure, whose environment must also be shared.
    for (symbol, index, mode) in [
        (symbols::RT_SERVICE_SERVE, 2, HandoffMode::ShareCopy),
        (symbols::RT_SERVICE_CALL, 1, HandoffMode::Transfer),
    ] {
        let block = call(&mut m, symbol);
        let TerminatorKind::Call {
            handoff: Some(meta),
            args,
            ..
        } = &block.terminator.as_ref().unwrap().kind
        else {
            panic!("missing handoff for {symbol}: {dump}");
        };
        assert_eq!(meta.args.len(), 1);
        assert_eq!((meta.args[0].arg_index, meta.args[0].mode), (index, mode));
        let payload = args[index].place().unwrap();
        assert!(
            matches!(block.statements.last().map(|s| &s.kind),
            Some(StatementKind::MakeShared(place)) if place == payload),
            "{dump}"
        );
    }

    for (indices, reason) in [
        (vec![], "missing handoff"),
        (vec![1], "not a payload"),
        (vec![2, 2], "duplicate handoff"),
    ] {
        let mut malformed = m.clone();
        let block = call(&mut malformed, symbols::RT_SERVICE_SERVE);
        let TerminatorKind::Call {
            handoff: Some(site),
            ..
        } = &mut block.terminator.as_mut().unwrap().kind
        else {
            panic!("missing startup handoff");
        };
        let template = site.args[0].clone();
        site.args = indices
            .into_iter()
            .map(|arg_index| finch_mir::HandoffArg {
                arg_index,
                ..template.clone()
            })
            .collect();
        let errors = verify_module(&malformed).expect_err("invalid startup metadata");
        assert!(
            errors.iter().any(|e| e.message.contains(reason)),
            "{errors:?}"
        );
    }

    // Handwritten MIR can omit metadata. Both forms must demand the same
    // barrier, and neither can quietly accept another argument.
    for inferred in [false, true] {
        let mut edited = m.clone();
        let block = call(&mut edited, symbols::RT_SERVICE_SERVE);
        let TerminatorKind::Call { args, handoff, .. } =
            &mut block.terminator.as_mut().unwrap().kind
        else {
            panic!("expected startup call");
        };
        if inferred {
            *handoff = None;
        }
        args.push(Operand::const_void());
        let errors = verify_module(&edited).expect_err("extra startup argument");
        assert!(
            errors.iter().any(|e| e.message.contains("argument count")),
            "{errors:?}"
        );
        let block = call(&mut edited, symbols::RT_SERVICE_SERVE);
        if let TerminatorKind::Call { args, .. } = &mut block.terminator.as_mut().unwrap().kind {
            args.pop();
        }
        block
            .statements
            .retain(|stmt| !matches!(stmt.kind, StatementKind::FlushSuspects));
        let errors =
            verify_module(&edited).expect_err("startup must flush before publishing the factory");
        assert!(
            errors
                .iter()
                .any(|e| e.kind == VerifyErrorKind::MissingFlushSuspects { arg_index: 2 }),
            "{errors:?}"
        );
    }
}

#[test]
fn t37_optional_chain_method_call_and_short_circuit_logic() {
    let src = r#"
struct Greeter {
    let prefix: String
}

impl Greeter {
    func greet(_ who: String) -> String {
        let greeting = self.prefix + who
        return greeting
    }
}

func sideEffect() -> String {
    print(99)
    return "world"
}

func main() {
    let g: Greeter? = nil
    let msg: String? = g?.greet(sideEffect())
    let ok = false && (1 == 1)
    let ok2 = true || (1 == 2)
    print(ok)
    print(ok2)
    if let s = msg {
        print(s)
    }
}
"#;
    use finch_mir::{BlockId, MirCallee, TerminatorKind};
    let (module, dump) = lower_ok(src);
    let main = &module.functions[module.entry_fn.unwrap().index()];
    let term = |bb: BlockId| &main.blocks[bb.index()].terminator.as_ref().unwrap().kind;
    let TerminatorKind::SwitchInt {
        targets, otherwise, ..
    } = term(BlockId::ENTRY)
    else {
        panic!("expected a presence check before either call:\n{dump}");
    };
    let calls_from = |start| {
        let mut pending = vec![start];
        let mut seen = std::collections::BTreeSet::new();
        let mut calls = Vec::new();
        while let Some(bb) = pending.pop() {
            if !seen.insert(bb) {
                continue;
            }
            if let TerminatorKind::Call {
                callee: MirCallee::Direct(id),
                ..
            } = term(bb)
            {
                calls.push(
                    module.functions[id.index()]
                        .symbol
                        .split('$')
                        .next()
                        .unwrap(),
                );
            }
            pending.extend(term(bb).successors());
        }
        calls
    };
    assert!(
        calls_from(*otherwise).is_empty(),
        "nil must skip both calls:\n{dump}"
    );
    assert_eq!(calls_from(targets[0].1), ["sideEffect", "greet"], "{dump}");
    assert!(
        dump.contains("logic"),
        "expected short-circuit &&/||:\n{dump}"
    );
}

#[test]
fn t38_par_let_captured_by_closure_forces_join_before_escape() {
    let src = r#"
func compute(_ x: Int) -> Int {
    x * 3
}

func makeReader(_ x: Int) -> () -> Int {
    par let val = compute(x)
    return {
        val
    }
}

func main() {
    let f = makeReader(14)
    print(f())
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected par let spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_task_join"),
        "expected forced par let join:\n{dump}"
    );
    assert!(
        dump.contains("AllocClosure"),
        "expected closure allocation:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected scope drain before return:\n{dump}"
    );
}

#[test]
fn t39_library_module_without_main_lowers_all_concrete_functions() {
    let src = r#"
pub func square(_ x: Int) -> Int {
    x * x
}

pub func cube(_ x: Int) -> Int {
    x * square(x)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.entry_fn.is_none(),
        "library without main has entry_fn=None"
    );
    assert!(dump.contains("square"), "expected square:\n{dump}");
    assert!(dump.contains("cube"), "expected cube:\n{dump}");
}

#[test]
fn t40_projected_class_array_index_assign_and_closure_abi_invariant() {
    let src = r#"
class Bucket {
    var items: [String]
}

func main() {
    let b = Bucket(items: ["a", "b"])
    b.items[0] = "updated"
    print(b.items[0])
}
"#;
    let (m, dump) = lower_ok(src);
    let has_class_index_assign = m.functions.iter().any(|f| {
        f.blocks.iter().any(|blk| {
            blk.statements.iter().any(|s| {
                matches!(
                    &s.kind,
                    finch_mir::StatementKind::Assign { dest, .. }
                        if dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::ClassField(_)))
                            && dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::Index(_)))
                )
            })
        })
    });
    assert!(
        has_class_index_assign,
        "expected ClassField + Index place assignment for `b.items[0] = \"updated\"`:\n{dump}"
    );
    assert!(
        !dump.contains("runtime::rt_array_set("),
        "projected array index write must not call raw rt_array_set:\n{dump}"
    );
}

#[test]
fn t41_private_declarations_are_lowered_by_id() {
    let (_, dump) = lower_ok(
        r#"
import math
import bignum
func rt_math_sqrt(_ x: Int) -> Int { x + 1 }
func __rt_math_unary(_ x: Int) -> Int { x * 2 }
func main() {
    print(rt_math_sqrt(__rt_math_unary(3)))
    print(math.sqrt(16.0))
    print(bignum.BigUInt.fromUInt64(255).toString())
}
"#,
    );
    assert!(dump.contains("runtime::rt_math_sqrt("), "{dump}");
    assert!(dump.contains("runtime::rt_bignum_format_radix("), "{dump}");
    assert!(dump.contains("__rt_math_unary"));
    assert!(!dump.contains("runtime::__rt_math_unary("));
    assert!(!dump.contains("runtime::rt_bignum_str_op("));
}

#[test]
fn while_true_exits_only_through_real_break_or_return() {
    let _ = lower_ok(
        r#"
func next<T>(_ value: T?) -> Result<T?, String> { .ok(value) }
func drain<T>(_ item: T?) -> Result<Int, String> {
    var pending = item
    var count = 0
    while true {
        guard let value = next(pending)? else { return .ok(count) }
        let _ = value
        count += 1
        pending = nil
    }
}
func main() {
    let one: String? = .some("entry")
    precondition(drain(one) == .ok(1))
    var n = 0
    while true {
        n += 1
        if n == 3 { break }
    }
    precondition(n == 3)
}
"#,
    );
}

#[test]
fn non_callable_builtin_cannot_silently_produce_a_default_value() {
    let mut sema = check_source("broken.finch", "func main() { let answer = Int(42) }");
    assert!(sema.is_ok());
    let module = sema
        .package
        .modules
        .get_mut(&sema.package.root_module)
        .unwrap();
    let stmt = &mut module.functions[0].body.as_mut().unwrap().stmts[0];
    let finch_sema::HirStmtKind::Let {
        init: Some(init), ..
    } = &mut stmt.kind
    else {
        panic!("missing binding")
    };
    let finch_sema::HirExprKind::Call { target, .. } = &mut init.kind else {
        panic!("missing call")
    };
    assert_eq!(
        *target,
        finch_sema::CallTarget::NumericConversion(finch_sema::NumericConversion::Checked)
    );
    *target = finch_sema::CallTarget::direct(finch_sema::WellKnown::Send.def_id(), vec![]);
    let bag = lower_typed_package(&sema.package, &LowerOptions::default()).unwrap_err();
    assert!(
        bag.diagnostics().iter().any(|diag| {
            diag.code.is_some_and(|c| c.as_str() == "E9001")
                && diag.message.contains("no intrinsic lowering")
                && !diag.labels.is_empty()
        }),
        "{bag:?}"
    );
}

#[test]
fn prelude_cases_and_payloads_come_from_the_checked_declarations() {
    use finch_mir::MirType;
    use finch_sema::WellKnown;

    let source = r#"
import sync
import tasks
func main() {
    let gate = Semaphore(1)
    let permit = gate.tryAcquire()
    let deadline: TimeoutError<String> = .operation("load")
    let stopped: CancellationError<Int> = .operation(17)
    let field: Field<String> = .present("body")
    let order: Ordering = .equal
    precondition(permit == .granted && deadline != .expired && stopped != .cancelled)
    precondition(field != .missing && order != .less)
}
"#;
    let (module, _) = lower_ok(source);
    let mut sema = check_source("test.finch", source);
    let declarations = &mut sema.package.prelude_enums;
    assert!(declarations.windows(2).all(|w| w[0].def_id < w[1].def_id));
    for (def, payload) in [
        (WellKnown::TimeoutError, Some(MirType::String)),
        (WellKnown::CancellationError, Some(MirType::i64())),
        (WellKnown::Field, Some(MirType::String)),
        (WellKnown::Ordering, None),
        (WellKnown::PermitAttempt, None),
    ] {
        let decl = declarations
            .iter()
            .find(|e| e.def_id == def.def_id())
            .unwrap();
        let layout = module
            .enums
            .iter()
            .find(|e| e.name.split('<').next() == Some(&decl.name))
            .unwrap_or_else(|| panic!("missing {} in {:?}", decl.name, module.enums));
        assert_eq!(decl.cases.len(), layout.variants.len());
        for (case, variant) in decl.cases.iter().zip(&layout.variants) {
            assert_eq!(
                (&case.name, case.tag, case.payload.len()),
                (&variant.name, variant.tag, variant.fields.len())
            );
            if !case.payload.is_empty() {
                assert_eq!(variant.fields, payload.as_slice());
            }
        }
    }
    let permit = declarations
        .iter_mut()
        .find(|e| e.def_id == WellKnown::PermitAttempt.def_id())
        .unwrap();
    permit
        .cases
        .iter_mut()
        .find(|c| c.name == "granted")
        .unwrap()
        .name = "unrecognized".to_owned();
    let Err(bag) = lower_typed_package(&sema.package, &LowerOptions::default()) else {
        panic!("missing tag should prevent code generation");
    };
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.message.contains("missing required case")
                && d.message.contains("granted")
                && !d.labels.is_empty()),
        "{:?}",
        bag.diagnostics()
    );
}

#[test]
fn field_and_captured_appends_guard_the_saved_array() {
    let (_, dump) = lower_ok(
        r#"
class Bag { var items: [Int] }
func main() {
    let bag = Bag(items: [])
    bag.items = bag.items.appending(1)
    var rows: [Int] = []
    let add = { (n: Int) -> Void in rows = rows.appending(n) }
    add(2)
    var local = rows
    local = local.appending(3)
    precondition(local.count + rows.count + bag.items.count == 4)
}
"#,
    );
    assert_eq!(dump.matches("SameBuffer(").count(), 2, "{dump}");
}

/// A saved value is compared with every place that can still hold it. A last
/// use of a plain local needs no comparison and no second claim.
#[test]
fn each_place_gives_up_its_value_once() {
    let program = |body: &str| {
        format!(
            "struct Part {{ let n: Int\n    let v: [Int] }}\n\
             class Bag {{ var part: Part\n    var rows: [[Int]]\n    var byId: [Int: [Int]]\n    var text: String }}\n\
             func edit(_ bag: Bag, _ v: [Int]) -> [Int] {{\n    {body}\n}}\n\
             func main() {{ let bag = Bag(part: Part(n: 0, v: []), rows: [[]], byId: [:], text: \"\")\n    \
             print(edit(bag, [1]).count) }}\n"
        )
    };
    let edit = |body: &str| {
        let (_, dump) = lower_ok(&program(body));
        let start = dump.find("fn edit").expect("edit");
        let end = dump[start..].find("\n  }").expect("end of edit");
        dump[start..start + end].to_owned()
    };
    for (body, guards) in [
        // `copy` also reads the other fields through a snapshot.
        (
            "bag.part = bag.part.copy(v: bag.part.v.appending(1))\n    return v",
            2,
        ),
        (
            "bag.part = Part(n: 1, v: bag.part.v.appending(1))\n    return v",
            1,
        ),
        ("bag.rows[0] = bag.rows[0].appending(1)\n    return v", 1),
        (
            "bag.byId[1] = (bag.byId[1] ?? []).appending(1)\n    return v",
            1,
        ),
        ("bag.text += \"x\"\n    return v", 1),
        ("bag.text = f\"{bag.text}x\"\n    return v", 1),
    ] {
        let dump = edit(body);
        assert_eq!(
            dump.matches("SameBuffer(").count(),
            guards,
            "{body}:\n{dump}"
        );
    }
    for body in [
        "return v.removing(at: v.count - 1)",
        "v.inserting(4, at: v.count)",
        "return v.replacing(at: v.count - 1, with: 3)",
        "var own = v\n    own = own.appending(1)\n    return own",
    ] {
        let dump = edit(body);
        assert_eq!(dump.matches("SameBuffer(").count(), 0, "{body}:\n{dump}");
        assert!(!dump.contains("RcInc("), "{body}:\n{dump}");
    }
}

/// Each level of these helpers calls the next one eight times. Expanding every
/// call would make the deep edit 64 times as large as the one with one level.
#[test]
fn nested_helper_calls_do_not_multiply_the_code_of_the_caller() {
    let fields = |field: &dyn Fn(usize) -> String| (0..8).map(field).collect::<Vec<_>>();
    let mut source = String::new();
    for (level, part) in ["[Int]", "S0", "S1", "S2"].into_iter().enumerate() {
        let declared = fields(&|at| format!("let f{at}: {part}")).join("\n    ");
        let update = |at| match level {
            0 => format!("f{at}: s.f{at}.appending(x)"),
            _ => format!("f{at}: add{}(s.f{at}, x)", level - 1),
        };
        source += &format!(
            "struct S{level} {{ {declared} }}\n\
             func add{level}(_ s: S{level}, _ x: Int) -> S{level} {{ S{level}({}) }}\n\
             class C{level} {{ var s: S{level} }}\n\
             func edit{level}(_ c: C{level}) {{ c.s = add{level}(c.s, 1) }}\n",
            fields(&update).join(", ")
        );
    }
    source += "func run(_ one: C1, _ deep: C3) {\n    edit1(one)\n    edit3(deep)\n}\n";
    source += "func main() { let start = run }\n";
    let (module, _) = lower_ok(&source);
    let size = |name: &str| {
        let function = module
            .functions
            .iter()
            .find(|function| function.symbol.contains(name))
            .unwrap_or_else(|| panic!("missing {name}"));
        let blocks = function.blocks.iter();
        blocks.map(|block| block.statements.len()).sum::<usize>()
    };
    let (one, deep) = (size("edit1"), size("edit3"));
    assert!(one > 100, "eight calls are expanded: {one}");
    assert!(deep < 16 * one, "too many calls: {one} and {deep}");
}

#[test]
fn reads_through_a_field_take_no_claims_on_the_values_around_it() {
    let src = r#"
class Shelf { let books: [Int] }
struct Room {
    let shelf: Shelf
    let label: String
}

func first(_ room: Room, _ at: Int) -> Int {
    room.shelf.books[at] + room.shelf.books.count + room.shelf.books[0]
}

func main() {
    print(first(Room(shelf: Shelf(books: [4, 5]), label: "a"), 1))
}
"#;
    let (_, dump) = lower_ok(src);
    let body = dump.split("fn first").nth(1).expect("lowered function");
    let body = body.split("\n  }").next().expect("function body");
    assert!(!body.contains("RcInc("), "{dump}");
}

/// Every search, insertion and growth of a table hashes keys. If no code of the
/// program takes part, that needs no `Hasher`, no count and no call.
#[test]
fn generated_keys_are_hashed_and_compared_without_an_object() {
    let src = r#"
struct Place: Equatable, Hashable { let table: String  let row: Int }
enum Mark: Equatable, Hashable { case none  case at(Int, String) }
func main() {
    print(Set<Place>().inserting(Place(table: "birds", row: 1)).count)
    print(Set<Mark>().inserting(.at(1, "wren")).inserting(.none).count)
}
"#;
    let (m, dump) = lower_ok(src);
    let callbacks: Vec<_> = m
        .functions
        .iter()
        .filter(|f| f.symbol.starts_with("__finch_key_"))
        .collect();
    assert_eq!(callbacks.len(), 4, "{dump}");
    for callback in callbacks {
        let name = &callback.symbol;
        for stmt in callback.blocks.iter().flat_map(|block| &block.statements) {
            let allowed = matches!(
                stmt.kind,
                StatementKind::Assign { .. }
                    | StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
            );
            assert!(allowed, "{name}: {:?}", stmt.kind);
            if let StatementKind::Assign { value, .. } = &stmt.kind {
                assert!(
                    !matches!(value, finch_mir::Rvalue::AllocClass { .. }),
                    "{name}"
                );
            }
        }
        let direct = callback.blocks.iter().any(|block| {
            matches!(
                block.terminator.as_ref().map(|end| &end.kind),
                Some(TerminatorKind::Call {
                    callee: MirCallee::Direct(_),
                    ..
                })
            )
        });
        assert!(!direct, "{name}: {dump}");
    }
}

/// A callback has no source of its own. If the runtime has to stop the program
/// in one, the message names the `==` or `hash` that the callback called.
#[test]
fn key_callbacks_hold_outer_cancellation_and_name_the_user_method() {
    let src = r#"
struct Key { let n: Int }
impl Equatable for Key {
    func equals(_ other: Key) -> Bool { self.n == other.n }
}
impl Hashable for Key {
    func hash(into hasher: Hasher) { hasher.combine(self.n) }
}
func main() {
    print(Set<Key>().inserting(Key(n: 1)).count)
}
"#;
    let (m, _) = lower_ok(src);
    for (name, method) in [("equals", "func equals"), ("hash", "func hash")] {
        let prefix = format!("__finch_key_{name}_");
        let callback = m
            .functions
            .iter()
            .find(|f| f.symbol.starts_with(&prefix))
            .expect("key callback");
        let marks: Vec<_> = callback
            .blocks
            .iter()
            .flat_map(|block| &block.statements)
            .filter_map(|s| match s.kind {
                StatementKind::SetKeyCallback(begins) => Some(begins),
                _ => None,
            })
            .collect();
        assert_eq!(marks, [true, false], "{name}");
        let called = callback
            .blocks
            .iter()
            .filter_map(|block| block.terminator.as_ref())
            .find(|end| {
                matches!(
                    end.kind,
                    TerminatorKind::Call {
                        callee: MirCallee::Direct(_),
                        ..
                    }
                )
            })
            .expect("a call of the user's method");
        let declared = src.find(method).expect("declaration") as u32;
        let line = src[declared as usize..].find('\n').expect("one line") as u32;
        let start = called.span.start.0;
        assert!(
            (declared..declared + line).contains(&start) && callback.span == called.span,
            "{name}: {:?}",
            called.span
        );
    }
}

#[test]
fn self_referential_func_ref_and_closure_capture_lower_and_verify() {
    let src = r#"
func apply(_ f: (Int) -> Int, _ n: Int) -> Int {
    f(n)
}

func count(_ n: Int) -> Int {
    if n <= 0 {
        return 0
    }
    let direct = count
    let nested = { (x: Int) -> Int in
        let again = count
        again(x)
    }
    apply(direct, n - 1) + nested(n - 1)
}

func main() {
    print(count(2))
}
"#;
    let (m, dump) = lower_ok(src);
    let wrapper = m
        .functions
        .iter()
        .find(|f| f.symbol.ends_with("$fnref_wrap"))
        .expect("fnref wrapper");
    assert_eq!(wrapper.params.len(), 2, "expected (_env, n):\n{dump}");
    assert!(!wrapper.symbol.is_empty());
}

#[test]
fn known_capacity_collections_preallocate_with_runtime_new() {
    let src = r#"
func build(_ xs: [Int]) -> (Int, Int, Int, Int, Int) {
    let d = ["a": 1, "b": 2]
    let m = xs.map { (x: Int) -> Int in x + 1 }
    let e = xs.enumerated()
    let r = xs.reversed()
    let s = Set.from(xs)
    (d.count, m.count, e.count, r.count, s.count)
}

func main() {
    print(build([1, 2, 3]).0)
}
"#;
    let (_, dump) = lower_ok(src);
    let build = dump
        .split("fn build")
        .nth(1)
        .expect("build function")
        .split("\nfn ")
        .next()
        .expect("build body");
    assert!(
        build.contains("runtime::rt_dict_new("),
        "DictLit must pre-allocate with rt_dict_new:\n{build}"
    );
    assert!(
        build.matches("runtime::rt_array_new(").count() >= 3,
        "map, enumerated, and reversed must pre-allocate with rt_array_new:\n{build}"
    );
    assert!(
        build.contains("runtime::rt_set_new("),
        "Set.from must pre-allocate with rt_set_new:\n{build}"
    );
}

#[test]
fn pure_scalar_loops_batch_poll_checks_and_comparator_sort_does_not() {
    let src = r#"
func rev_and_enum(_ xs: [Int]) -> Int {
    let r = xs.reversed()
    let e = xs.enumerated()
    r.count + e.count
}

func sort_scalar(_ xs: [Int]) -> [Int] {
    xs.sorted()
}

func sort_custom(_ xs: [Int]) -> [Int] {
    xs.sorted(by: { (a: Int, b: Int) -> Bool in a < b })
}

func main() {
    let xs = [3, 1, 2]
    print(rev_and_enum(xs) + sort_scalar(xs).count + sort_custom(xs).count)
}
"#;
    let (_, dump) = lower_ok(src);
    let section = |name: &str| {
        dump.split(&format!("fn {name}"))
            .nth(1)
            .expect(name)
            .split("\nfn ")
            .next()
            .expect(name)
    };
    let rev_enum = section("rev_and_enum");
    assert!(
        rev_enum.matches(" & const 63_i64").count() >= 2,
        "reversed and enumerated must batch poll checks with `& const 63_i64`:\n{rev_enum}"
    );
    let scalar_sort = section("sort_scalar");
    assert!(
        scalar_sort.contains(" & const 63_i64"),
        "scalar merge_pass must batch poll checks:\n{scalar_sort}"
    );
    let custom_sort = section("sort_custom");
    assert!(
        !custom_sort.contains(" & const 63_i64"),
        "comparator merge_pass must keep per-iteration poll checks:\n{custom_sort}"
    );
}

/// The first separator becomes a static buffer and the later ones share a
/// local. That local starts after the first separator, which may not read it.
#[test]
fn debug_collection_joins_pieces_and_a_loop_makes_no_literal() {
    let src = r#"
let PREFIX = "item="

func render_loop(_ n: Int) -> Int {
    var total = 0
    for i in 0..<n {
        total += f"{PREFIX}{i}".utf8.count
    }
    return total
}

func show_dict(_ m: [String: Int]) -> String {
    f"{m!r}"
}

func main() {
    print(render_loop(4))
    print(show_dict(["a": 1]))
}
"#;
    let (_, dump) = lower_ok(src);
    let section = |name: &str| {
        dump.split(&format!("fn {name}"))
            .nth(1)
            .expect(name)
            .split("\nfn ")
            .next()
            .expect(name)
    };
    let render = section("render_loop");
    assert_eq!(
        render.matches("const \"item=\"").count(),
        1,
        "a module constant is read where it is used:\n{render}"
    );
    assert!(
        !render.contains("MakeShared"),
        "local-only module-let string must not emit eager MakeShared:\n{render}"
    );
    assert!(
        !render.contains("rt_string_from_utf8"),
        "a literal is not made in the loop:\n{render}"
    );

    let show = section("show_dict");
    assert!(
        show.contains("rt_array_join_strings"),
        "debug_collection must join rendered pieces with rt_array_join_strings:\n{show}"
    );
    assert!(
        show.contains("const \"[]\""),
        "debug_collection must fast-path empty collections to \"[]\":\n{show}"
    );
}

/// `Cell<Link>` is in a cycle only once its argument is known. Lowering
/// releases the receiver before that, so the release is chosen later.
#[test]
fn a_snapshot_release_takes_its_cycle_flag_from_the_finished_layout() {
    let (module, dump) = lower_ok(
        r#"
class Cell<T> {
    var value: T? = nil
    let number: Int = 1
}
class Link { let cell: Cell<Link> }
class Plain { let number: Int = 2 }
func make() -> Cell<Link> { Cell<Link>() }
func read() -> Int { make().number }
func plain() -> Int { Plain().number }
func main() { _ = read() + plain() }
"#,
    );
    let cell = module.classes.iter().find(|c| c.name == "Cell<Link>");
    assert!(cell.is_some_and(|c| c.can_cycle), "{dump}");
    let releases = |name: &str| {
        let (_, body) = dump.split_once(&format!("fn {name}$")).expect("function");
        let (body, _) = body.split_once("\n  fn ").unwrap_or((body, ""));
        let lines = body.lines().filter(|line| line.contains("RcDec("));
        lines.map(|line| line.trim().to_owned()).collect::<Vec<_>>()
    };
    let (cyclic, acyclic) = (releases("read"), releases("plain"));
    assert!(!cyclic.is_empty() && !acyclic.is_empty(), "{dump}");
    assert!(
        cyclic.iter().all(|r| r.ends_with("cyclic=true);")),
        "{dump}"
    );
    assert!(
        acyclic.iter().all(|r| r.ends_with("cyclic=false);")),
        "{dump}"
    );
}

/// Sema counts every type argument of a field as an edge, so it puts `A` and
/// `B` in a cycle through `Tag`, which stores neither. The finished layouts
/// have no cycle. A snapshot release once took sema's early answer here and
/// called the cycle collector's release; it now agrees with every other
/// release of an `A`.
#[test]
fn a_snapshot_release_ignores_a_cycle_through_an_argument_that_is_not_stored() {
    let (module, dump) = lower_ok(
        r#"
struct Tag<T> { let id: Int }
class A { let tag: Tag<B>; let number: Int = 1 }
class B { let tag: Tag<A> }
func make() -> A { A(tag: Tag<B>(id: 1)) }
func read() -> Int { make().number }
func main() { _ = read() }
"#,
    );
    let a = module.classes.iter().find(|c| c.name == "A");
    assert!(
        a.is_some_and(|c| !c.can_cycle && !c.reaches_cycle),
        "{dump}"
    );
    let read = function_text(&dump, "read$");
    assert_eq!(read.matches("RcDec(").count(), 1, "{dump}");
    assert!(read.contains("RcDec(_2, cyclic=false);"), "{dump}");
}

/// OPEN GAP, pinned as it is today. `retire_aliases` asks whether a retired
/// binding reaches a cycle while it lowers the move, which is before
/// `cycles::specialize` has set the flags of `Cell<Link>`. The answer is
/// "no", so lowering adds no `FlushSuspects` after the release of `other`,
/// although that release is the collector's (`cyclic=true`, set later by ARC
/// elaboration). `Node` is in a cycle without substitution and gets the drain.
///
/// A handoff to another task is covered all the same: the handoff pass runs
/// with the final flags and drains before the spawn. What is missing is only
/// the drain that lowering itself adds at a move that stays on this task or
/// goes into a closure. When this is fixed, the two `Cell<Link>` assertions
/// below turn into the ones for `Node`.
#[test]
fn a_move_with_a_second_owner_drains_suspects_only_for_an_early_cycle() {
    let program = |ty: &str, rest: &str| {
        let source = format!(
            r#"
class Cell<T> {{
    var value: T? = nil
    let number: Int = 1
}}
class Link {{ let cell: Cell<Link> }}
class Node {{
    var next: Node? = nil
    let number: Int = 1
}}
func take(_ value: {ty}) -> Int {{ value.number }}
func main() {{
    let first = {ty}()
    var other = {ty}()
    other = first
    {rest}
}}
"#
        );
        let (_, dump) = lower_ok(&source);
        function_text(&dump, "finch_main()").to_owned()
    };
    // The second binding owns a claim, and the move releases it.
    let retired = |main: &str| {
        let other = main.lines().find(|line| line.ends_with("; // other"));
        let slot = other.and_then(|line| line.trim().strip_prefix("var ")?.split(':').next());
        let slot = slot.expect(main);
        format!("RcDec({slot}, cyclic=true);\n      StorageDead({slot});")
    };

    for rest in [
        "print(take(move first))",
        "let open = { take(move first) }\n    print(open())",
    ] {
        let early = program("Node", rest);
        let (_, after) = early.split_once(&retired(&early)).expect(&early);
        assert!(after.trim_start().starts_with("FlushSuspects;"), "{early}");

        let late = program("Cell<Link>", rest);
        assert!(late.contains(&retired(&late)), "{late}");
        assert!(
            !late.contains("FlushSuspects"),
            "the gap is closed:\n{late}"
        );
    }

    for ty in ["Node", "Cell<Link>"] {
        let sent = program(ty, "par let number = take(move first)\n    print(number)");
        let (_, after) = sent.split_once(&retired(&sent)).expect(&sent);
        let (before_spawn, _) = after.split_once("rt_scope_spawn").expect(&sent);
        assert!(before_spawn.contains("FlushSuspects;"), "{sent}");
    }
}

fn function_text<'a>(dump: &'a str, name: &str) -> &'a str {
    let (_, body) = dump.split_once(&format!("fn {name}")).expect("function");
    body.split_once("\n  fn ").map_or(body, |(body, _)| body)
}

/// Sema says which reads are properties that the compiler supplies. A field
/// that only has the name of one is read from where it is stored.
#[test]
fn a_field_named_like_a_builtin_property_is_read_as_a_field() {
    let (_, dump) = lower_ok(
        r#"
struct Tally {
    var count: Int
    var isEmpty: Bool
    var first: Int?
    var last: Int?
    var isSome: Bool
    var isNone: Bool
    var isOk: Bool
    var isErr: Bool
}

func fields(_ tally: Tally) -> Int {
    var sum = tally.count + (tally.first ?? 0) + (tally.last ?? 0)
    if tally.isEmpty || tally.isSome || tally.isNone || tally.isOk || tally.isErr {
        sum = sum + 1
    }
    return sum
}

func builtins(_ items: [Int], _ name: String?) -> Int {
    var sum = items.count + (items.first ?? 0) + (items.last ?? 0)
    if items.isEmpty || name.isSome {
        sum = sum + 1
    }
    return sum
}

func main() {
    let tally = Tally(
        count: 1, isEmpty: false, first: nil, last: .some(2),
        isSome: true, isNone: false, isOk: false, isErr: false
    )
    print(fields(tally) + builtins([3], nil))
}
"#,
    );
    let section = |name: &str| {
        let (_, rest) = dump.split_once(&format!("fn {name}$")).expect(name);
        rest.split("\n  fn ").next().expect(name)
    };
    let fields = section("fields");
    for index in 0..8 {
        assert!(
            fields.contains(&format!("Copy(_1.{index})"))
                || fields.contains(&format!("Discriminant(_1.{index})")),
            "field {index} is read in place:\n{fields}"
        );
    }
    for native in ["rt_array_len", "rt_string", "arr_item"] {
        assert!(!fields.contains(native), "{native} in:\n{fields}");
    }
    let builtins = section("builtins");
    assert_eq!(builtins.matches("// arr_item").count(), 2, "{builtins}");
    assert!(builtins.contains("rt_array_len(Copy(_1))"), "{builtins}");
    assert!(builtins.contains("Discriminant(_2)"), "{builtins}");
}

/// Every method that the compiler writes for a trait of the prelude, as
/// `trait.method(parameters) -> result`, in the order of the text.
fn synthesized_signatures(module: &MirModule) -> String {
    use finch_mir::pretty::format_type;
    let mut lines: Vec<String> = module
        .functions
        .iter()
        .filter(|f| f.symbol.starts_with("synth$"))
        .map(|f| {
            let name = f
                .symbol
                .rsplit_once('$')
                .map_or(&*f.symbol, |(name, _)| name);
            let params: Vec<String> = f
                .params
                .iter()
                .map(|p| {
                    let local = &f.locals[p.index()];
                    let name = local.name.as_deref().unwrap_or("_");
                    format!("{name}: {}", format_type(module, &local.ty))
                })
                .collect();
            let result = format_type(module, &f.return_ty);
            format!("{name}({}) -> {result}", params.join(", "))
        })
        .collect();
    lines.sort();
    lines.dedup();
    lines.join("\n")
}

const SYNTHESIZED_PROGRAM: &str = r#"
import json
import codec

struct Config: Encode, Decode, Equatable, Hashable, Debug {
    let host: String
    let port: Int
    let ratio: Float64
    let on: Bool
    let tags: [String]
    let note: String?
}

enum Status: Equatable, Debug, Encode, Decode {
    case ready
    case code(Int)
}

struct Name {
    let text: String
}

impl Display for Name {
    func description() -> String { self.text }
}

func show(_ value: any Display) -> String { value.description() }
func inspect(_ value: any Debug) -> String { value.debugDescription() }
func mix(_ value: any Hashable) {}

struct Point {
    let x: Int
}

impl Decode for Point {
    static func decode<D: Decoder>(from decoder: D) -> Result<Point, DecodeError> {
        let record = decoder.record("Point")?
        print(record.keys().count)
        let found: Result<Int, DecodeError> = record.required("x")
        let x = found?
        return .ok(Point(x: x))
    }
}

class Count {
    var seen: Int
}

impl FieldVisitor for Count {
    func field<T: Decode>(_ name: String, hasDefault: Bool) {
        self.seen = self.seen + 1
    }
}

func main() {
    let cfg = Config(host: "localhost", port: 8080, ratio: 0.5, on: true, tags: ["a"], note: nil)
    print(cfg == cfg)
    print(inspect(cfg))
    print(show(Name(text: "n")))
    print(show(7))
    print(inspect(Status.code(1)))
    print(Status.ready == Status.code(2))
    let counts: [Config: Int] = [cfg: 1]
    print(counts.count)
    let _ = json.encode(cfg)
    let _ = codec.encodeWithJsonWriter(cfg)
    let _ = json.encode(Status.ready)
    let back: Result<Config, JsonError> = json.decode("{}")
    let other: Result<Status, JsonError> = json.decode("{}")
    let loose: Result<Config, JsonError> = json.decode("{}", ignoringUnknownKeys: true)
    let point: Result<Point, JsonError> = json.decode("{}")
    let _ = point
    let count = Count(seen: 0)
    print(Config.visitFields(count))
    print(Point.visitFields(count))
    mix(cfg)
    mix("text")
    let _ = back
    let _ = other
    let _ = loose
}
"#;

/// The slots of the tables of `any Display`, `any Debug` and `any Hashable`.
fn prelude_witness_slots(module: &MirModule) -> String {
    use finch_mir::pretty::format_type;
    use finch_sema::WellKnown::{Debug, Display, Hashable};
    let mut lines = Vec::new();
    for (name, bound) in [
        ("Display", Display),
        ("Debug", Debug),
        ("Hashable", Hashable),
    ] {
        let id = finch_mir::TraitId::new(bound.def_id().raw());
        for slot in module.witness_signatures.get(&id).into_iter().flatten() {
            let params: Vec<_> = slot
                .params
                .iter()
                .map(|ty| format_type(module, ty))
                .collect();
            let result = format_type(module, &slot.ret);
            lines.push(format!("{name}({}) -> {result}", params.join(", ")));
        }
    }
    lines.join("\n")
}

#[test]
fn synthesized_methods_take_the_signatures_that_the_prelude_declares() {
    let (module, _) = lower_ok(SYNTHESIZED_PROGRAM);
    assert_eq!(
        synthesized_signatures(&module),
        SYNTHESIZED_SIGNATURES.trim()
    );
    // `Decoder.record` returns its associated `Record`, which is
    // `RecordDecoder` for the decoder of the runtime.
    assert!(SYNTHESIZED_SIGNATURES.contains(
        "synth$Decoder$Decoder$record(self: Decoder, name: String) -> Result<RecordDecoder, DecodeError>"
    ));
    // Only these three traits of the prelude have a table, with one slot each.
    assert_eq!(
        prelude_witness_slots(&module),
        "Display() -> String\nDebug() -> String\nHashable(Hasher) -> Void"
    );
    assert_eq!(module.witness_signatures.len(), 3);
}

const SYNTHESIZED_SIGNATURES: &str = r"
synth$Bool$Decode$decode(decoder: Decoder) -> Result<Bool, DecodeError>
synth$Bool$Encode$encode(self: Bool, encoder: Encoder) -> Result<Void, EncodeError>
synth$Bool$Encode$encode(self: Bool, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$Config$Debug$debugDescription(self: Config) -> String
synth$Config$Decode$decode(decoder: Decoder) -> Result<Config, DecodeError>
synth$Config$Decode$visitFields(visitor: Count) -> Bool
synth$Config$Encode$encode(self: Config, encoder: Encoder) -> Result<Void, EncodeError>
synth$Config$Encode$encode(self: Config, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$Config$Equatable$equals(self: Config, other: Config) -> Bool
synth$Config$Hashable$hash(self: Config, hasher: Hasher) -> Void
synth$Decoder$Decoder$boolean(self: Decoder) -> Result<Bool, DecodeError>
synth$Decoder$Decoder$float(self: Decoder) -> Result<Float64, DecodeError>
synth$Decoder$Decoder$integer(self: Decoder) -> Result<Int, DecodeError>
synth$Decoder$Decoder$optional(self: Decoder) -> Result<String?, DecodeError>
synth$Decoder$Decoder$record(self: Decoder, name: String) -> Result<RecordDecoder, DecodeError>
synth$Decoder$Decoder$string(self: Decoder) -> Result<String, DecodeError>
synth$Encoder$Encoder$beginRecord(self: Encoder, name: String) -> Result<Void, EncodeError>
synth$Encoder$Encoder$boolean(self: Encoder, value: Bool) -> Result<Void, EncodeError>
synth$Encoder$Encoder$endRecord(self: Encoder) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: Bool) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: Float64) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: Int) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: Optional<String>) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: Status$code) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: String) -> Result<Void, EncodeError>
synth$Encoder$Encoder$field(self: Encoder, name: String, value: [String]) -> Result<Void, EncodeError>
synth$Encoder$Encoder$float(self: Encoder, value: Float64) -> Result<Void, EncodeError>
synth$Encoder$Encoder$integer(self: Encoder, value: Int) -> Result<Void, EncodeError>
synth$Encoder$Encoder$null(self: Encoder) -> Result<Void, EncodeError>
synth$Encoder$Encoder$string(self: Encoder, value: String) -> Result<Void, EncodeError>
synth$Float64$Decode$decode(decoder: Decoder) -> Result<Float64, DecodeError>
synth$Float64$Encode$encode(self: Float64, encoder: Encoder) -> Result<Void, EncodeError>
synth$Float64$Encode$encode(self: Float64, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$Int$Decode$decode(decoder: Decoder) -> Result<Int, DecodeError>
synth$Int$Display$description(self: Int) -> String
synth$Int$Encode$encode(self: Int, encoder: Encoder) -> Result<Void, EncodeError>
synth$Int$Encode$encode(self: Int, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$Point$Decode$visitFields(visitor: Count) -> Bool
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<Bool>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<Float64>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<Int>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<Status$code>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<String>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<String?>, DecodeError>
synth$RecordDecoder$RecordDecoder$field(self: RecordDecoder, name: String) -> Result<Field<[String]>, DecodeError>
synth$RecordDecoder$RecordDecoder$keys(self: RecordDecoder) -> [String]
synth$RecordDecoder$RecordDecoder$required(self: RecordDecoder, name: String) -> Result<Int, DecodeError>
synth$Status$Debug$debugDescription(self: Status) -> String
synth$Status$Decode$decode(decoder: Decoder) -> Result<Status, DecodeError>
synth$Status$Encode$encode(self: Status, encoder: Encoder) -> Result<Void, EncodeError>
synth$Status$Equatable$equals(self: Status, other: Status) -> Bool
synth$Status_code$Decode$decode(decoder: Decoder) -> Result<Status$code, DecodeError>
synth$Status_code$Encode$encode(self: Status$code, encoder: Encoder) -> Result<Void, EncodeError>
synth$String$Decode$decode(decoder: Decoder) -> Result<String, DecodeError>
synth$String$Encode$encode(self: String, encoder: Encoder) -> Result<Void, EncodeError>
synth$String$Encode$encode(self: String, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$String$Hashable$hash(self: String, hasher: Hasher) -> Void
synth$String_$Decode$decode(decoder: Decoder) -> Result<String?, DecodeError>
synth$String_$Encode$encode(self: Optional<String>, encoder: Encoder) -> Result<Void, EncodeError>
synth$String_$Encode$encode(self: Optional<String>, encoder: JsonFormatWriter) -> Result<Void, EncodeError>
synth$_String_$Decode$decode(decoder: Decoder) -> Result<[String], DecodeError>
synth$_String_$Encode$encode(self: [String], encoder: Encoder) -> Result<Void, EncodeError>
synth$_String_$Encode$encode(self: [String], encoder: JsonFormatWriter) -> Result<Void, EncodeError>
";

/// The arguments of calls into the runtime that come from a `time.Duration`
/// in `symbol`: `(whole values, milliseconds)`.
fn duration_arguments(module: &MirModule, symbol: &str) -> (usize, usize) {
    use finch_mir::pretty::format_type;
    let named = |f: &&finch_mir::MirFunction| {
        f.symbol.split('$').next() == Some(symbol) && !f.symbol.contains("closure")
    };
    let func = module.functions.iter().find(named);
    let func = func.unwrap_or_else(|| panic!("no function `{symbol}`"));
    let is_duration = |local: finch_mir::LocalId| {
        format_type(module, &func.locals[local.index()].ty) == "Duration"
    };
    let (mut whole, mut milliseconds) = (0, 0);
    let mut count = |operand: &finch_mir::Operand| {
        let (finch_mir::Operand::Copy(place) | finch_mir::Operand::Move(place)) = operand else {
            return;
        };
        if is_duration(place.local) {
            if place.projections.is_empty() {
                whole += 1;
            } else {
                milliseconds += 1;
            }
        }
    };
    for block in &func.blocks {
        for statement in &block.statements {
            if let StatementKind::Assign {
                value: finch_mir::Rvalue::Use(operand),
                ..
            } = &statement.kind
            {
                // `withPermit` keeps the limit in a local of its own.
                if matches!(operand, finch_mir::Operand::Copy(place) if !place.projections.is_empty())
                {
                    count(operand);
                }
            }
        }
        if let Some(TerminatorKind::Call { callee, args, .. }) =
            block.terminator.as_ref().map(|t| &t.kind)
            && callee.runtime_name().is_some()
        {
            args.iter().for_each(&mut count);
        }
    }
    (whole, milliseconds)
}

#[test]
fn a_builtin_passes_milliseconds_wherever_it_declares_a_duration() {
    use finch_sema::WellKnown;
    let src = r#"
import io
import streams
import tasks
import time

func sleeps(_ pause: time.Duration) {
    tasks.sleep(pause)
}

func limits(_ limit: time.Duration) -> Result<Int, TimeoutError<Never>> {
    tasks.withTimeout(limit) { () -> Result<Int, Never> in .ok(1) }
}

func batches(_ items: [Int], _ pause: time.Duration) -> Int {
    var batches = 0
    for batch in items.stream().batched(size: 2, flushAfter: pause) {
        batches = batches + batch.count
    }
    return batches
}

func waits(_ gate: Semaphore, _ limit: time.Duration) -> Int? {
    gate.withPermit(waitingAtMost: limit) { 1 }
}

func connects(_ limit: time.Duration) -> Bool {
    match io.Socket.connect(host: "localhost", port: 9, timeout: limit) {
        case .ok(_) => true
        case .err(_) => false
    }
}

// No parameter of `appending` is declared as a `Duration`: the value stays whole.
func keeps(_ pause: time.Duration) -> Int {
    let pauses: [time.Duration] = []
    return pauses.appending(pause).count
}

func main() {
    let pause = time.Duration.milliseconds(5)
    sleeps(pause)
    let _ = limits(pause)
    print(batches([1, 2, 3], pause))
    let _ = waits(Semaphore(1), pause)
    print(connects(pause))
    print(keeps(pause))
}
"#;
    let sema = check_source("test.finch", src);
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    // The program calls every built-in that declares a `Duration`. None of
    // them is named in the lowering.
    let duration = WellKnown::Duration.def_id();
    let mut declared: Vec<_> = sema
        .package
        .builtin_signatures
        .iter()
        .filter(|(_, signature)| {
            let mut params = signature.params.iter();
            params.any(|(_, ty)| ty.nominal_def() == Some(duration))
        })
        .map(|(id, _)| WellKnown::from_def_id(*id).unwrap())
        .collect();
    declared.sort_by_key(|wk| wk.def_id());
    let mut called = [
        WellKnown::TasksSleep,
        WellKnown::TasksWithTimeout,
        WellKnown::StreamBatchedTimedMethod,
        WellKnown::SemaphoreWithPermitWithinMethod,
        WellKnown::SocketConnectHostMethod,
    ];
    called.sort_by_key(|wk| wk.def_id());
    assert_eq!(declared, called);

    let (module, dump) = lower_ok(src);
    for symbol in ["sleeps", "limits", "batches", "waits", "connects"] {
        assert_eq!(
            duration_arguments(&module, symbol),
            (0, 1),
            "{symbol}:\n{dump}"
        );
    }
    assert_eq!(duration_arguments(&module, "keeps"), (1, 0), "{dump}");
}

/// Sema lets a program call these trait methods on a type of the language
/// without a conformance, so lowering must have an arm for each. A pair
/// without one ends in "no witness".
#[test]
fn every_intrinsic_method_lowers() {
    use finch_sema::WellKnown::{self, *};

    const CODECS: &str = r#"
class Writer {}
impl Encoder for Writer {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func beginList(count: Int) -> Result<Void, EncodeError> { .ok(()) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func float(_ value: Float64) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
}
class Fields {}
impl RecordDecoder for Fields {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> { .ok(.missing) }
    func keys() -> [String] { [] }
}
class Reader {}
impl Decoder for Reader {
    func record(_ name: String) -> Result<Fields, DecodeError> { .ok(Fields()) }
    func list() -> Result<Never, DecodeError> { .err(.invalidValue("Array")) }
    func integer() -> Result<Int, DecodeError> { .ok(1) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func boolean() -> Result<Bool, DecodeError> { .ok(false) }
    func float() -> Result<Float64, DecodeError> { .ok(0.0) }
    func optional<T: Decode>() -> Result<T?, DecodeError> { .ok(nil) }
}
class Count { var seen: Int }
impl FieldVisitor for Count {
    func field<T: Decode>(_ name: String, hasDefault: Bool) { self.seen = self.seen + 1 }
}
"#;
    let calls: &[(WellKnown, &str)] = &[
        (DebugDescriptionMethod, "print(1.debugDescription())"),
        (DisplayDescriptionMethod, "print(1.description())"),
        (EncodeMethod, "let _ = 1.encode(to: Writer())"),
        (EquatableEqualsMethod, "print(1.equals(2))"),
        (HashableHashMethod, "1.hash(into: Hasher())"),
        (ComparableCompareMethod, "print(1.compare(to: 2) == .less)"),
        (
            IterableCursorMethod,
            // An array has a `cursor(in:)` of its own, which wins. A range
            // has only the one of `Iterable`.
            "withScope { scope in print((1...3).cursor(in: scope).next() == .some(1)) }",
        ),
        (SequenceIterMethod, "let it = [1].iter()\nlet _ = it"),
        (
            IterableWithCursorMethod,
            "print([1].withCursor { it in it.next() } == .some(1))",
        ),
        (CursorNextMethod, "print([1].iter().next() == .some(1))"),
        (
            DecodeMethod,
            "let read: Result<Int, DecodeError> = Int.decode(from: Reader())\nlet _ = read",
        ),
        (
            DecodeVisitFieldsMethod,
            "print(Int.visitFields(Count(seen: 0)))",
        ),
        (ZeroZeroMethod, "print(Int.zero())"),
        (AddableAddingMethod, "print(1.adding(2))"),
        (AdditiveSubtractingMethod, "print(3.subtracting(2))"),
        (MultiplicativeMultipliedMethod, "print(2.multiplied(by: 3))"),
        (DivisibleDividedMethod, "print(6.divided(by: 2))"),
        (
            RemainderRemainderMethod,
            "print(7.remainder(dividingBy: 2))",
        ),
        (SignedNegatedMethod, "print(1.negated())"),
    ];
    let mut lowered = 0;
    for (required, method) in finch_sema::traits::intrinsic_methods() {
        let (_, call) = calls.iter().find(|(m, _)| *m == method).unwrap_or_else(|| {
            panic!("{method:?} has no call here. Add one, and an arm in lower_hir/builtins.rs")
        });
        let source = format!("{CODECS}func main() {{\n{call}\n}}\n");
        // A method of the type itself would win over the trait's, and the
        // program would lower without ever reaching the pair.
        let sema = check_source("test.finch", &source);
        let main = sema
            .package
            .modules
            .values()
            .flat_map(|module| &module.functions)
            .find(|function| function.name == "main")
            .and_then(|function| function.body.as_ref())
            .unwrap_or_else(|| panic!("no checked `main` for {method:?}"));
        let mut reached = false;
        finch_sema::visit::visit_block(main, &mut |expr: &finch_sema::HirExpr| {
            if let finch_sema::HirExprKind::Call {
                target:
                    finch_sema::CallTarget::GenericTrait {
                        trait_def,
                        method_def,
                        ..
                    },
                ..
            } = &expr.kind
            {
                reached |= *trait_def == required.def_id() && *method_def == method.def_id();
            }
            true
        });
        assert!(
            reached,
            "`{call}` is not a call of {required:?}.{method:?} without a conformance"
        );
        lower_ok(&source);
        lowered += 1;
    }
    assert_eq!(
        lowered,
        calls.len(),
        "a call here is of no intrinsic method"
    );
}
