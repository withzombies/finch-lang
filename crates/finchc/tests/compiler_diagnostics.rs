//! Check complete compiler processes. A stack overflow aborts the process
//! before an in-process harness has a chance to identify the offending edit.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::fmt::Write;
use std::process::Command;
use std::time::Duration;

fn verify(source: &str, rejection: Option<(&str, &str)>) {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("edit.finch");
    std::fs::write(&input, source).expect("write testcase");
    let output = common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-clif")
            .arg(input),
        Duration::from_secs(20),
    )
    .unwrap_or_else(|error| panic!("{error}\n{source}"));
    let error = String::from_utf8_lossy(&output.stderr);
    let expected = i32::from(rejection.is_some());
    assert_eq!(output.status.code(), Some(expected), "{source}\n{error}");
    assert!(
        !error.contains("error[E9") && !error.contains("panicked"),
        "{source}\n{error}"
    );
    if let Some((code, message)) = rejection {
        assert!(
            error.contains(code) && error.contains(message) && error.contains("edit.finch:"),
            "{source}\n{error}"
        );
        assert!(
            output.stdout.is_empty(),
            "emitted code after rejecting {source}"
        );
    }
}

#[test]
fn parameter_limit_counts_source_parameters_and_points_to_the_first_excess_one() {
    let names = (1..=32).map(|i| format!("p{i}")).collect::<Vec<_>>();
    let params = names
        .iter()
        .map(|n| format!("{n}: Int"))
        .collect::<Vec<_>>()
        .join(", ");
    let types = ["Int"; 32].join(", ");
    let args = (1..=32)
        .map(|i| format!("p{i}: {i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let accepted = format!(
        "struct Tag {{ let value: Int }}\n\
         impl Tag {{ func sum({params}) -> Int {{ self.value + p1 + p32 }} }}\n\
         typealias Callback = ({types}) -> Int\n\
         func main() {{\n\
             let f: Callback = {{ {} in p1 + p32 }}\n\
             precondition(Tag(value: 9).sum({args}) == 42)\n\
         }}",
        names.join(", ")
    );
    verify(&accepted, None);

    let too_many = format!("{params}, excess: Int, more: Int");
    for (source, needle) in [
        (format!("func f({too_many}) {{}}"), "excess: Int"),
        (
            format!("func f({params}, excess: Int = 0) {{}}"),
            "excess: Int = 0",
        ),
        (
            format!("trait Handler {{ func f({too_many}) }}"),
            "excess: Int",
        ),
        (
            format!("struct X {{}}\nimpl X {{ init({too_many}) {{}} }}"),
            "excess: Int",
        ),
        (
            format!("typealias Callback = ({types}, Bool) -> Int"),
            "Bool",
        ),
        (
            format!(
                "func f() {{ let g = {{ {}, extra in 0 }} }}",
                names.join(", ")
            ),
            "extra",
        ),
        (
            format!("func f() {{ let g = {{ ({too_many}) in 0 }} }}"),
            "excess: Int",
        ),
    ] {
        verify(&source, Some(("E0128", "at most 32 parameters")));
        let result = finch_sema::check_source("arity.finch", &source);
        let errors = result.diagnostics.diagnostics();
        let matches: Vec<_> = errors
            .iter()
            .filter(|d| d.code.is_some_and(|c| c.as_str() == "E0128"))
            .filter_map(|d| d.primary_span().and_then(|s| source.get(s.range())))
            .collect();
        assert_eq!(matches, [needle], "{source}\n{errors:?}");
    }
}

#[test]
fn float_literals_and_patterns_use_the_same_representable_values() {
    for source in [
        "func huge() -> Float64 { 1.7976931348623159e308 }",
        "let huge = -1.0e500",
        "func f(_ huge: Float64 = 1e9_99) {}",
        "func f(_ x: Float64) -> Int { match x { case -1e500 => 1\n case _ => 2 } }",
    ] {
        verify(source, Some(("E0002", "rounds to infinity")));
    }
    for (first, second) in [("0.0", "-0.0"), ("-0e100", "0.0"), ("-1e-500", "0.0")] {
        let source = format!(
            "func f(_ x: Float64) -> Int {{ match x {{\n\
             case {first} => 1\ncase {second} => 2\ncase _ => 3\n}} }}"
        );
        verify(&source, Some(("E0310", "unreachable match arm")));
    }
}

#[test]
fn invalid_literals_are_diagnosed_instead_of_wrapping_or_panicking() {
    for source in [
        "func value() -> Int { 340282366920938463463374607431768211455 }",
        "let value: Int8 = 0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF",
        "func f(_ n: Int8) -> Int { match n { case 256 => 1 case _ => 0 } }",
        "func f(_ n: UInt8?) -> Int { match n { case .some(-1) => 1 case _ => 0 } }",
        "func f(_ n: Int) -> Int { match n { case -170141183460469231731687303715884105728 => 1 case _ => 0 } }",
    ] {
        verify(source, Some(("E0347", "overflows")));
    }
    for source in [
        "func f(_ n: Int = 340282366920938463463374607431768211455) -> Int { n }",
        "struct S { let n: Int = 340282366920938463463374607431768211455 }",
    ] {
        verify(source, Some(("E0301", "overflows")));
    }
}

#[test]
fn oversized_tuple_indices_never_select_a_different_field() {
    for expression in [
        "p.4294967296",
        "p.0x1_0000_0001",
        "p.340282366920938463463374607431768211455",
        "opt?.4294967297",
        "nested.4294967297.1",
        "nested.1.4294967297",
    ] {
        let source = format!(
            "func main() {{\n    let p = (11, 22)\n    let opt: (Int, Int)? = .some(p)\n    let nested = (p, p)\n    let _ = {expression}\n}}"
        );
        verify(&source, Some(("E0127", "tuple index is too large")));
    }
    verify(
        "func main() { let pair = (11, 22)\n let _ = pair.4294967295 }",
        Some(("tuple index", "out of range")),
    );
    verify(
        "func main() { let p = ((11, 22), (33, 44))\n precondition(p.1.0 == 33) }",
        None,
    );
}

#[test]
fn incomplete_expressions_are_diagnosed_before_lowering() {
    for source in [
        "func main() { let _ = 1 + _ }",
        "func main() { let _ = _(4) }",
        "func take(_ v:Int) {}\nfunc main() { take(_) }",
    ] {
        verify(source, Some(("E0107", "cannot be read")));
    }
    for source in [
        "func main() { let f = { y in y + 1 } }",
        "func main() { let _ = (3) { y in y + 1 } }",
    ] {
        verify(source, Some(("E0367", "closure parameter `y`")));
    }
    verify(
        "func main(){ let f: (Int) -> Int = { y in y + 1 }\n_ = f(3) }",
        None,
    );
}

#[test]
fn annotations_cannot_silently_leave_unbound_layouts() {
    for source in [
        "typealias Pair<T> = Result<Int,>\nfunc f()->Pair<String>{.ok(42)}",
        "typealias Pair<T> = Result<Int,T>\nfunc f()->Pair<>{.ok(42)}",
        "typealias Bad = Optional",
        "func f(_ x: Box) {}\nstruct Box<T> { let x: T }",
        "typealias Score = Int<String>",
        "typealias Bad = Result<Int, String, Bool>",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0367", "number of generic arguments")),
        );
    }
}

#[test]
fn alias_and_supertrait_cycles_report_the_declarations() {
    for source in [
        "typealias A = A",
        "typealias A = [A?]",
        "typealias A = B\ntypealias B = Result<Int, A>",
        "typealias A<T> = (T) -> B<T>\ntypealias B<U> = A<U>",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0375", "recursive type alias")),
        );
    }
    verify(
        "trait Root: Other { associatedtype Item }\ntrait Other: Root {}\nfunc useIt<T: Root>(_ v: T.Item) {}\nfunc main() {}",
        Some(("E0376", "cycle in supertraits")),
    );
    verify(
        "trait Loop: Loop {}\nfunc main() {}",
        Some(("E0376", "cycle in supertraits")),
    );
}

#[test]
fn aliases_expand_before_use_independent_of_declaration_order() {
    let mut program = String::new();
    for i in 0..512 {
        writeln!(program, "typealias T{i} = T{}", i + 1).expect("append");
    }
    program.push_str("typealias T512 = Int\nfunc main(){ let n: T0 = 7\nprint(n) }");
    verify(&program, None);
    verify(
        "typealias A = Box<Int>\ntypealias Box<A> = Result<A, String>\nfunc main() {let a:A = .ok(3)\nprint(a.isOk)}",
        None,
    );
}
#[test]
fn nested_input_stops_at_a_source_location_instead_of_overflowing() {
    let n = 2_400;
    for (left, leaf, right) in [
        ("(", "1", ")"),
        ("!", "true", ""),
        ("1+", "1", ""),
        ("[", "1", "]"),
        ("id(", "1", ")"),
        ("", "a", "[0]"),
        ("", "a", ".count"),
        ("if true {", "return", "}"),
        (r#"f"{"#, "1", r#"}""#),
    ] {
        let statement = format!("{}{}{}", left.repeat(n), leaf, right.repeat(n));
        verify(
            &format!(
                "func id(_ n: Int) -> Int {{ n }}\nfunc main() {{ let a = [0]\nlet _ = {statement} }}"
            ),
            Some(("E0126", "nested too deeply")),
        );
    }
    for source in [
        format!("typealias X = {}Int{}", "[".repeat(n), "]".repeat(n)),
        format!("typealias X = Int{}", "?".repeat(n)),
        format!("func f() {{ let {}x{} = 1 }}", "(".repeat(n), ")".repeat(n)),
        format!("#if {}os(linux)\nfunc f() {{}}\n#endif", "!".repeat(n)),
    ] {
        verify(&source, Some(("E0126", "nested too deeply")));
    }
}

#[test]
fn broad_inputs_and_independent_expressions_do_not_spend_a_shared_budget() {
    let many = vec!["1"; 1_000].join(", ");
    let sum = vec!["1"; 96].join(" + ");
    let statements = format!("let _ = {sum}\n").repeat(10);
    let parens = format!("{}42{}", "(".repeat(48), ")".repeat(48));
    verify(
        &format!("func main() {{let a = [{many}]\n{statements}print({parens})}}"),
        None,
    );
}
#[test]
fn long_calls_and_operator_chains_reach_codegen() {
    let methods = ".next()".repeat(154);
    let sum = vec!["1"; 256].join("+");
    verify(
        &format!(
            "struct Step {{ let value: Int }}\n\
        impl Step {{ func next() -> Step {{ self }} }}\n\
        func main() {{ let first = Step(value: 0)\n\
        precondition(first{methods}.value == 0)\nprecondition({sum} == 256) }}"
        ),
        None,
    );
}

#[test]
fn growing_type_arguments_fail_at_the_call_or_field() {
    for source in [
        "func f<T>(_ x:T){ f([x]) }\nfunc main(){ f(1) }",
        "func f<T>(_ x:T){ g((x,x)) }\nfunc g<U>(_ y:U){ f(y) }\nfunc main(){ f(1) }",
        "class Node<T> { let next: Node<[T]>? = nil }\nfunc main(){ let _ = Node<Int>() }",
        "struct A<T> { let b: B<T>? }\nclass B<U> { let a: A<[U]>? }\nfunc main(){}",
        "struct Box<T>{let value:T}\nimpl<T> Box<T>{func again(){Box(value:[self.value]).again()}}\nfunc main(){Box(value:1).again()}",
        "struct Box<T>{let value:T}\nimpl<T> Box<T>{static func again(_ x:T){ Box<[T]>.again([x]) }}\nfunc main(){ Box<Int>.again(1) }",
        "trait Grow {func again()}\nstruct Box<T>{let value:T}\nimpl<T> Grow for Box<T>{func again(){Box(value:[self.value]).again()}}\nfunc main(){Box(value:1).again()}",
    ] {
        verify(source, Some(("E0378", "recursive specialization")));
    }
}

#[test]
fn recursive_specialization_can_reuse_reorder_or_reset_parameters() {
    verify(
        r#"
class Node<T> { let next: Node<T>? = nil }
struct Box<T> { let value: T }
impl<T> Box<T> {
    func start() { Box(value: [self.value]).finish() }
    func finish() {}
}
func swap<A, B>(_ a: A, _ b: B, _ n: Int) {
    if n > 1 { swap(b, a, n - 1) }
}
func reset<T, U>(_ x: T, _ y: U, _ n: Int) {
    if n > 1 { reset([y], 1, n - 1) }
}
func main() {
    Box(value: 1).start()
    swap(1, true, 4)
    reset(1, 2, 4)
    let _ = Node<Int>()
}
"#,
        None,
    );
}

#[test]
fn limit_expansion_before_allocating_the_result() {
    let failure = Some(("E0377", "expanded type is too complex"));
    let mut aliases = String::from("typealias T0 = Int\n");
    let mut bindings = String::from("func main(){ let x0 = 1\n");
    let mut calls = String::from("func main(){ f0(1) }\n");
    for i in 0..24 {
        writeln!(aliases, "typealias T{} = (T{i}, T{i})", i + 1).expect("alias");
        writeln!(bindings, "let x{} = (x{i}, x{i})", i + 1).expect("pair");
        writeln!(calls, "func f{i}<T>(_ x:T){{ f{}((x,x)) }}", i + 1).expect("call");
    }
    verify(&(aliases + "func main(){}"), failure);
    verify(&(bindings + "}"), failure);
    verify(&(calls + "func f24<T>(_ x:T){}"), failure);
    verify(
        &format!(
            "typealias Pair<T> = (T,T)\nfunc f(_ x:{}Int{}){{}}\nfunc main(){{}}",
            "Pair<".repeat(24),
            ">".repeat(24)
        ),
        failure,
    );
    // A trait bound hides the back edge until concrete method lookup.
    verify(
        r#"
trait Grow { func again() }
struct Box<T> { let value: T }
func apply<T: Grow>(_ x: T) { x.again() }
impl<T> Grow for Box<T> {
    func again() { apply(Box(value: [self.value])) }
}
func main() { apply(Box(value: 1)) }
"#,
        failure,
    );
}

#[test]
fn constant_dependencies_are_evaluated_without_recursing_between_bindings() {
    let mut declarations = (0..4096)
        .map(|i| format!("let k{i} = k{} + 1\n", i + 1))
        .collect::<Vec<_>>();
    declarations.push("let k4096 = 1\n".to_owned());
    for _ in 0..2 {
        let mut source = declarations.concat();
        source.push_str("func main() { precondition(k0 == 4097) }\n");
        verify(&source, None);
        declarations.reverse();
    }
}

#[test]
fn one_error_per_cyclic_or_overgrown_constant_group() {
    let mut cycle = String::new();
    for i in 0..256 {
        writeln!(cycle, "let k{i} = k{} + 1", (i + 1) % 256).expect("generate dependency");
    }
    cycle.push_str("let downstream = k0\nfunc main() { print(downstream) }");
    let mut pairs = String::from("let p0 = 0\n");
    for i in 0..32 {
        writeln!(pairs, "let p{} = (p{i}, p{i})", i + 1).expect("generate tuple");
    }
    pairs.push_str("func main() { print(p32) }");
    for (source, code, message, site) in [
        (&cycle, "E0302", "cyclic module binding", "k0"),
        (
            &pairs,
            "E0377",
            "expanded type is too complex",
            "(p11, p11)",
        ),
    ] {
        verify(source, Some((code, message)));
        let out = finch_sema::check_source("constants.finch", source);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(out.diagnostics.error_count(), 1, "{errors:?}");
        assert!(
            errors.iter().any(|d| {
                d.code.is_some_and(|c| c.as_str() == code)
                    && d.primary_span().and_then(|s| source.get(s.range())) == Some(site)
            }),
            "{errors:?}"
        );
    }
}

#[test]
fn long_reference_chains_use_a_worklist_for_class_layouts() {
    let mut classes = String::new();
    for i in 0..1250 {
        writeln!(classes, "class C{i} {{ let next:C{}? = nil }}", i + 1).expect("class");
    }
    classes.push_str("class C1250 { let x:Int }\nfunc main(){ let _ = C0() }");
    verify(&classes, None);
}

#[test]
fn a_joined_child_result_can_move_once_but_never_be_shared_or_read_again() {
    let valid = include_str!("../../../stress/edits/relay.finch");
    verify(valid, None);
    verify(
        &valid.replace("move parcel", "parcel"),
        Some(("E0421", "cannot share task-local")),
    );
    verify(
        &valid.replace("result == 2", "parcel.n == result"),
        Some(("E0410", "after its region was transferred")),
    );
}

#[test]
fn module_bindings_can_refer_to_recursive_type_graphs_during_recovery() {
    let valid = include_str!("../../../stress/edits/recursive.finch");
    verify(valid, None);
    // A stray brace moves the next binding into module scope.
    verify(
        &valid.replace("let value = 1", "let value = }"),
        Some(("E0106", "expected expression")),
    );
    for source in [
        "enum Tree { case nodes([Tree]) }\nlet root: Tree = .nodes([])",
        "struct Tree { let children: [Tree] }\nlet root = Tree(children: [])",
        "enum Branch { case children([Node]) }\nstruct Node { let branch: Branch }\nlet root: Branch = .children([])",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0405", "must be a compile-time constant")),
        );
    }
}

#[test]
fn empty_collections_are_constant_defaults() {
    verify(
        "struct Shelf { let counts: [String: Int] = [:]\nlet names: [String] = [] }
         let nobody: [Int: String] = [:]
         func size(of counts: [String: Int] = [:]) -> Int { counts.count + nobody.count }
         func main() { print(size() + Shelf().counts.count) }",
        None,
    );
    verify(
        "struct Shelf { let counts: [String: Int] = [\"wren\": 1] }\nfunc main() {}",
        Some(("E0301", "must be a compile-time constant")),
    );
}

#[test]
fn a_revisited_definition_does_not_hide_a_mutex() {
    for source in [
        "enum State { case waiting([State])\ncase ready(Mutex<Int>) }\nlet root: State = .waiting([])",
        "struct Box<T> { let value: T }\nlet pair = (Box(value: Mutex(1)), Box(value: 2))",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0404", "cannot store a `Mutex`")),
        );
    }
}

#[test]
fn entry_point_selection_uses_the_full_root_signature() {
    let helper = "func main(_ n: Int) -> Int { n * 2 }";
    let entry = "func main() { print(main(21)) }";
    verify(&format!("{helper}\n{entry}"), None);
    verify(&format!("{entry}\n{helper}"), None);
    verify("func other(_ n:Int) -> Int { n }", None);
    for invalid in [helper, "func main<T>() {}", "func main(n: Int = 0) {}"] {
        verify(invalid, Some(("E0379", "an executable needs")));
    }
}

#[test]
fn constant_equality_cannot_bypass_a_handwritten_witness() {
    let declarations = r#"
enum Color { case red
             case scarlet }
impl Equatable for Color {
    func equals(_ other: Color) -> Bool { true }
}
let a: Color = .red
let b: Color = .scarlet
let x: Color? = .some(a)
let y: Color? = .some(b)
"#;
    for comparison in ["a == b", "a != .scarlet", "x == y", "(x, 4) != (y, 4)"] {
        for (use_site, code) in [
            (format!("let same = {comparison}"), "E0405"),
            (
                format!("func show(_ same: Bool = {comparison}) {{}}"),
                "E0301",
            ),
        ] {
            let source = format!("{declarations}{use_site}\nfunc main() {{}}\n");
            verify(&source, Some((code, "Color.equals")));
        }
    }

    // Presence tests do not call Color.equals. Synthesized case equality
    // can be computed before main, even inside tuples and optionals.
    let source = format!(
        r#"{declarations}
enum Size: Equatable {{ case large
                       case small }}
let small: Size = .small
let large: Size = .large
let box: Size? = .some(large)
let plain = small != large
let nested = (box, 1) == (.some(.large), 1)
let present = x != nil
let missing = nil == x
func choose(_ selected: Bool = small == .small) -> Bool {{ selected }}
func main() {{
    precondition(plain && nested && choose() && present && !missing)
    precondition(a == b && x == y && (x, 4) == (y, 4))
}}
"#
    );
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("equality", &source, release);
        let result = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(10),
        );
        assert!(result.status.success(), "release={release}: {result:?}");
    }
}

#[test]
fn shared_variables_need_one_clear_first_assignment() {
    // The same assignments are fine while no closure shares the variable.
    let branch = |rest: &str| {
        format!("func main() {{ var n: Int\nif 1 < 2 {{ n = 1 }}\nn = 2\n{rest}\nprint(n) }}")
    };
    verify(&branch(""), None);
    let error = Some(("E0381", "`n` needs an initial value"));
    verify(&branch("let add = { n = n + 1 }\nadd()"), error);
    // On the second turn an earlier closure already shares `n`.
    verify(
        "func main() { var n: Int\nvar all: [() -> Int] = []\nfor i in 0..<3 { n = i\nall = all.appending({ n }) }\nprint(all.count) }",
        error,
    );
}
