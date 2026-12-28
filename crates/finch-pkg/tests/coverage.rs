//! `finch test --coverage` as a person uses it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fmt::Write as _;
use std::path::Path;

use support::{Ran, package, write as write_files};
use tempfile::TempDir;

fn finch(dir: &Path, args: &[&str]) -> Ran {
    support::finch(dir, "test", args)
}

/// What comes after the results of the tests.
fn list(ran: &Ran) -> &str {
    support::after_tests(ran)
}

/// One form of code that has places.
struct Form {
    code: &'static str,
    /// Comes to some of its places.
    some: &'static str,
    /// Comes to the others.
    rest: &'static str,
    /// The entries without `rest`, each after its line in `code`.
    entries: &'static [(u32, &'static str)],
}

const FORMS: &[Form] = &[
    Form {
        code: "pub func free(_ a: Int) -> Int { a }",
        some: "",
        rest: "_ = app.free(1)",
        entries: &[(1, "func free|no test calls it")],
    },
    Form {
        code: "pub struct Point: Debug, Equatable {
    pub let x: Int
    pub var double: Int { self.x * 2 }
}

impl Point {
    pub init() { self.x = 1 }
    pub init(half: Int) { self.x = half * 2 }
    pub func moved(by step: Int = 2) -> Int { self.x + step }
}",
        some: "_ = app.Point()",
        rest: "_ = app.Point(half: 2).double\n    _ = app.Point(half: 2).moved()",
        entries: &[
            (3, "var Point.double|no test calls it"),
            (8, "init of Point|no test calls it"),
            (9, "func Point.moved|no test calls it"),
        ],
    },
    Form {
        code: "pub trait Named {
    func name() -> String { \"none\" }
    func long() -> String { \"a long \" + self.name() }
}
struct Dog { let a: Int = 1 }
struct Cat { let a: Int = 1 }
impl Named for Dog {}
impl Named for Cat { func name() -> String { \"cat\" } }
pub func nameOf<T: Named>(_ value: T, _ isLong: Bool) -> String {
    if isLong { value.long() } else { value.name() }
}
pub func dog() -> String { nameOf(Dog(), true) }
pub func cat() -> String { nameOf(Cat(), false) }",
        some: "_ = app.cat()",
        rest: "_ = app.dog()",
        entries: &[
            (2, "func Named.name|no test calls it"),
            (3, "func Named.long|no test calls it"),
            (10, "`if isLong`|never runs"),
            (12, "func dog|no test calls it"),
        ],
    },
    Form {
        code: "pub func branches(_ a: Int) -> Int {
    if a > 10 { return 1 }
    if a > 5 { print(1) } else if a > 3 { print(2) } else { print(3) }
    return if a == 0 { 1 } else { 2 }
}",
        some: "_ = app.branches(0)",
        rest: "_ = [1, 4, 6, 11].map { a in app.branches(a) }",
        entries: &[
            (2, "`if a > 10`|never runs"),
            (3, "`if a > 5`|never runs"),
            (3, "`if a > 3`|never runs"),
            (4, "else of `if a == 0`|never runs"),
        ],
    },
    Form {
        code: "pub func past(_ a: Int) -> Int {
    if a > 10 { print(1) }
    if a > 11 { return 1 }
    print(2)
    return 3
}",
        some: "_ = app.past(12)",
        rest: "_ = app.past(1)",
        entries: &[
            (2, "`if a > 10`|the condition is always true"),
            (4, "-5 `if a > 11`|the condition is always true"),
        ],
    },
    Form {
        code: "pub func guards(_ a: Int?, _ b: Int?) -> Int {
    guard let first = a else { return 0 }
    guard let second = b else { return 1 }
    return first + second
}",
        some: "_ = app.guards(nil, .some(2))",
        rest: "_ = app.guards(.some(1), nil)\n    _ = app.guards(.some(1), .some(2))",
        entries: &[(3, "-4 code after `guard let first = a`|never runs")],
    },
    Form {
        code: "pub enum Shape: Debug { case line(Int); case dot }
pub func arms(_ shape: Shape) -> Int {
    match shape {
        case .line(let size) if size > 1 || size == 0 => {
            print(size)
            return size
        }
        case .line(_) => 1
        case .dot => { 2 }
    }
}",
        some: "_ = app.arms(.line(2))",
        rest: "_ = app.arms(.line(1))\n    _ = app.arms(.dot)",
        entries: &[
            (4, "`size > 1 || ...`|the left side is always true"),
            (8, "`case .line(_)`|never runs"),
            (9, "`case .dot`|never runs"),
        ],
    },
    Form {
        code: "pub func loops(_ a: Int) -> Int {
    var sum = 0
    for i in 0..<a { sum = sum + i }
    while sum > 5 { sum = sum - 1 }
    while true {
        sum = sum + 1
        if sum > 3 { break }
    }
    return sum
}",
        some: "_ = app.loops(0)",
        rest: "_ = app.loops(9)",
        entries: &[
            (3, "`for i in 0..<a`|never runs"),
            (4, "`while sum > 5`|never runs"),
        ],
    },
    Form {
        code: "pub func operators(_ a: Bool, _ b: Bool, _ c: Int?) -> Int {
    let both = a && b
    let one = a || b
    let value = c ?? 7
    return if both && one { value } else { 1 }
}",
        some: "_ = app.operators(false, true, .some(1))",
        rest: "_ = app.operators(true, true, nil)",
        entries: &[
            (2, "`a && ...`|the left side is always false"),
            (4, "`c ?? ...`|always has a value"),
            (5, "`both && ...`|the left side is always false"),
        ],
    },
    Form {
        code: "pub struct User: Debug { pub let name: String? = nil }
impl User { pub func age(in year: Int) -> Int { year } }
pub func chains(_ user: User?, _ year: Int?) -> Int? {
    let name = user?.name
    let age = user?.age(in: year ?? 2)
    return if name == nil { age } else { nil }
}",
        some: "_ = app.chains(.some(app.User(name: .some(\"a\"))), .some(1))",
        rest: "_ = app.chains(nil, nil)\n    _ = app.chains(.some(app.User()), nil)",
        entries: &[
            (4, "`user?.name`|always has a value"),
            (5, "`year ?? ...`|always has a value"),
            (5, "`user?.age`|always has a value"),
            (6, "`if name == nil`|never runs"),
        ],
    },
    Form {
        code: "pub func skips(_ user: User?) -> Int? { user?.age(in: 1) }",
        some: "_ = app.skips(nil)",
        rest: "_ = app.skips(.some(app.User()))",
        entries: &[(1, "`user?.age`|is always `nil`")],
    },
    Form {
        code: "pub func small(_ a: Int) -> Result<Int, String> {
    if a < 9 { .ok(a) } else { .err(\"large\") }
}
pub func fails(_ a: Int, _ b: Int) -> Result<Int, String> {
    let first = small(a)?
    let sum = first + small(b)?
    return .ok(sum)
}
pub func both(_ a: Int, _ b: Int) -> Result<Int, String> {
    par let one = small(a)?
    par let two = (small(b))?
    return .ok(one + two)
}",
        some: "_ = app.fails(1, 2)\n    _ = app.both(1, 2)",
        rest: "_ = app.fails(1, 10)\n    _ = app.fails(10, 1)
    _ = app.both(1, 10)\n    _ = app.both(10, 1)",
        entries: &[
            (5, "`small(a)?`|never fails"),
            (6, "`small(b)?`|never fails"),
            (10, "`small(a)?`|never fails"),
            (11, "`(small(b))?`|never fails"),
        ],
    },
    Form {
        code: "pub func early(_ a: Int) -> Result<Int, String> {
    let value = small(a)?
    print(value)
    return .ok(value)
}",
        some: "_ = app.early(10)",
        rest: "_ = app.early(1)",
        entries: &[(3, "-4 code after `let value = small(a)?`|never runs")],
    },
    Form {
        code: "pub func closures(_ numbers: [Int]) -> [Int] {
    let more = { (a: Int) -> Int in if a > 1 { a } else { 0 } }
    return numbers.map { a in more(a) }
}",
        some: "_ = app.closures([])",
        rest: "_ = app.closures([1, 2])",
        entries: &[
            (
                2,
                "closure `{ (a: Int) -> Int in i ... > 1 { a } else { 0 } }`|never runs",
            ),
            (3, "closure `{ a in more(a) }`|never runs"),
        ],
    },
    Form {
        code: "class Held { let a: Int = 1 }
impl Held { init() {} }
impl Drop for Held { func drop() { _ = self.a == 1 } }
pub func holds(_ isKept: Bool) {
    if isKept { _ = Held() }
}",
        some: "app.holds(false)",
        rest: "app.holds(true)",
        entries: &[
            (2, "init of Held|no test calls it"),
            (3, "func Held.drop|no test calls it"),
            (5, "`if isKept`|never runs"),
        ],
    },
];

/// The library of all forms, the tests of it and the list that they get.
fn forms(with_rest: bool) -> (String, String, String) {
    let (mut code, mut tests, mut list) = (String::new(), String::from("import app\n"), Vec::new());
    for (number, form) in FORMS.iter().enumerate() {
        let before = u32::try_from(code.lines().count()).unwrap();
        for (line, entry) in form.entries {
            let line = before + line;
            let (lines, entry) = match entry.strip_prefix('-') {
                Some(entry) => {
                    let (last, entry) = entry.split_once(' ').unwrap();
                    let last = before + last.parse::<u32>().unwrap();
                    (format!("{line}-{last}"), entry)
                }
                None => (line.to_string(), *entry),
            };
            let (name, why) = entry.rsplit_once('|').unwrap();
            list.push(format!("{lines} {name} {why}"));
        }
        code.push_str(form.code);
        code.push_str("\n\n");
        let rest = if with_rest { form.rest } else { "" };
        write!(
            tests,
            "\n@Test\nfunc form{number}() {{\n    {}\n    {rest}\n}}\n",
            form.some
        )
        .unwrap();
    }
    (code, tests, list.join("\n"))
}

/// Each line of a list with single spaces.
fn squeezed(list: &str) -> String {
    let lines = list.lines().filter(|line| line.starts_with("  "));
    let lines = lines.map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "));
    lines.collect::<Vec<_>>().join("\n")
}

#[test]
fn every_form_with_places_is_listed_until_a_test_reaches_them() {
    for with_rest in [false, true] {
        let (code, tests, expected) = forms(with_rest);
        let app = package(&[("src/lib.finch", &code), ("tests/forms.finch", &tests)]);
        for profile in [
            &["--coverage", "-v"][..],
            &["--coverage", "-v", "--release"],
        ] {
            let ran = finch(app.path(), profile);
            assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
            if with_rest {
                let all = list(&ran).contains("\napp: tests reach all of ");
                assert!(all, "{profile:?}\n{}", list(&ran));
            } else {
                assert_eq!(squeezed(list(&ran)), expected, "{profile:?}");
            }
        }
    }
}

/// `??` and `?.` with a value in every test are counted in one line.
#[test]
fn a_value_that_is_never_missing_is_only_counted() {
    let code = "pub struct User { pub let age: Int = 1 }
pub func age(_ user: User?, _ other: Int?) -> Int { user?.age ?? other ?? 3 }
pub func isOld(_ age: Int) -> Bool { age > 70 && age < 200 }
";
    let test = |more: &str| {
        format!(
            "import app\n@Test\nfunc ages() {{\n    #expect(app.age(.some(app.User()), nil) == 1)\n{more}\n}}\n"
        )
    };
    let (old, young) = ("    #expect(app.isOld(80))", "    #expect(!app.isOld(8))");
    let deny = &["--coverage", "--deny-untested"][..];

    let app = package(&[("src/lib.finch", code), ("tests/a.finch", &test(old))]);
    let ran = finch(app.path(), deny);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let total =
        "app: 0 places that no test reaches, of 7\napp: in 2 more places a value is never missing";
    assert_eq!(list(&ran), format!("{total}, listed with -v\n"));

    // With `-v` they have entries, and still nothing fails.
    let ran = finch(app.path(), &[deny, &["-v"]].concat());
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(
        squeezed(list(&ran)),
        "2 `user?.age` always has a value\n2 `user?.age ?? ...` always has a value"
    );
    assert!(
        list(&ran).ends_with(&format!("\n\n{total}\n")),
        "{}",
        list(&ran)
    );

    // An entry of another kind fails as before.
    write_files(app.path(), &[("tests/a.finch", &test(young))]);
    let ran = finch(app.path(), deny);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(
        list(&ran).contains("app: 1 place that no test reaches, of 7\napp: in 2 more places"),
        "{}",
        list(&ran)
    );
}

/// Many places that one test could reach together are one line.
#[test]
fn the_calls_of_a_function_and_neighbours_of_a_match_share_a_line() {
    let code = "pub enum Kind { case a; case b; case c; case d; case e(Int); case f }
pub func name(_ kind: Kind) -> String {
    match kind {
        case .a => \"a\"
        case .b => \"b\"
        case .c => \"c\"
        // finch-coverage: allow(untested)
        case .d => \"d\"
        case .e(let n) if n > 1 => \"e\"
        case .e(_) => \"few\"
        case .f => \"f\"
    }
}
func small(_ a: Int) -> Result<Int, String> {
    if a < 9 { .ok(a) } else { .err(\"large\") }
}
pub func several(_ a: Int) -> Result<Int, String> {
    let first = small(a)?
    let second = small(a).mapError { e in \"second: \" + e }?
    let more = [a].map { a in small(a).mapError { e in \"third: \" + e } }
    return .ok(first + second + more.count)
}
pub func one(_ a: Int) -> Result<Int, String> { small(a).mapError { e in e + \"!\" } }
";
    let tests = "import app
@Test func runs() { _ = app.name(.a); _ = app.name(.e(2)); _ = app.several(1); _ = app.one(1) }
";
    let app = package(&[("src/lib.finch", code), ("tests/all.finch", tests)]);
    let ran = finch(app.path(), &["--coverage"]);
    let lines = [
        "5-6 `case .b` to `case .c` 2 cases never run",
        "10-11 `case .e(_)` to `case .f` 2 cases never run",
        "15 else of `if a < 9` never runs",
        "18-20 func several 3 calls never fail",
        "23 `small(a)` never fails",
    ];
    assert_eq!(squeezed(list(&ran)), lines.join("\n"), "{}", ran.err);
    let each = finch(app.path(), &["--coverage", "-v"]);
    let lines = [
        "5 `case .b` never runs",
        "6 `case .c` never runs",
        "10 `case .e(_)` never runs",
        "11 `case .f` never runs",
        "15 else of `if a < 9` never runs",
        "18 `small(a)?` never fails",
        "19 `small(a)` never fails",
        "20 `small(a)` never fails",
        "23 `small(a)` never fails",
    ];
    assert_eq!(squeezed(list(&each)), lines.join("\n"));
}

const PORTS: &str = "import codec
pub func isPort(_ number: Int) -> Bool { number > 0 && number < 65536 }
pub func unused(_ number: Int) -> Int {
    if number > 7 { 1 } else { 2 }
}

// Only a server with a full disk comes here.
// finch-coverage: allow(untested)
pub func onFullDisk() -> Int { if isPort(1) { 3 } else { 4 } }

pub func name(_ port: Int) -> String {
    match port {
        case 80 => \"http\"
        // finch-coverage: allow(untested)
        case 81 => \"other\"
        case _ => \"unknown\"
    }
}

pub struct Port: Debug, Equatable, Encode, Decode { pub let number: Int }

@Test
func portsHaveLimits() { #expect(!isPort(0)) }

@Test
func eighty() { if name(80) != \"http\" { #expect(false) } }
";

const REST: [(&str, &str); 4] = [
    (
        "src/more/half.finch",
        "pub func half(_ a: Int) -> Int { a / 2 }\n",
    ),
    (
        "src/lib_tests.finch",
        "func helper(_ a: Int) -> Int { if a > 1 { 1 } else { 2 } }
@Test
func helps() { #expect(isPort(helper(1))) }
",
    ),
    ("src/bin/tool.finch", "func main() { print(1) }\n"),
    (
        "tests/ports.finch",
        "import app
@Test
func unknown() { #expect(app.name(5) == \"unknown\") }
",
    ),
];

fn ports() -> TempDir {
    package(&[&[("src/lib.finch", PORTS)], &REST[..]].concat())
}

#[test]
fn tests_of_two_files_never_meet() {
    let app = support::files_that_must_not_meet();
    let ran = finch(app.path(), &["--coverage", "--jobs=8"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert!(
        list(&ran).starts_with("app: tests reach all of "),
        "{}",
        list(&ran)
    );
}

#[test]
fn a_list_names_all_code_of_the_package_that_no_test_reaches() {
    let app = ports();
    let ran = finch(app.path(), &["--coverage", "--jobs", "1"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let all = "src/bin/tool.finch
  1  func main  no test calls it
src/lib.finch
  3-5  func unused  no test calls it
src/more/half.finch
  1  func half  no test calls it

app: 3 places that no test reaches, of 14, and 2 allowed
";
    assert_eq!(list(&ran), all);

    let again = finch(app.path(), &["--coverage", "--jobs", "9"]);
    assert_eq!(list(&again), all);
    assert!(!again.err.contains("Compiling"), "{}", again.err);

    let shares = finch(app.path(), &["--coverage", "-v"]);
    for line in ["src/bin/tool.finch: 0 of 1\n", "src/lib.finch: 5 of 12\n"] {
        assert!(list(&shares).contains(line), "{}", list(&shares));
    }

    // No other build changes.
    let plain = finch(app.path(), &[]);
    assert_eq!(list(&plain), "");
}

#[test]
fn names_and_suites_choose_the_tests_and_what_is_listed() {
    let app = ports();
    let one = finch(app.path(), &["--coverage", "eighty"]);
    assert_eq!(
        list(&one),
        "src/bin/tool.finch
  1  func main  no test calls it
src/lib.finch
  2    func isPort  no test calls it
  3-5  func unused  no test calls it
  16   `case _`     never runs
src/more/half.finch
  1  func half  no test calls it

app: 5 places that no test reaches, of 14, and 2 allowed
"
    );
    // Somebody who names a part of the package asks about that part.
    let library = finch(app.path(), &["--coverage", "--lib"]);
    assert!(!list(&library).contains("tool"), "{}", list(&library));
    assert!(list(&library).contains("`case _`"), "{}", list(&library));
    let test = finch(app.path(), &["--coverage", "--test", "ports"]);
    assert!(!list(&test).contains("`case _`"), "{}", list(&test));
    assert!(list(&test).contains("`case 80`"), "{}", list(&test));
}

#[test]
fn a_test_that_ends_in_another_way_keeps_its_places() {
    let code = "import process
import tasks
import time

pub func traps(_ a: Int) -> Int {
    if a > 1 { return [1][a] }
    return 1
}

pub func isKilled(_ a: Int) -> Int {
    if a > 1 { _ = process.shell(\"kill -9 $PPID\") }
    return 1
}

pub func waits(_ a: Int) {
    if a > 1 { tasks.sleep(time.Duration.seconds(30)) }
}

pub func spins(_ a: Int) -> Int {
    var sum = 0
    while a > 1 { sum = sum &+ a }
    return sum
}

@Test
func trap() { _ = traps(2) }

@Test
func kill() { _ = isKilled(2) }

@Test(limit: .milliseconds(50))
func wait() { waits(2) }

@Test(limit: .milliseconds(50))
func spin() { _ = spins(2) }
";
    let app = package(&[("src/lib.finch", code)]);
    for profile in [&["--coverage"][..], &["--coverage", "--release"]] {
        let ran = finch(app.path(), profile);
        assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
        let end = "src/lib.finch
  7   `if a > 1`  the condition is always true
  11  `if a > 1`  the condition is always true
  16  `if a > 1`  the condition is always true

app: 3 places that no test reaches, of 11
4 tests failed and may have stopped early, so the list can have too many entries
";
        assert!(ran.out.ends_with(end), "{}{}", ran.out, ran.err);
    }
}

#[test]
fn each_package_of_a_workspace_has_its_own_list() {
    let library = "pub func one(_ a: Int) -> Int { if a > 1 { 1 } else { 2 } }\n";
    let other = "import app
pub func two() -> Int { app.one(5) }
@Test
func twoIsOne() { #expect(two() == 1) }
";
    let folder = TempDir::new().unwrap();
    let files = [
        (
            "finch.toml",
            "[workspace]\nmembers = [\"app\", \"other\"]\n",
        ),
        (
            "app/finch.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
        ("app/src/lib.finch", library),
        (
            "other/finch.toml",
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\n
[dependencies]\napp = { path = \"../app\" }\n",
        ),
        ("other/src/lib.finch", other),
    ];
    write_files(folder.path(), &files);
    let ran = finch(folder.path(), &["--coverage", "--workspace"]);
    assert!(
        ran.out.ends_with(
            "app/src/lib.finch
  1  func one  no test calls it

app: 1 place that no test reaches, of 3
other: tests reach all of 1 place
"
        ),
        "{}{}",
        ran.out,
        ran.err
    );
}

/// A test that draws values runs in several processes, and all of them count.
#[test]
fn every_try_of_a_test_with_drawn_values_counts() {
    let code = "import testing
pub func size(_ a: Int) -> Int {
    if a > 50 { 2 } else { 1 }
}
@Test
func anySize(draw: testing.Draw) { #expect(size(draw.int(in: 0...99)) > 0) }
";
    let app = package(&[("src/lib.finch", code)]);
    let ran = finch(app.path(), &["--coverage"]);
    let all = "app: tests reach all of 3 places\n";
    assert_eq!(list(&ran), all, "{}{}", ran.out, ran.err);
}

#[test]
fn an_lcov_file_has_the_tests_of_each_line_function_and_branch() {
    let code = "pub func size(_ a: Int) -> Int {
    if a > 9 && a < 99 {
        return 1
    }
    let b = a
    return b
}

pub func size(of a: Int) -> Int {
    return if a > 1 { 2 } else { 3 }
}

@Test
func one() { #expect(size(1) == 1) }

@Test
func two() { #expect(size(100) == 100) }
"
    .replace("size(1) == 1", "size(1) == 1 && size(1) == 1");
    let app = package(&[("src/lib.finch", &code)]);
    let ran = finch(app.path(), &["--coverage", "--lcov", "out/app.info"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let written = app.path().join("out/app.info");
    assert_eq!(
        std::fs::read_to_string(&written).unwrap(),
        "TN:
SF:src/lib.finch
FN:1,func size
FN:9,func size in line 9
FNDA:2,func size
FNDA:0,func size in line 9
FNF:2
FNH:1
BRDA:2,2,0,1
BRDA:2,3,0,0
BRDA:2,3,1,2
BRDA:10,5,0,-
BRDA:10,5,1,-
BRF:5
BRH:2
DA:1,2
DA:2,2
DA:3,0
DA:5,2
DA:6,2
DA:9,0
DA:10,0
LF:7
LH:4
end_of_record
"
    );
    // The program itself, where a machine has it.
    let mut lcov = std::process::Command::new("lcov");
    if let Ok(read) = lcov.arg("--summary").arg(&written).output() {
        let text = String::from_utf8_lossy(&read.stdout).into_owned();
        let error = String::from_utf8_lossy(&read.stderr);
        assert!(read.status.success(), "{text}{error}");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains("(4 of 7 lines)"), "{text}");
        assert!(text.contains("(1 of 2 functions)"), "{text}");
    }
}
