//! Constants in declarations. One list of expressions runs in every place
//! that takes a constant, next to the same expression in a function.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::fmt::Write;
use std::process::Command;
use std::time::Duration;

const TYPES: &str = r#"
import math

let base = 6
let name = "wren"
let nested = (base, name)

enum Shade: Equatable, Hashable, Debug {
    case none
    case gray(Int)
    case mix(red: Int, blue: Int)
}
enum Way<T: Debug>: Debug { case open; case blocked(T) }
struct Limit: Equatable, Hashable, Debug { let most: Int = 5; let name: String = "usual" }
struct Rates: Equatable, Debug { let sizes: [Int] = [180, 360, 720]; let limit: Limit = Limit(most: base) }
struct Pair<A: Debug, B: Debug>: Debug { let first: A; let second: B; let more: [B] = [] }
struct Slug { let text: String }
impl Equatable for Slug { func equals(_ other: Slug) -> Bool { true } }
impl Hashable for Slug { func hash(into hasher: Hasher) { hasher.combine(1) } }
struct Tag { let text: String }
impl Tag { init(_ text: String) { self.text = text } }
class Tally { var count: Int = 0 }
class Named { let name: String }
impl Named { init(_ name: String) { self.name = name } }
actor Desk { var count: Int = 0 }
func now() -> Int { 1 }
"#;

/// A type and a constant of it.
const ACCEPTED: &[(&str, &str)] = &[
    ("Int", "base * 7 - 2"),
    ("Int", "Int.max"),
    ("UInt8", "UInt8(base + 1)"),
    ("Int", "base.saturatingAdd(Int.max)"),
    ("Int8", "-128"),
    ("Float64", "-2.5"),
    ("Bool", "!(base == 7) && name != \"owl\""),
    ("Bool", "base < 7 && 2.5 >= 2.5 && name < \"wrens\""),
    ("Bool", "base == 6 || 1 / (base - 6) == 1"),
    (
        "UInt8",
        "(~0x0f & UInt8(truncatingIfNeeded: base << 6) | 1) ^ (0x80 >> 7)",
    ),
    ("Float64", "(Float64(base) - 0.5) * 2.0 / 0.1"),
    ("Int8?", "Int8(exactly: base * 100)"),
    ("Int8?", "Int8(exactly: base)"),
    ("String", "name + \", \" + name + \"!\""),
    ("[String: Int]", "[name + \"s\": 1]"),
    (
        "Int8",
        "Int8(exactly: base * 100) ?? Int8(exactly: base) ?? 1",
    ),
    ("Int8", "Int8(exactly: base) ?? Int8(base * 100)"),
    ("String", "name"),
    ("(Int, String)", "nested"),
    ("Int?", "nil"),
    ("Int??", ".some(nil)"),
    ("[Int]", "[]"),
    ("[Int]", "[180, 360, base]"),
    ("[[String]]", "[[], [name, \"owl\"]]"),
    ("[String: Int]", "[:]"),
    ("[Int: String]", "[1: \"one\"]"),
    ("[Limit: Int]", "[Limit(): 1]"),
    ("[Shade: Int]", "[.gray(2): 1]"),
    ("Shade", ".none"),
    ("Shade", "Shade.none"),
    ("Shade", ".gray(base)"),
    ("Shade", "Shade.mix(red: 1, blue: 2)"),
    ("Way<Int>", ".blocked(9)"),
    ("Way<String>", "Way<String>.open"),
    ("Result<Int, String>", ".err(name)"),
    ("Limit", "Limit()"),
    ("Limit", "Limit(name: \"strict\")"),
    ("Limit?", ".some(Limit(most: 1))"),
    ("Rates", "Rates()"),
    ("Rates", "Rates(sizes: [])"),
    ("Pair<Int, String>", "Pair(first: 1, second: \"b\")"),
    ("Pair<Int?, [Int]>", "Pair(first: nil, second: [])"),
    ("Bool", "Limit() == Limit(most: 5)"),
    ("Bool", "[1: 2, 3: 4] == [3: 4, 1: 2]"),
    ("Bool", "Shade.gray(1) == .gray(2)"),
];

/// Code after the refused part and the reason.
const REFUSED: &[(&str, &str, &str, &str)] = &[
    (
        "Int",
        "now()",
        "now()",
        "`now` is a function, and a constant cannot run code",
    ),
    (
        "[Int]",
        "[1, now()]",
        "now()",
        "`now` is a function, and a constant cannot run code",
    ),
    (
        "Limit",
        "Limit(most: now())",
        "now()",
        "`now` is a function",
    ),
    (
        "Shade",
        ".mix(red: 1, blue: now())",
        "now()",
        "`now` is a function",
    ),
    (
        "Tag",
        "Tag(\"a\")",
        "Tag(\"a\")",
        "`Tag` has its own `init`, and a constant cannot run code",
    ),
    (
        "Tally",
        "Tally()",
        "Tally()",
        "`Tally` is a class, and a constant cannot hold an object",
    ),
    (
        "[Named]",
        "[Named(\"a\")]",
        "Named(\"a\")",
        "`Named` is a class, and a constant cannot hold an object",
    ),
    (
        "Desk",
        "Desk()",
        "Desk()",
        "`Desk` is an actor, and a constant cannot hold an object",
    ),
    (
        "(Int) -> Int",
        "{ x in x }",
        "{ x in x }",
        "a constant cannot hold a closure",
    ),
    (
        "[Slug: Int]",
        "[Slug(text: \"a\"): 1]",
        "Slug(text: \"a\")",
        "comparing keys would run `Slug.equals`, and a constant cannot run code",
    ),
    (
        "Int",
        "[1, 2].count",
        "[1, 2].count",
        "not a compile-time constant",
    ),
    (
        "String",
        "f\"{base}\"",
        "f\"{base}\"",
        "join constant texts with `+`",
    ),
    (
        "Int",
        "[1, 2 / 0].count",
        "[1, 2 / 0].count",
        "not a compile-time constant",
    ),
    ("[Int]", "[1, 2 / 0]", "2 / 0", "division by zero"),
];

fn run(args: &[&str], source: &str) -> (Option<i32>, String, String) {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("constants.finch");
    std::fs::write(&input, source).expect("write testcase");
    let output = common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .args(args)
            .arg(input),
        Duration::from_secs(120),
    )
    .unwrap_or_else(|error| panic!("{error}\n{source}"));
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn output(args: &[&str], source: &str) -> String {
    let (status, output, error) = run(args, source);
    assert_eq!(status, Some(0), "{args:?}\n{source}\n{error}");
    output
}

/// The same output from both profiles.
fn natively(source: &str) -> String {
    let expected = output(&["run"], source);
    assert_eq!(output(&["run", "--release"], source), expected, "{source}");
    expected
}

/// Print one of the accepted values from each place, after a local.
fn uses(i: usize, places: &mut String, body: &mut String) -> usize {
    let (ty, value) = ACCEPTED[i];
    writeln!(
        places,
        "struct Field{i} {{ let value: {ty} = {value} }}\n\
         func parameter{i}(_ value: {ty} = {value}) -> {ty} {{ value }}\n\
         enum Case{i} {{ case made(value: {ty} = {value}, Int = 1) }}\n\
         func payload{i}(_ made: Case{i}) -> {ty} {{ match made {{ case .made(let v, _) => v }} }}"
    )
    .unwrap();
    writeln!(body, "    let local{i}: {ty} = {value}").unwrap();
    writeln!(
        places,
        "let binding{i}: {ty} = {value}\n\
         impl Field{i} {{ static let shared: {ty} = {value} }}"
    )
    .unwrap();
    let names = [
        format!("local{i}"),
        format!("Field{i}().value"),
        format!("parameter{i}()"),
        format!("payload{i}(.made())"),
        format!("binding{i}"),
        format!("Field{i}.shared"),
    ];
    // A tuple has no `Debug`, so print its parts.
    let parts: &[&str] = if ty.starts_with('(') {
        &[".0", ".1"]
    } else {
        &[""]
    };
    for name in &names {
        let shown: String = parts
            .iter()
            .map(|part| format!(" {{{name}{part}!r}}"))
            .collect();
        writeln!(body, "    print(f\"{i}{shown}\")").unwrap();
    }
    names.len()
}

#[test]
fn every_place_makes_the_value_that_a_function_makes() {
    let mut places = String::from(TYPES);
    let mut body = String::new();
    let counts: Vec<usize> = (0..ACCEPTED.len())
        .map(|i| uses(i, &mut places, &mut body))
        .collect();
    let output = natively(&format!("{places}\nfunc main() {{\n{body}}}\n"));
    let mut lines = output.lines();
    for (i, count) in counts.into_iter().enumerate() {
        let local = lines.next().unwrap();
        assert!(local.starts_with(&format!("{i} ")), "{local}");
        for _ in 1..count {
            assert_eq!(lines.next(), Some(local), "{:?}", ACCEPTED[i]);
        }
    }
    assert_eq!(lines.next(), None);
}

#[test]
fn the_interpreter_makes_the_same_values() {
    let mut interpreted = 0;
    for i in 0..ACCEPTED.len() {
        let mut places = String::from(TYPES);
        let mut body = String::new();
        uses(i, &mut places, &mut body);
        let source = format!("{places}\nfunc main() {{\n{body}}}\n");
        let (status, shown, error) = run(&["interpret"], &source);
        // A module binding that owns memory is shared between tasks, which
        // the interpreter does not model.
        if error.contains("unsupported in the MIR interpreter") {
            continue;
        }
        assert_eq!(status, Some(0), "{source}\n{error}");
        assert_eq!(shown, output(&["run"], &source));
        interpreted += 1;
    }
    assert!(interpreted >= 20, "only {interpreted} were interpreted");
}

/// `code`, one label that covers exactly `part`, and `reason` in it.
fn refuses(source: &str, code: &str, part: &str, reason: &str) {
    let checked = finch_sema::check_source("constants.finch", source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:?}");
    let error = &errors[0];
    assert_eq!(
        error.code.map(|c| c.to_string()).as_deref(),
        Some(code),
        "{source}\n{errors:?}"
    );
    let label = error.labels.first().expect("a label");
    assert_eq!(
        source.get(label.span.range()),
        Some(part),
        "{source}\n{errors:?}"
    );
    let text = format!("{} {:?}", error.message, label.message);
    assert!(text.contains(reason), "{source}\n{text}");
}

#[test]
fn every_place_gives_the_reason_at_the_part_that_is_not_constant() {
    for (ty, value, part, reason) in REFUSED {
        for (declaration, code) in [
            (
                format!("struct Field {{ let value: {ty} = {value} }}"),
                "E0301",
            ),
            (
                format!("func parameter(_ value: {ty} = {value}) {{}}"),
                "E0301",
            ),
            (
                format!("enum Case {{ case made(Int, value: {ty} = {value}) }}"),
                "E0301",
            ),
            (
                format!("struct Owner {{}}\nimpl Owner {{ static let value: {ty} = {value} }}"),
                "E0405",
            ),
        ] {
            // An object that belongs to one task has an older rule, `E0403`.
            let task_local = ["Tally", "[Named]", "(Int) -> Int"].contains(ty);
            if code == "E0405" && task_local {
                continue;
            }
            refuses(&format!("{TYPES}\n{declaration}\n"), code, part, reason);
        }
    }
    for (value, part, reason) in [
        ("now()", "now()", "`now` is a function"),
        ("Limit(most: now())", "now()", "`now` is a function"),
    ] {
        for declaration in [
            format!("let value = {value}"),
            format!("impl Limit {{ static let value = {value} }}"),
        ] {
            refuses(&format!("{TYPES}\n{declaration}\n"), "E0405", part, reason);
        }
    }
}

#[test]
fn a_default_cannot_need_itself() {
    for (source, part, reason) in [
        (
            "struct Tree { let kids: [Tree] = [Tree()] }",
            "Tree()",
            "making the default of `kids` needs a `Tree`, which needs this default again",
        ),
        (
            "struct A { let b: B? = .some(B()) }\nstruct B { let a: [A] = [A()] }",
            "B()",
            "making the default of `b` needs a `B`, which needs this default again",
        ),
        (
            "let first = Shelf()\nstruct Shelf { let next: [Shelf] = [first] }",
            "first",
            "evaluating `first` needs its own value",
        ),
        (
            "let a: Int = b\nlet b: Int = a",
            "a",
            "evaluating `a` needs its own value",
        ),
        (
            "let a = b + 1\nlet b = a",
            "a",
            "evaluating `a` needs its own value",
        ),
        (
            "class Page { let next: Page = Page() }",
            "Page()",
            "the default of `next` makes a `Page`, which needs this default again",
        ),
        (
            "class Page { let book: Book = Book() }\nclass Book { let page: (Int, Page) = (1, Page()) }",
            "Book()",
            "the default of `book` makes a `Book`, which needs this default again",
        ),
        (
            "class Page { let next: Page = Page(1) }\nimpl Page { init(_ n: Int) {} }",
            "Page(1)",
            "the default of `next` makes a `Page`",
        ),
        // Generated initializers are part of their callers. These two made
        // the compiler run out of stack.
        (
            "class Page { let next: () -> Page = { Page() } }",
            "Page()",
            "the default of `next` makes a `Page`",
        ),
        (
            "func more() -> Bool { false }\nclass Page { let next: Page? = if more() { .some(Page()) } else { nil } }",
            "Page()",
            "the default of `next` makes a `Page`",
        ),
    ] {
        refuses(source, "E0302", part, reason);
    }
    // These end: a value is given, or the default is not always used.
    let ends = r#"
struct Tree: Debug { let kids: [Tree] = [Tree(kids: [])] }
class Page { let next: Page? = nil; let number: Int = 1 }
class Lazy { let make: () -> Lazy = { Lazy(1) } }
impl Lazy { init(_ n: Int) {} }
func more() -> Bool { false }
class Maybe { let next: Maybe? = if more() { .some(Maybe(1)) } else { nil } }
impl Maybe { init(_ n: Int) {} }
func main() {
    print(f"{Tree()!r} {Page().number} {Maybe(1).next == nil}")
    let lazy = Lazy(1)
    let _ = (lazy.make)()
}
"#;
    assert_eq!(natively(ends), "Tree(kids: [Tree(kids: [])]) 1 true\n");
}

#[test]
fn a_constant_that_doubles_itself_ends_at_the_limit() {
    let mut wide = String::from("struct S0 { let v: [Int] = [1, 2, 3, 4] }\n");
    for i in 1..20 {
        let prev = i - 1;
        writeln!(
            wide,
            "struct S{i} {{ let a: S{prev} = S{prev}(); let b: S{prev} = S{prev}() }}"
        )
        .unwrap();
    }
    // Names can nest a value deeper than any expression.
    let mut deep = String::from("struct D0 { let n: [Int] = [] }\n");
    for i in 1..100 {
        writeln!(deep, "struct D{i} {{ let n: D{} = D{}() }}", i - 1, i - 1).unwrap();
    }
    for (source, limit) in [(wide, "at most 10000 parts"), (deep, "at most 64 levels")] {
        let checked = finch_sema::check_source("constants.finch", &source);
        let errors = checked.diagnostics.diagnostics();
        assert!((1..=2).contains(&errors.len()), "{errors:?}");
        for error in errors {
            assert!(error.message.contains(limit), "{errors:?}");
        }
    }
}

#[test]
fn a_missing_key_takes_the_whole_default() {
    let source = r#"
import json
struct Limit: Encode, Decode, Equatable, Debug { let most: Int = 5 }
enum Shade: Encode, Decode, Equatable, Debug { case gray(Int); case plain }
struct Rates<T: Encode & Decode & Equatable & Debug>: Encode, Decode, Equatable, Debug {
    let id: T
    let sizes: [Int] = [180, 360]
    let ports: [String: Int] = ["http": 80]
    let limits: [Limit] = [Limit(), Limit(most: 1)]
    let shade: Shade = .gray(3)
    let more: [T] = []
}
func main() {
    let old: Result<Rates<Int>, JsonError> = json.decode("{\"id\":7}")
    print(f"{old!r}")
    precondition(old == .ok(Rates(id: 7)))
    let given: Result<Rates<Int>, JsonError> = json.decode("{\"id\":7,\"sizes\":[1],\"shade\":{\"case\":\"plain\"}}")
    precondition(given == .ok(Rates(id: 7, sizes: [1], shade: .plain)))
    let empty: Result<Rates<Int>, JsonError> = json.decode("{\"id\":7,\"sizes\":null}")
    precondition(empty.isErr)

    // Each value has a list of its own.
    let sizes = Rates(id: 1).sizes.appending(9)
    precondition(sizes.count == 3 && Rates(id: 1).sizes.count == 2)
}
"#;
    assert_eq!(
        natively(source),
        "ok(Rates(id: 7, sizes: [180, 360], ports: [\"http\": 80], \
         limits: [Limit(most: 5), Limit(most: 1)], shade: Shade.gray(3), more: []))\n"
    );
}

/// Every place that takes a constant, all of them behind one cause.
const BEHIND_A_FAILURE: &[&str] = &[
    "let sum = cause + 1",
    "let more = sum * 2 + cause",
    "struct Nest { let eggs: Int = sum; let twigs: Int = 2 }",
    "let nest = Nest()",
    "let list = [nest, Nest(eggs: more)]",
    "enum Move { case fly(to: Int = cause) }",
    "let move: Move = .fly()",
    "func count(_ n: Int = more, nest: Nest = Nest()) -> Int { n + cause }",
    "func all(_ move: Move = .fly()) -> Int { count() }",
    "class Tree { var height: Int = sum }",
    "impl Nest { static let usual = sum; static let large = Nest.usual + cause }",
    "let total = Atomic(sum)",
    "let chosen = false && more > 1",
    "@Test func adds() { assert(count() == sum) }",
];

#[test]
fn a_constant_behind_a_failed_one_has_no_error_of_its_own() {
    for (cause, code, part) in [
        ("let cause = 1 / 0", "E0405", "1 / 0"),
        ("let cause: Int = [1, 2].count", "E0405", "[1, 2].count"),
        ("var cause = 1", "E0402", "var cause = 1"),
        ("let cause = missing", "E0337", "missing"),
        ("let cause: Int = more", "E0302", "more"),
    ] {
        let mut lines: Vec<_> = [cause].iter().chain(BEHIND_A_FAILURE).copied().collect();
        // The cause stands first, last and between the others.
        for _ in 0..lines.len() {
            lines.rotate_left(1);
            for source in [
                lines.join("\n"),
                lines.iter().rev().copied().collect::<Vec<_>>().join("\n"),
            ] {
                let checked = finch_sema::check_source("behind.finch", &source);
                let errors = checked.diagnostics.diagnostics();
                assert_eq!(errors.len(), 1, "{source}\n{errors:?}");
                let found = errors[0].code.map(|c| c.to_string());
                assert_eq!(found.as_deref(), Some(code), "{source}\n{errors:?}");
                let span = errors[0].labels[0].span.range();
                // A cycle can be shown at any of its references.
                if code != "E0302" {
                    assert_eq!(source.get(span), Some(part), "{source}");
                }
            }
        }
    }
}

#[test]
fn a_second_cause_keeps_its_error() {
    let source = "func now() -> Int { 1 }\nlet first = 1 / 0\nlet second = first + 1\n\
                  let third = [now(), first]\nlet fourth = [Int8.max + 1]\n";
    let checked = finch_sema::check_source("causes.finch", source);
    let parts: Vec<_> = (checked.diagnostics.diagnostics().iter())
        .map(|error| source.get(error.labels[0].span.range()).unwrap())
        .collect();
    assert_eq!(parts, ["1 / 0", "now()", "Int8.max + 1"]);
}
