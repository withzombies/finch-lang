//! One example for each kind of the catalog, with forms that stay.

mod support;

use finch_mutate::Kind;
use support::of;

/// Every kind has a row, so a new one needs one too.
#[test]
fn every_kind_changes_what_the_catalog_says() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "strings",
            "struct Name { let text: String }
            impl Name { func trimmed() -> Name { self } }
            func f(_ s: String?, _ name: Name) {
                _ = (s?.trimmed(), (s ?? \"\").lowercased(), \"a b\"
                    .dropFirst(1))
                _ = (name.trimmed(), name.text.contains(\"a\"))
            }",
            &[
                "s?.trimmed(): s",
                "(s ?? \"\").lowercased(): (s ?? \"\")",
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
            "import datetime
            func f(_ day: datetime.CivilDate) { _ = (day.addingMonths(1), day.weekday().next()) }",
            &["day.addingMonths(1): addingDays", "day.weekday().next(): previous"],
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
            "call",
            "import tasks
            class Cache { var n: Int = 0 }
            impl Cache {
                func clear() { self.n = 0 }
                func size() -> Int { self.n }
                func save() -> Result<Void, String> { .ok(()) }
            }
            func f(_ c: Cache, _ on: Bool) -> Result<Int, String> {
                c.clear()
                c.save()?
                _ = c.size()
                _ = on
                if on { c.clear() } else { print(\"a\") }
                precondition(c.size() == 0)
                tasks.yieldNow()
                [1].forEach { _ in c.clear() }
                return .ok(c.size())
            }",
            &[
                "c.clear(): ",
                "c.save()?: ",
                "_ = c.size(): ",
                "c.clear(): ",
                "[1].forEach { _ in c.clear() }: ",
                "c.clear(): ",
            ],
        ),
        (
            "store",
            "class Box {
                var n: Int
                let id: Int
            }
            impl Box {
                init(n: Int) {
                    self.n = n
                    self.id = n
                }
                func set(_ n: Int) { self.n = n }
            }
            func f(_ on: Bool) -> Int {
                let late: Int
                if on { late = 1 } else { late = 2 }
                var n = 0
                var l = [1]
                n = late
                n += 1
                l[0] = n
                (n, l[0]) = (l[0], n)
                _ = l
                return n
            }",
            &["self.n = n: ", "n = late: ", "l[0] = n: ", "(n, l[0]) = (l[0], n): "],
        ),
        (
            "ignore",
            "func save() -> Result<Void, String> { .ok(()) }
            func load() -> Result<Int, String> { .ok(1) }
            func f() -> Result<Int, String> {
                save()?
                let n = load()?
                return .ok(n)
            }",
            &["save()?: _ = save()"],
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
            "missing",
            "struct Tree { let left: [Tree]
                let name: String? }
            func f(_ a: Int?, _ t: Tree?) -> Int {
                if let a { return a }
                guard let t = t else { return 0 }
                if let n = t.left.first?.name { return n.utf8.count }
                _ = t.left.first?.left?.first?.name
                _ = t.left.last?.name ?? \"\"
                if case .some(1) = a { return 1 }
                return 2
            }",
            &["t: nil", "t.left.first?.name: nil", "t.left.first?.left?.first: nil"],
        ),
        (
            "fallback",
            "func f(_ a: Int?, _ b: Result<Int, String>) -> Int {
                (a ?? 1) + b.unwrapOr(2) + (a ?? b.ok() ?? 3)
            }",
            &[
                "a ?? 1: 1",
                "b.unwrapOr(2): 2",
                "a ?? b.ok() ?? 3: b.ok() ?? 3",
                "b.ok() ?? 3: 3",
            ],
        ),
        (
            "loop",
            "func f(_ l: [Int]) -> Int {
                var sum = 0
                for n in l { sum += n }
                while sum > 9 { sum -= 1 }
                return sum
            }",
            &["for n in l { sum += n }: "],
        ),
        (
            "jump",
            "func f(_ l: [Int]) -> Int {
                for n in l {
                    if n > 1 { continue }
                    if n < 0 { break }
                }
                var i = 0
                while true {
                    i += 1
                    if i < 5 { continue }
                    if i > 6 { break }
                }
                while true {
                    i += 1
                    if i < 9 { continue }
                    return i
                }
            }",
            &["continue: break"],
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
            "order",
            "func f(_ a: Int, _ b: Int) -> Ordering {
                if a == b { return .equal }
                return if a < b { .less } else { Ordering.greater }
            }",
            &[".less: greater", "Ordering.greater: less"],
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
