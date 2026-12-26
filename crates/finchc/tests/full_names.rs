//! A type and its traits can share the name of a function. The labels tell
//! which one a call means, for static functions as for methods.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package};
use std::process::Command;
use std::time::Duration;

#[test]
fn a_static_call_finds_the_function_with_its_full_name() {
    let source = r#"trait Model {
    static func title() -> String
    static func order(named name: String) -> String { f"{Self.title()} by {name}" }
    static func make(count: Int) -> String
}
trait Ranked {
    static func order(rank: Int) -> String { f"rank {rank}" }
    static func scale(_ n: Int, by m: Int = 2) -> Int { n * m }
}
struct Bird { let weight: Int }
impl Bird {
    static func order() -> String { "own" }
    static func make() -> String { Self.make(count: 2) + Self.order() + Self.order(named: "x") }
}
impl Model for Bird {
    static func title() -> String { "birds" }
    static func make(count: Int) -> String { f"made {count} " }
}
impl Ranked for Bird {}
class Box<T> { let item: T }
impl<T> Box<T> { static func order(_ item: T) -> Box<T> { Box(item: item) } }
impl<T> Model for Box<T> {
    static func title() -> String { "box" }
    static func make(count: Int) -> String { Self.order(named: "self") }
}
enum Kind { case a
    case b }
impl Kind { static func order() -> Int { 1 } }
impl Ranked for Kind {}
func all<M: Model & Ranked>(_ m: M) -> String { M.order(named: "g") + M.order(rank: 3) }
trait Words {
    static func fromUtf8(words: Int) -> Int { words }
    func prefix(words: Int) -> Int { words + 1 }
    static func order(words: Int) -> Int { words + 2 }
}
impl Words for String {}
impl Words for Int {}
typealias Same = Bird
func main() {
    print(Bird.order()); print(Bird.order(named: "w")); print(Bird.order(rank: 1))
    print(Bird.make()); print(Bird.make(count: 1)); print(Bird.scale(4)); print(Bird.scale(4, by: 5))
    print(Box<Int>.order(4).item); print(Box.order("s").item); print(Box<Int>.order(named: "n")); print(Box<Int>.make(count: 1))
    print(Kind.order()); print(Kind.order(rank: 9))
    print(all(Bird(weight: 1))); print(Same.order(named: "alias"))
    print(String.fromUtf8(words: 1)); print("abc".prefix(words: 2)); print("abc".prefix(2)); print(String.order(words: 1))
    print(Int.order(words: 1))
}
"#;
    let expected = "\
own\n\
birds by w\n\
rank 1\n\
made 2 ownbirds by x\n\
made 1 \n\
8\n\
20\n\
4\n\
s\n\
box by n\n\
box by self\n\
1\n\
rank 9\n\
birds by grank 3\n\
birds by alias\n\
1\n\
3\n\
ab\n\
3\n\
3\n";
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile("full_names", source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}

/// The type and its trait stand in one module and the calls in another.
fn errors(calls: &str) -> Vec<(String, String)> {
    let shared = r#"pub trait Model {
    static func order(named name: String) -> String { name }
    func show(named name: String) -> String { name }
}
pub trait Ranked {
    static func order(rank: Int) -> Int { rank }
    static func order(named name: String) -> String { name }
}
pub struct Bird { pub let weight: Int }
impl Bird {
    pub static func order() -> String { "own" }
    static func hidden() -> String { "own" }
    pub func show() -> String { "own" }
}
impl Model for Bird {}
pub struct Fish { pub let weight: Int }
impl Model for Fish {}
impl Ranked for Fish {}
"#;
    let main = format!(
        "import zoo
trait Sized {{
    static func zero(at n: Int) -> Int {{ n }}
    func prefix(at n: Int) -> Int {{ n }}
}}
impl Sized for Int {{}}
impl Sized for String {{}}
func go<M: zoo.Model>(_ m: M) {{ {} }}
func main() {{
    let bird = zoo.Bird(weight: 1)
    let fish = zoo.Fish(weight: 1)
    go(bird)
    go(fish)
    {calls}
}}
",
        if calls.is_empty() {
            "print(M.order(by: \"x\"))"
        } else {
            "_ = m"
        }
    );
    let module = |name: &str, text: &str| ModuleInput {
        name: name.to_string(),
        package_name: None,
        files: vec![(format!("{name}.finch"), text.to_string())],
    };
    let checked = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "app".to_string(),
            modules: vec![module("zoo", shared), module("app", &main)],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    checked
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            (
                d.code.expect("code").as_str().to_string(),
                d.message.clone(),
            )
        })
        .collect()
}

#[test]
fn an_unknown_label_lists_every_full_name() {
    let accepted = "print(zoo.Bird.order()); print(zoo.Bird.order(named: \"x\"))
    print(bird.show()); print(bird.show(named: \"x\")); print(zoo.Fish.order(rank: 1))
    print(Int.zero(at: 1)); print(\"abc\".prefix(at: 1)); print(\"abc\".prefix(1))";
    assert_eq!(errors(accepted), []);
    for (call, code, message) in [
        ("", "E0236", "expected argument label `named:`, found `by:`"),
        (
            "print(zoo.Bird.order(by: 1))",
            "E0236",
            "expected order() or order(named:), found `order(by:)`",
        ),
        (
            "print(bird.show(by: 1))",
            "E0236",
            "expected show() or show(named:), found `show(by:)`",
        ),
        (
            "print(fish.show())",
            "E0236",
            "expected show(named:), found `show()`",
        ),
        (
            "print(zoo.Fish.order())",
            "E0236",
            "expected order(named:) or order(rank:), found `order()`",
        ),
        (
            "print(Int.zero(by: 1))",
            "E0236",
            "expected argument label `at:`, found `by:`",
        ),
        (
            "print(\"abc\".prefix(by: 1))",
            "E0236",
            "expected prefix(_:) or prefix(at:), found `prefix(by:)`",
        ),
        // The same full name in two traits stays ambiguous.
        (
            "print(zoo.Fish.order(named: \"x\"))",
            "E0278",
            "`order(named:)`",
        ),
        ("print(zoo.Bird.hidden())", "E0234", "is private"),
        (
            "print(zoo.Bird.missing())",
            "E0358",
            "has no static method or case `missing`",
        ),
    ] {
        let found = errors(call);
        assert!(
            found.len() == 1 && found[0].0 == code && found[0].1.contains(message),
            "{call}: {found:#?}"
        );
    }
}
