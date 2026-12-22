//! `Self.method()` resolves through the implementing type. A `match` or `if`
//! whose value nothing reads can mix the types of its branches.

use std::process::Command;
use std::time::Duration;

#[allow(clippy::expect_used, clippy::panic)]
pub mod common;

fn check_both(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "{name} release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name} release={release}"
        );
    }
}

#[test]
fn self_calls_use_the_implementing_type() {
    let source = r#"trait Model {
    static func table() -> String
    static func made(_ n: Int) -> Self
    static func label() -> String { "table " + Self.table() }
    static func again() -> String { Self.label() + "!" }
    func mine() -> String { Self.table() }
    static func default() -> Self { Self.made(7) }
}
func label<M: Model>(_ m: M) -> String { M.label() + M.again() + m.mine() }
struct Bird { let n: Int }
impl Model for Bird {
    static func table() -> String { "birds" }
    static func made(_ n: Int) -> Bird { Bird(n: n) }
}
impl Model for Int {
    static func table() -> String { "ints" }
    static func made(_ n: Int) -> Int { n }
}
struct Box<T> { let v: T }
impl<T> Box<T> {
    static func of(_ v: T) -> Box<T> { Box(v: v) }
    func twin() -> Box<T> { Self.of(self.v) }
}
enum Kind: Debug { case a(Int)
 case b }
impl Kind { static func first() -> Kind { Self.a(1) } }
impl Bird {
    static func two() -> String { Self.table() }
    func three() -> String { let f = { () -> String in Self.table() }
        return f() }
}
actor Counter { var n: Int = 0 }
impl Counter { static func start() -> Int { 5 }
  func go() -> Int { self.n += Self.start()
   return self.n } }
func main() {
    print(label(Bird(n: 1)))
    print(label(3))
    print(Bird.two() + Bird(n: 1).three())
    print(Bird.default().n)
    print(Box(v: "x").twin().v)
    print(f"{Kind.first()!r}")
    print(Counter().go())
}
"#;
    let expected =
        "table birdstable birds!birds\ntable intstable ints!ints\nbirdsbirds\n7\nx\nKind.a(1)\n5\n";
    check_both("self_calls", source, expected);
}

#[test]
fn ignored_branches_can_have_different_types() {
    let source = r#"
class Log { var text: String = "" }
impl Log {
    func add(_ part: String) -> Log {
        self.text = self.text + part
        return self
    }
}

func fails() -> Result<Int, String> { .err("no") }

// The value of a last statement in a `Void` function is ignored too.
func last(_ log: Log, _ n: Int) {
    match n {
        case 0 => log.add("a")
        case 1 => { if n == 1 { log.add("b") } else { print("never") } }
        case 2 => { match log.text { case "" => 1  case _ => log.add("c") } }
        case 3 => {
            _ = log.add("d")
            n + 1
        }
        case _ => {}
    }
}

func count(_ log: Log) -> Int {
    for n in 0..<3 {
        match n {
            case 0 => { log.add("e") }
            case 1 => { continue }
            case _ => print("loop")
        }
    }
    if log.text.isEmpty { 3 } else { print("filled") }
    match log.text.count {
        case 0 => fails()
        case _ => .ok(1)
    }
    match log.text.count {
        case 0 => 1
        case _ => { return log.text.count }
    }
}

func main() {
    let log = Log()
    for n in 0..<5 { last(log, n) }
    print(count(log))
    let each = { (n: Int) -> Void in match n { case 0 => 1  case _ => log.add("f") } }
    each(1)
    print(log.text)
}
"#;
    check_both("ignored_branches", source, "loop\nfilled\n5\nabcdef\n");
}

#[test]
#[allow(clippy::expect_used)]
fn values_that_are_read_still_need_one_type() {
    for (source, code, message, at) in [
        (
            "func main() {\n    let n = match 1 { case 0 => 1  case _ => \"a\" }\n    print(n)\n}\n",
            "E0371",
            "match arm",
            ":2:46",
        ),
        (
            "func f(_ n: Int) -> Int {\n    match n { case 0 => 1  case _ => {} }\n}\nfunc main() { print(f(1)) }\n",
            "E0371",
            "match arm",
            ":2:38",
        ),
        (
            "trait T { static func a() -> Int { Self.b() } }\nfunc main() {}\n",
            "E0358",
            "`Self` has no static method `b`",
            ":1:41",
        ),
        (
            "func main() { print(Self.b()) }\n",
            "E0359",
            "`Self` is only available in a method",
            ":1:21",
        ),
        (
            "enum F { case a(Int) }\nimpl F { static func on(_ n: Int) -> F { .a(n) } }\nfunc use(_ f: F) {}\nfunc main() { use(.on(1)) }\n",
            "E0352",
            "write `F.on(...)`",
            ":4:19",
        ),
    ] {
        let dir = tempfile::tempdir().expect("make a directory");
        let file = dir.path().join("rejected.finch");
        std::fs::write(&file, source).expect("write source");
        let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("check")
            .arg(&file)
            .output()
            .expect("run finchc");
        assert!(!out.status.success(), "accepted {source}");
        let error = String::from_utf8_lossy(&out.stderr);
        for part in [code, message, at] {
            assert!(error.contains(part), "missing {part}: {error}");
        }
    }
}
