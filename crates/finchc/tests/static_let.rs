//! `static let`, a constant that is read through its type.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package};

/// The same output from both profiles.
fn output(source: &str) -> String {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("constants.finch");
    std::fs::write(&input, source).expect("write testcase");
    let mut shown = Vec::new();
    for args in [&["run"][..], &["run", "--release"]] {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{source}\n{error}");
        shown.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert_eq!(shown[0], shown[1]);
    shown.remove(0)
}

fn accepted(source: &str) {
    let checked = finch_sema::check_source("constants.finch", source);
    let errors = checked.diagnostics.diagnostics();
    assert!(errors.is_empty(), "{source}\n{errors:#?}");
}

/// One error with `code` at `part`. Returns the message, labels and help.
fn refused(source: &str, code: &str, part: &str) -> String {
    let checked = finch_sema::check_source("constants.finch", source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = &errors[0];
    assert_eq!(
        error.code.map(|c| c.to_string()).as_deref(),
        Some(code),
        "{source}\n{errors:#?}"
    );
    let label = error.labels.first().expect("a label");
    assert_eq!(
        source.get(label.span.range()),
        Some(part),
        "{source}\n{error:#?}"
    );
    format!("{error:?}")
}

#[test]
fn a_constant_is_read_through_its_type() {
    let shown = output(
        r#"
struct Bird: Equatable, Debug { let name: String; let weight: Float64 = 0.1 }
impl Bird {
    /// The heaviest bird that flies.
    pub static let heaviest = Bird(name: "bustard", weight: 18.0)
    static let weight: Float64 = 0.5
    static let both = (Self.weight, Bird.heaviest)
    static func lighter(than other: Bird = Bird.heaviest) -> Bool { Self.weight < other.weight }
    func isHeaviest() -> Bool { self == Self.heaviest }
}
typealias Animal = Bird

enum Shade: Debug { case gray(Int); case plain }
impl Shade { static let usual: Self = .gray(limit); static let levels: UInt8 = 255 }
let limit = Shape.sides + 1

class Shape { var count: Int = Shape.sides }
impl Shape { static let sides = 4 }
actor Desk { var paper: Int = Desk.sheets }
impl Desk { static let sheets = 100; func left() -> Int { self.paper + Desk.sheets } }

struct Page<T> { let items: [T] }
impl<T: Send> Page<T> {
    static let size = 20
    static let first: T? = nil
    static let title: (String, T?) = ("page", nil)
    func full() -> Bool { self.items.count == Self.size }
}
typealias Names = Page<String>

struct Box { let size: Int = Page<Int>.size; let shade: Shade = Shade.usual }
enum Move { case go(Int = Shape.sides) }

func main() {
    let bird = Bird(name: "wren")
    print(f"{Bird.heaviest.name} {bird.weight} {Bird.weight} {Animal.weight} {Bird.both.1.weight}")
    print(f"{Bird.lighter()} {bird.isHeaviest()} {Bird.heaviest.isHeaviest()}")
    print(f"{Shade.usual!r} {Shade.levels} {limit} {Shape().count} {Desk().left()}")
    print(f"{Page<Int>.size} {Names.size} {Page<Int>.first == nil} {Names.title.0} {Page(items: [1]).full()}")
    print(f"{Box().size} {Box().shade!r}")
    let all = [Bird.heaviest, bird].map({ b in b.name.count + Shape.sides })
    print(f"{all!r}")
    match Move.go() { case .go(let n) => print(n) }
    // A local hides a type, as for every member.
    let Shape = bird
    print(Shape.weight)
}
"#,
    );
    assert_eq!(
        shown,
        "bustard 0.1 0.5 0.5 18\ntrue false true\nShade.gray(5) 255 5 4 200\n\
         20 20 true page false\n20 Shade.gray(5)\n[11, 8]\n4\n0.1\n"
    );
}

#[test]
fn a_constant_and_a_function_can_share_a_name_if_the_function_needs_an_argument() {
    let shown = output(
        r#"
struct Bird { let name: String }
trait Model {
    static func order(named name: String, among names: [String]) -> Int
    static func about(_ text: String = "x", of n: Int) -> Int { n }
}
impl Model for Bird {
    static func order(named name: String, among names: [String]) -> Int { names.count }
}
impl Bird {
    static let order = "order"
    static let about = "about"
    static let name = "name"
    static func name(of other: Bird) -> String { other.name }
}
func main() {
    print(f"{Bird.order} {Bird.order(named: "a", among: ["b"])}")
    print(f"{Bird.about} {Bird.about(of: 3)}")
    print(f"{Bird.name} {Bird.name(of: Bird(name: "wren"))}")
}
"#,
    );
    assert_eq!(shown, "order 1\nabout 3\nname wren\n");
}

#[test]
fn a_name_that_would_mislead_is_refused() {
    let own = |function: &str| {
        format!("struct Setting {{}}\nimpl Setting {{ static let key = 1; {function} }}")
    };
    for function in [
        "static func key() -> Int { 1 }",
        "static func key(_ n: Int = 1) -> Int { n }",
        "static func key(all n: Int...) -> Int { n.count }",
        "static func key<T>() -> Int { 1 }",
    ] {
        let text = refused(&own(function), "E0230", "static let key = 1");
        assert!(
            text.contains("choose another name for the constant, such as `settingKey`"),
            "{text}"
        );
    }
    // The type has this name already.
    let text = refused(
        &own("static func key() -> Int { 1 }; func settingKey() {}"),
        "E0230",
        "static let key = 1",
    );
    assert!(
        text.contains("\"choose another name for the constant\""),
        "{text}"
    );
    // A method is reached through a value.
    accepted(&own("func key() -> Int { 1 }"));
    accepted(&own("static func key(_ n: Int) -> Int { n }"));

    let text = refused(
        &own("static let key = \"a\""),
        "E0230",
        "static let key = \"a\"",
    );
    assert!(
        text.contains("duplicate declaration of `Setting.key`"),
        "{text}"
    );
    let text = refused(
        "enum Shade { case plain; case gray(Int) }\nimpl Shade { static let gray = 1 }",
        "E0230",
        "static let gray = 1",
    );
    assert!(
        text.contains("`static let gray` has the name of a case of `Shade`"),
        "{text}"
    );
    // A type has one namespace, whatever its arguments are.
    refused(
        "struct Page<T> { let items: [T] }\n\
         impl Page<Int> { static let size = 1 }\nimpl Page<Bool> { static let size = 2 }",
        "E0230",
        "static let size = 2",
    );
}

#[test]
fn a_function_of_a_trait_counts_too_and_the_message_names_the_trait() {
    for body in ["", " { 1 }"] {
        let implementation = if body.is_empty() {
            "static func key() -> Int { 2 }"
        } else {
            ""
        };
        let source = format!(
            "trait Model {{ static func key() -> Int{body} }}\nstruct Setting {{}}\n\
             impl Model for Setting {{ {implementation} }}\n\
             impl Setting {{ static let key = 1 }}"
        );
        let text = refused(&source, "E0230", "static let key = 1");
        assert!(text.contains("of trait `Model`"), "{text}");
        assert!(text.contains("such as `settingKey`"), "{text}");
    }
    accepted(
        "trait Model { static func key() -> Int }\nstruct Setting {}\nimpl Setting { static let key = 1 }",
    );
}

fn package(modules: &[(&str, &str)]) -> PackageInput {
    let mut input = PackageInput::single_file("main.finch", String::new());
    input.modules = modules
        .iter()
        .map(|(name, source)| ModuleInput {
            name: (*name).to_owned(),
            package_name: None,
            files: vec![(format!("{name}.finch"), (*source).to_owned())],
        })
        .collect();
    input.root_module_name = modules[0].0.to_owned();
    input
}

#[test]
fn another_module_can_add_the_function_later() {
    let birds = "pub struct Setting {}\nimpl Setting { pub static let key = 1 }";
    let main = "import birds\nimport models\nimpl models.Model for birds.Setting {}\n\
                func main() { print(birds.Setting.key) }";
    let check = |models: &str| {
        let input = package(&[("main", main), ("birds", birds), ("models", models)]);
        let checked = check_package(&input, SemaConfig::default());
        format!("{:?}", checked.diagnostics.diagnostics())
    };
    let before = check("pub trait Model { static func key(of n: Int) -> Int { n } }");
    assert_eq!(before, "[]");
    let after = check("pub trait Model { static func key() -> Int { 1 } }");
    assert!(after.contains("E0230"), "{after}");
    assert!(after.contains("of trait `Model`"), "{after}");
    assert!(after.contains("the constant is declared here"), "{after}");
}

#[test]
fn a_private_constant_stays_in_its_module() {
    let birds = "pub struct Bird {}\nimpl Bird { static let hidden = 1; pub static let shown = Bird.hidden }\n\
                 struct Secret {}\nimpl Secret { pub static let key = 1 }";
    for (body, error) in [
        ("print(birds.Bird.shown)", ""),
        ("print(birds.Bird.hidden)", "E0339"),
        ("print(birds.Secret.key)", "E0216"),
    ] {
        let main = format!("import birds\nfunc main() {{ {body} }}");
        let input = package(&[("main", &main), ("birds", birds)]);
        let checked = check_package(&input, SemaConfig::default());
        let errors = checked.diagnostics.diagnostics();
        assert_eq!(errors.len(), usize::from(!error.is_empty()), "{errors:?}");
        assert!(format!("{errors:?}").contains(error), "{errors:?}");
    }
}

#[test]
fn a_constant_stands_in_an_impl_and_is_read_without_parentheses() {
    let bird = "struct Bird {}\nimpl Bird { static let heaviest = 18 }\n";
    let with = |body: &str| format!("{bird}func main() {{ {body} }}");
    for (source, code, part, help) in [
        (
            with("print(Bird.heaviest())"),
            "E0358",
            "heaviest",
            "write `Bird.heaviest` without parentheses",
        ),
        (
            "enum Shade { case plain }\nimpl Shade { static let usual = Shade.plain }\n\
             func main() { let _: Shade = .usual }"
                .into(),
            "E0352",
            ".usual",
            "write `Shade.usual`",
        ),
        (
            "trait T {}\nstruct Bird {}\nimpl T for Bird { static let a = 1 }".into(),
            "E0120",
            "let",
            "put `static let` in `impl Bird`",
        ),
        (
            "struct Bird {}\nimpl Bird { static var a = 1 }".into(),
            "E0100",
            "var",
            "use `static let` for a constant",
        ),
        (
            "struct Bird { static let a = 1 }".into(),
            "E0100",
            "static",
            "in an `impl` of this type",
        ),
        (
            "struct Page<T> { let items: [T] }\nimpl<T> Page<T> { static let size = 1 }\n\
             func main() { print(Page.size) }"
                .into(),
            "E0367",
            "Page",
            "supply the type arguments",
        ),
        (
            "import sync\nstruct Bird {}\nimpl Bird { static let seen = Atomic(0) }".into(),
            "E0405",
            "Atomic(0)",
            "declare the atomic with a module-level `let`",
        ),
        (
            "class Nest {}\nimpl Nest { static let first = Nest() }".into(),
            "E0405",
            "Nest()",
            "a constant cannot hold an object",
        ),
        (
            "class Nest { var eggs: Int = 0 }\nimpl Nest { static let first = Nest() }".into(),
            "E0403",
            "static let first = Nest()",
            "cannot live in a constant",
        ),
        (
            "struct Page<T> { let items: [T] }\nimpl<T> Page<T> { static let first: T? = nil }"
                .into(),
            "E0403",
            "static let first: T? = nil",
            "must be `Send`",
        ),
    ] {
        let text = refused(&source, code, part);
        assert!(text.contains(help), "{text}");
    }
}

#[test]
fn a_constant_cannot_need_itself() {
    for (source, part) in [
        (
            "struct A {}\nimpl A { static let x = B.y }\nstruct B {}\nimpl B { static let y = A.x }",
            "A.x",
        ),
        (
            "struct A {}\nimpl A { static let x: Int = Self.y; static let y: Int = A.x }",
            "A.x",
        ),
        (
            "struct A { let n: Int = A.x.n }\nimpl A { static let x: A = A() }",
            "A.x",
        ),
        (
            "let top: Int = A.x\nstruct A {}\nimpl A { static let x: Int = top }",
            "top",
        ),
    ] {
        refused(source, "E0302", part);
    }
}
