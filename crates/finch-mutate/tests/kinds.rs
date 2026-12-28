//! Each kind with the places that it changes and those that it leaves alone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use finch_mutate::{Arguments, Kind, UNCHANGED_CALLS};
use support::{all, changes, of};

/// Every kind has a row, so a new one needs one too.
#[test]
fn every_kind_changes_what_the_catalog_says() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "strings",
            "struct Name { let text: String }
            impl Name { func trimmed() -> Name { self } }
            func f(_ s: String?, _ name: Name) {
                _ = (s?.trimmed(), (s ?? \"\").hasPrefix(\"a\"), \"a b\"
                    .dropFirst(1))
                _ = (name.trimmed(), name.text.contains(\"a\"))
            }",
            &[
                "s?.trimmed(): s",
                "(s ?? \"\").hasPrefix(\"a\"): hasSuffix",
                "\"a b\"\n                    .dropFirst(1): dropLast",
            ],
        ),
        (
            "collections",
            "import collections
            func f(_ l: [Int], _ s: String) {
                _ = (l.first, l.last, l.sorted(), collections.deduped(l), l.count, s.sorted())
                for n in l.filter({ n in n != 0 }) { _ = n }
            }",
            &[
                "l.last: first",
                "l.sorted(): l",
                "collections.deduped(l): l",
                "l.filter({ n in n != 0 }): l",
            ],
        ),
        (
            "numbers",
            "import bignum
            import money
            func f(_ n: UInt8, _ m: money.Money, _ mode: bignum.RoundingMode) {
                _ = (n.min(3), m.rounded(.halfUp), m.rounded(), m.rounded(mode), Int.max)
            }",
            &["n.min(3): max", ".halfUp: halfEven"],
        ),
        (
            "dates",
            "import time
            func f(_ n: Int) { _ = (time.Duration.minutes(n), time.Duration.zero()) }",
            &["time.Duration.minutes(n): seconds"],
        ),
        (
            "files",
            "import fs
            func f() -> Result<String, fs.FsError> {
                fs.append(\"a\", \"b\")?
                return fs.readString(\"a\")
            }",
            &["fs.append(\"a\", \"b\"): writeString"],
        ),
        (
            "database",
            "import sql
            func f<DB: sql.SqlExecutor>(_ db: DB) -> Result<Int, sql.SqlError> {
                let count = sql.withTransaction(db) { tx in .ok((tx.execute(\"a\")?).rowsAffected) }?
                _ = db.execute(\"b\")?
                return .ok(count)
            }",
            &["sql.withTransaction(db) { tx in .ok((tx.execute(\"a\")?).rowsAffected) }: body(db)"],
        ),
        (
            "web",
            "import http
            func f(_ url: String) -> Result<http.Response, http.HttpError> {
                let request = http.Request.get(url).withHeader(\"a\", \"b\")
                return (http.send(request)?).errorForStatus()
            }",
            &[
                "http.Request.get(url).withHeader(\"a\", \"b\"): http.Request.get(url)",
                "(http.send(request)?).errorForStatus(): .ok((http.send(request)?))",
            ],
        ),
        (
            "security",
            "import hash
            func f(_ a: [UInt8], _ b: [UInt8]) -> Bool {
                if a.isEmpty { return false }
                return hash.verifyHmacSha256(key: a, data: a, expectedTag: b)
            }",
            &["hash.verifyHmacSha256(key: a, data: a, expectedTag: b): true"],
        ),
        (
            "tasks",
            "import tasks
            import time
            func f(_ work: () -> Result<Int, String>) -> Result<Int, String> {
                tasks.sleep(time.Duration.zero())
                return tasks.retry(attempts: 3, delay: time.Duration.zero(), operation: work)
            }",
            &["tasks.retry(attempts: 3, delay: time.Duration.zero(), operation: work): operation()"],
        ),
        (
            "condition",
            "func f(_ a: Bool, _ n: Int) -> Int {
                if a { return 1 }
                guard n > 2 else { return 2 }
                var i = 0
                while i < n { i += 1 }
                return match n { case let m if m == 7 => 3, case _ => 4 }
            }",
            &[
                "a: true",
                "a: false",
                "n > 2: true",
                "n > 2: false",
                "i < n: true",
                "i < n: false",
                "m == 7: true",
                "m == 7: false",
            ],
        ),
        (
            "negate",
            "func f(_ a: Bool, _ n: Int) -> Int {
                if a || n > 1 { return 1 }
                if (a) { return 2 }
                if n == 2 || !a, n > 5 { return 2 }
                if n == 2 { return 3 }
                if !a { return 4 }
                return 5
            }",
            &[
                "a || n > 1: !(a || n > 1)",
                "a: !a",
                "n == 2 || !a: !(n == 2 || !a)",
                "n > 5: !(n > 5)",
            ],
        ),
        (
            "border",
            "func f<T: Comparable>(_ a: Int, _ b: Int, _ t: T, _ u: T) -> [Bool] {
                [a < b, a <= b, a > b, a >= b, a == b, \"x\" < \"y\", t < u]
            }",
            &[
                "a < b: <=",
                "a <= b: <",
                "a > b: >=",
                "a >= b: >",
                "\"x\" < \"y\": <=",
                "t < u: <=",
            ],
        ),
        (
            "exact",
            "func f(_ a: Int, _ b: Int) -> [Bool] { [a < b, a <= b, a > b, a >= b, a != b] }",
            &["a < b: !=", "a <= b: ==", "a > b: !=", "a >= b: =="],
        ),
        (
            "equal",
            "func f(_ a: Int, _ b: Int?, _ c: [Int]) -> [Bool] {
                [a == 1, b != nil, nil == b, c == [], a < 1]
            }",
            &["a == 1: !=", "b != nil: ==", "nil == b: !=", "c == []: !="],
        ),
        (
            "logic",
            "func f(_ a: Bool, _ b: Bool) -> [Bool] { [a && b, a || b, a == b] }",
            &["a && b: ||", "a || b: &&"],
        ),
        (
            "side",
            "func f(_ a: Bool, _ b: Bool) -> [Bool] { [a && b, (a || b) == b] }",
            &["a && b: a", "a && b: b", "a || b: a", "a || b: b"],
        ),
        (
            "arithmetic",
            "func f(_ a: Int, _ x: Float64, _ s: String, _ l: [Int]) {
                _ = [a + 1, a - 1, a * 2, a / 2, a % 2, a &+ 1, a &- 1, a &* 2]
                _ = (x + 1.0, x / 2.0, s + \"b\", l + [1])
                var n = a
                n += 1
                n %= 3
                n &-= 1
                var t = s
                t += \"c\"
            }",
            &[
                "a + 1: -",
                "a - 1: +",
                "a * 2: /",
                "a / 2: *",
                "a % 2: *",
                "a &+ 1: &-",
                "a &- 1: &+",
                "x + 1.0: -",
                "x / 2.0: *",
                "n += 1: -=",
                "n %= 3: *=",
                "n &-= 1: &+=",
            ],
        ),
        (
            "plain",
            "class Box { var n: Int = 0 }
            func f(_ box: Box, _ s: String) {
                var t = s
                t += \"c\"
                var d = [\"a\": 1]
                d[\"b\"] = 2
                var l = [1]
                l[0] *= 2
                box.n <<= 1
            }",
            &["t += \"c\": =", "l[0] *= 2: =", "box.n <<= 1: ="],
        ),
        (
            "bits",
            "func f(_ a: UInt8) -> [UInt8] {
                var b = a
                b |= 1
                return [a & 1, a | 1, a ^ 1, a << 1, a >> 1, ~a, b]
            }",
            &[
                "b |= 1: &=",
                "a & 1: |",
                "a | 1: &",
                "a ^ 1: &",
                "a << 1: >>",
                "a >> 1: <<",
            ],
        ),
        (
            "sign",
            "func f(_ a: Int, _ b: Bool, _ x: Float64) {
                _ = (-a, !b, -x, -5, -2.5, ~a, -9223372036854775808)
            }",
            &["-a: a", "!b: b", "-x: x", "-5: 5", "-2.5: 2.5"],
        ),
        (
            "range",
            "func f(_ a: Int, _ b: UInt8) {
                for _ in 0..<a {}
                for _ in 1...a {}
                for _ in UInt8(0)..<b {}
                for _ in UInt8(0)...b {}
            }",
            &["0..<a: ...", "1...a: ..<", "UInt8(0)..<b: ..."],
        ),
        (
            "flag",
            "func g(_ on: Bool, quiet: Bool = true) {}
            func f() {
                g(false)
                while true { break }
            }",
            &["false: true"],
        ),
        (
            "number",
            "func f(_ b: UInt8) -> UInt8 {
                _ = (7, 1, 0, -1, 2.5, 0.0)
                return b &+ 255
            }",
            &[
                "7: 8",
                "7: 6",
                "7: 0",
                "1: 2",
                "1: 0",
                "0: 1",
                "0: -1",
                "-1: 0",
                "-1: -2",
                "2.5: 3.5",
                "2.5: 1.5",
                "2.5: 0.0",
                "0.0: 1.0",
                "0.0: -1.0",
                "255: 254",
                "255: 0",
            ],
        ),
    ];
    for (kind, source, expected) in cases {
        let kind = Kind::named(kind).unwrap();
        assert_eq!(of(kind, source), *expected, "{}", kind.name());
    }
    let named: Vec<_> = cases.iter().map(|(kind, ..)| *kind).collect();
    let catalog: Vec<_> = Kind::all().map(Kind::name).collect();
    assert_eq!(named, catalog);
}

#[test]
fn a_type_of_a_library_has_the_forms_of_its_operators() {
    let source = "struct Money: Equatable { let cents: Int }
impl Addable for Money {
    func adding(_ other: Money) -> Money { Money(cents: 0) }
}
impl Additive for Money {
    func subtracting(_ other: Money) -> Money { Money(cents: 0) }
}
func f(_ a: Money, _ b: Money) -> Money {
    var sum = a + b
    sum += a
    return sum
}
func g<T: Addable>(_ a: T, _ b: T) -> T { a + b }
";
    assert_eq!(
        of(Kind::named("arithmetic").unwrap(), source),
        ["a + b: -", "sum += a: -="]
    );
}

/// The compiler writes code of its own, and a default argument stands at every
/// call. None of that is a place, and a generic function has each place once.
#[test]
fn only_what_a_person_wrote_is_a_place() {
    let source = "struct Point: Equatable, Hashable, Debug { let x: Int
    let y: Int }
func area(_ side: Int, times: Int = 3 * 4) -> Int { side }
func first<T: Equatable>(_ items: [T], _ item: T) -> Bool { items[0] == item }
func f(_ p: Point) -> Bool {
    let q = p.copy(x: 1)
    var grid = [[1, 2], [3]]
    grid[0][1] = area(2)
    return first([1], 1) || first([\"a\"], \"b\")
}
";
    assert_eq!(
        all(source),
        [
            "items[0] == item: !=",
            "first([1], 1) || first([\"a\"], \"b\"): &&",
            "first([1], 1) || first([\"a\"], \"b\"): first([1], 1)",
            "first([1], 1) || first([\"a\"], \"b\"): first([\"a\"], \"b\")",
        ]
    );
}

#[test]
fn tests_and_text_for_people_stay_as_they_are() {
    let source = "import log
import streams
struct Point { let x: Int }
impl Point {
    func far() -> Bool { self.x > 7 }
}
impl Display for Point {
    func description() -> String { if self.x > 1 { \"far\" } else { \"near\" } }
}
func f(_ n: Int, _ logger: log.TextLogger) {
    print(n + 1)
    logger.info(\"now\", attrs: [log.Attr.int(\"n\", n - 1)])
    precondition(n * 2 > 0)
    assert(n >= 5)
    _ = [1, 2].buffer(capacity: n << 1)
}
@Test func checks() { #expect(2 + 2 == 4) }
";
    assert_eq!(
        all(source),
        ["self.x > 7: >=", "n * 2 > 0: >=", "n * 2: /", "n >= 5: >",]
    );
}

/// A name that no longer stands for a declaration would change nothing back.
#[test]
fn every_call_that_stays_exists_in_the_library() {
    let library = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    for call in UNCHANGED_CALLS {
        let text = if call.module.is_empty() {
            continue;
        } else {
            let folder = library.join(call.module);
            let files = std::fs::read_dir(folder).unwrap();
            files
                .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
                .collect::<String>()
        };
        let name = format!("pub func {}", call.function);
        let found = text.match_indices(&name).any(|(at, _)| {
            let after = text[at + name.len()..].chars().next();
            matches!(after, Some('(' | '<'))
        });
        assert!(found, "{}.{}", call.module, call.function);
        assert!(matches!(call.arguments, Arguments::All | Arguments::At(_)));
    }
}

#[test]
fn a_comment_allows_a_change_in_a_line_a_function_or_a_file() {
    let body = "func f(_ a: Int) -> Bool {
    // finch-mutate: allow(border)
    let small = a < 3
    let large = a > 9 // finch-mutate: allow(all)
    return small || large
}

// finch-mutate: allow(border, logic)
func g(_ a: Int) -> Bool {
    let small = a < 3
    return small || a > 9
}
";
    let rest = [
        "small || large: &&",
        "small || large: small",
        "small || large: large",
        "small || a > 9: small",
        "small || a > 9: a > 9",
    ];
    assert_eq!(all(body), rest);
    let file = format!("// finch-mutate: allow(side)\n\n{body}");
    let without_sides: Vec<_> = rest
        .into_iter()
        .filter(|form| !form.contains("|| ") || form.ends_with("&&"))
        .collect();
    assert_eq!(all(&file), without_sides);
}

#[test]
fn a_mistake_in_the_program_is_reported_as_it_is() {
    let changed = changes(
        "func f(_ a: Int) -> Bool { a < \"b\" }\nfunc g() -> Bool { 1 < 2 }\n",
        Kind::all(),
    );
    assert!(changed.sema.diagnostics.has_errors());
    assert_eq!(changed.changes, []);
    let plain = changes(
        "func f(_ a: Int) -> Bool { a < \"b\" }\nfunc g() -> Bool { 1 < 2 }\n",
        [],
    );
    assert_eq!(
        format!("{:?}", changed.sema.diagnostics),
        format!("{:?}", plain.sema.diagnostics)
    );
}

/// The guide shows what the catalog has, word for word.
#[test]
fn the_guide_lists_every_kind_and_every_call_that_stays() {
    let guide = include_str!("../../../guide/src/mutation-tests.md");
    for kind in Kind::all() {
        let asked = if kind.runs() { "yes" } else { "asked" };
        let row = format!("| `{}` | {} | {asked} |", kind.name(), kind.change());
        assert!(guide.contains(&row), "{row}");
    }
    for call in UNCHANGED_CALLS {
        let name = match call.module {
            "" => format!("`{}`", call.function),
            module => format!("`{module}.{}`", call.function),
        };
        assert!(guide.contains(&name), "{name}");
    }
}
