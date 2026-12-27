//! Positive cases and near misses for the second set of typed rules.

use finch_lint::{ColorMode, LintCode, LintConfig, lint_checked_package, lint_source};
use finch_sema::{PackageInput, SemaConfig, check_package};

fn codes(text: &str) -> Vec<String> {
    let report = lint_source("program.finch", text, &LintConfig::new());
    assert!(!report.has_errors(), "{}", report.render(ColorMode::Plain));
    report
        .diagnostics
        .diagnostics()
        .iter()
        .filter_map(|d| d.code)
        .filter(|c| c.as_str() >= "L0017")
        .map(|c| c.as_str().to_owned())
        .collect()
}

#[test]
fn count_checks_require_a_real_collection() {
    assert_eq!(
        codes(
            r#"
func test(_ text: String, _ xs: [String], _ lookup: [Int: String], _ set: Set<Int>) {
    print(xs.count == 0)
    print(0 < text.count)
    print(lookup.count != 0)
    print(set.count > 0)
    print(text.utf8.count == 0)
}"#
        ),
        ["L0017"; 5]
    );

    assert!(
        codes(
            r#"
struct Meter { let count: Int }
func test(_ meter: Meter, _ xs: [Int]) {
    print(meter.count == 0)
    print(xs.count == 2)
    print(xs.count < 0)
    print(xs.isEmpty)
}"#
        )
        .is_empty()
    );
}

#[test]
fn discarded_results_and_copies_are_not_statement_calls() {
    assert_eq!(
        codes(
            r#"
struct Point { let x: Int }
func fetch() -> Result<Int, String> { .ok(1) }
func test(_ p: Point) -> Result<Void, String> {
    fetch()
    p.copy(x: 3)
    let _ = fetch()
    let next = p.copy(x: 7)
    print(next.x)
    let _ = fetch()?
    return .ok(())
}
func forward() -> Result<Int, String> { fetch() }
"#
        ),
        ["L0018", "L0023"]
    );
    assert!(
        codes(
            r#"
struct Document { let pages: Int }
func duplicate(_ d: Document) -> Document { d.copy(pages: 5) }
func use(_ d: Document) { let _ = d.copy(pages: 5) }
"#
        )
        .is_empty()
    );
}

#[test]
fn swaps_need_three_adjacent_statements_and_one_read() {
    let src = r#"
func test() {
    var left = 1
    var right = 2
    let tmp = left
    left = right
    right = tmp
    print(left + right)
}"#;
    assert_eq!(codes(src), ["L0019"]);
    assert!(codes(&src.replace("print(left", "print(tmp + left")).is_empty());
    assert!(codes(&src.replace("left = right", "print(left)\n    left = right")).is_empty());
    assert!(codes(&src.replace("right = tmp", "right += tmp")).is_empty());
}

#[test]
fn identity_checks_exclude_float_nan_and_effectful_reads() {
    assert_eq!(
        codes(
            r#"
func test(_ n: Int, _ text: String) {
    var x = n
    x = x
    print(text != text)
    print(x < x)
    print(n == n)
}"#
        ),
        ["L0020", "L0021", "L0021", "L0021"]
    );

    assert!(
        codes(
            r#"
class Counter { var value: Int }
func sample() -> Int { 42 }
func test(_ n: Float64, _ c: Counter) {
    print(n != n)
    print(sample() == sample())
    c.value = c.value
    print(c.value > c.value)
}"#
        )
        .is_empty()
    );
}

#[test]
fn short_circuit_and_coalescing_need_the_right_operands() {
    assert_eq!(
        codes(
            r#"
func test(_ flag: Bool, _ x: Int?) {
    print(flag && true)
    print(false || flag)
    print(flag || flag)
    print(false && flag)
    let y = if let n = x { n } else { 0 }
    print(y)
}"#
        ),
        ["L0022", "L0022", "L0022", "L0022", "L0024"]
    );
    assert!(
        codes(
            r#"
func check() -> Bool { true }
func test(_ x: Int?) {
    print(check() && false)
    print(check() || true)
    print(check() && check())
    let y = if let n = x { n + 1 } else { 0 }
    print(y)
}"#
        )
        .is_empty()
    );
}

#[test]
fn repeated_tests_and_impossible_loops() {
    assert_eq!(
        codes(
            r#"
func test(_ active: Bool, _ n: Int) {
    if active { print(1) } else if active { print(2) }
    if n == 12 { print(n) } else if n == 12 { print(0) }
    for i in 4..<4 { print(i) }
    for i in 9...2 { print(i) }
}"#
        ),
        ["L0025", "L0025", "L0026", "L0026"]
    );
    assert!(
        codes(
            r#"
func poll() -> Bool { true }
func test(_ n: Int) {
    if poll() { print(1) } else if poll() { print(2) }
    if n == 1 { print(n) } else if n == 2 { print(0) }
    for i in 4...4 { print(i) }
    for i in 0..<n { print(i) }
}"#
        )
        .is_empty()
    );
}

#[test]
fn catalog_lists_all_rules_and_their_fix_status() {
    let catalog = finch_lint::format_catalog();
    assert_eq!(catalog.lines().count(), 1 + LintCode::ALL.len());
    for code in LintCode::ALL {
        let prefix = format!("{code}  {}", if code.fixable() { "yes" } else { "-" });
        assert!(
            catalog
                .lines()
                .any(|l| l.starts_with(&prefix) && l.contains(code.name()))
        );
    }
}
#[test]
fn published_lint_tables_cover_each_rule_exactly_once() {
    let catalog = finch_lint::LintRule::all();
    let expected = catalog
        .iter()
        .map(|rule| {
            let group = if rule.code.extended_only() {
                "Extended"
            } else {
                "Default"
            };
            let fix = if rule.code.fixable() { "Yes" } else { "No" };
            format!(
                "| `{}` | `{}` | {group} | {fix} | {} |",
                rule.code, rule.name, rule.summary
            )
        })
        .collect::<Vec<_>>();
    let readme = include_str!("../README.md");
    let rows = readme
        .lines()
        .filter(|line| line.starts_with("| `L0"))
        .collect::<Vec<_>>();
    assert_eq!(
        rows, expected,
        "update the rule table in finch-lint/README.md"
    );

    let guide = include_str!("../../../guide/src/testing-formatting-and-editors.md");
    let guide_rows = guide
        .lines()
        .filter(|line| line.starts_with("| `L0"))
        .collect::<Vec<_>>();
    assert_eq!(guide_rows.len(), catalog.len());
    for (row, rule) in guide_rows.iter().zip(catalog) {
        assert!(
            row.starts_with(&format!("| `{}` | `{}` |", rule.code, rule.name)),
            "{row}"
        );
    }
}

#[test]
fn endless_recursion_needs_every_path_to_call_again() {
    // One warning for each loop, including loops that start tasks.
    for endless in [
        "func f(_ n: Int) -> Int { f(n + 1) + 1 }",
        "struct N { let n: Int }  impl Addable for N { func adding(_ other: N) -> N { self + other } }",
        "func f(_ n: Int) -> Int { if n > 3 { return f(n) } else { return f(n + 1) } }",
        "func f(_ n: Int) -> Int { par let rest = f(n + 1)  return rest + 1 }",
        "func f(_ n: Int) -> Int { par let a = f(n + 1)  par let b = f(n)  return a + b }",
        "func f(_ n: Int) { withScope { scope in scope.spawn { f(n + 1) } } }",
        "func f(_ n: Int) { withScope { scope in scope.spawn { if n > 2 { return }  print(n) }  f(n + 1) } }",
        "func f(_ n: Int) -> Result<Int, String> { let r = f(n + 1)?  return .ok(r) }",
        "func f(_ n: Int) -> Int { var bits = n  bits |= f(n + 1)  return bits }",
        "func a(_ n: Int) -> Int { par let r = b(n)  return r + 1 }
         func b(_ n: Int) -> Int { par let r = c(n)  return r + 1 }
         func c(_ n: Int) -> Int { par let r = a(n)  return r + 1 }
         func outside() -> Int { a(0) }",
        "struct S { let n: Int }  impl S { func go(_ k: Int) -> Int { match k { case 0 => self.go(1) case _ => self.go(k - 1) } } }",
        "func f<T>(_ value: T) -> T { let again = f(value)  return again }",
    ] {
        assert_eq!(codes(endless), ["L0028"], "{endless}");
    }
    for finite in [
        "func f(_ n: Int) -> Int { if n == 0 { return 0 }  return f(n - 1) + 1 }",
        "func f(_ n: Int) -> Int { if n == 0 { 0 } else { f(n - 1) } }",
        "func f(_ n: Int) -> Bool { n == 0 || f(n - 1) }",
        "func f(_ n: Int) { guard n > 0 else { return }  f(n - 1) }",
        "func f(_ n: Int) { for i in 0..<n { f(i) } }",
        "func f(_ n: Int) { while n > 3 { f(n - 1) } }",
        "func f(_ xs: [Int]) { withScope { scope in for x in xs { scope.spawn { f([x]) } } } }",
        "func f(_ n: Int) { withScope { scope in if n > 0 { scope.spawn { f(n - 1) } } } }",
        "func step(_ n: Int) -> Result<Int, String> { if n == 0 { return .err(\"end\") }  return .ok(n - 1) }
         func f(_ n: Int) -> Result<Int, String> { let next = step(n)?  return f(next) }",
        "func run(_ work: () -> Int) -> Int { 0 }  func f(_ n: Int) -> Int { run { f(n + 1) } }",
        "func a(_ n: Int) -> Int { b(n) }  func b(_ n: Int) -> Int { if n == 0 { return 0 }  return a(n - 1) }",
    ] {
        assert!(!codes(finite).iter().any(|c| c == "L0028"), "{finite}");
    }
}

#[test]
fn collection_copies_are_reported_only_when_storage_cannot_be_reused() {
    let types = "import tasks
        struct Own { let n: Int }
        impl Equatable for Own { func equals(_ other: Own) -> Bool { self.n == other.n } }
        impl Hashable for Own { func hash(into hasher: Hasher) { hasher.combine(self.n) } }
        struct Key: Equatable, Hashable { let n: Int }
        struct Order { let items: [Int]  let own: [Own: Int]  let keys: [Key: Int] }
        impl Order {
            func adding(_ x: Int) -> Order { self.copy(items: self.items.appending(x)) }
            func owning(_ x: Int) -> Order { self.copy(own: self.own.inserting(x, forKey: Own(n: x))) }
            func logged(_ x: Int) -> Order { tasks.yieldNow()  return self.copy(items: self.items.appending(x)) }
            func shown(_ x: Int) -> Order { print(self.items.count)  return self }
        }
        func pushed(_ items: [Int], _ x: Int) -> [Int] { items.appending(x) }
        func counted(_ items: [Int], _ x: Int) -> [Int] { tasks.yieldNow()  return items.appending(x) }
        func owned(_ own: Set<Own>, _ x: Int) -> Set<Own> { own.inserting(Own(n: x)) }
        class Item { let id: Int }
        class Shop { var order: Order  var own: Set<Own>  var map: [Own: Int]  var keys: [Key: Int]
            var items: [Int]  var byId: [Int: Item]  var pair: (Int, Set<Own>)  var text: String
            var nested: Set<Outer>  var boxes: [Int: Box]  var lists: [Int: [Item]] }
        struct Outer: Equatable, Hashable { let own: Own }
        struct Box { let item: Item }
        enum Side { case left }
        trait Grows { func grown(_ x: Int) -> Order }
        impl Grows for Order { func grown(_ x: Int) -> Order { self.copy(items: self.items.appending(x)) } }
        impl Order {
            static func more(_ order: Order, _ x: Int) -> Order { order.copy(items: order.items.appending(x)) }
            func one(_ x: Int) -> Order { self.adding(x) }
            func two(_ x: Int) -> Order { self.one(x) }
            func three(_ x: Int) -> Order { self.two(x) }
            func four(_ x: Int) -> Order { self.three(x) }
        }
        impl Side { func pushed(_ items: [Int], _ x: Int) -> [Int] { items.appending(x) } }
        impl Item { func pushed(_ items: [Int], _ x: Int) -> [Int] { items.appending(x) } }
        class Table<K: Hashable & Send, V: Send> { var map: [K: V] }
        impl<K: Hashable & Send, V: Send> Table<K, V> {
            func fill(_ key: K, _ value: V) { for _ in 0..<9 { self.map = self.map.merging([key: value]) } }
        }
        ";
    for copied in [
        "func f(_ shop: Shop) { for i in 0..<9 { shop.own = shop.own.inserting(Own(n: i)) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.map[Own(n: i)] = i } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.owning(i) } }",
        "func f(_ start: Order) -> Order { var order = start  for i in 0..<9 { order = order.copy(own: order.own.removing(Own(n: i))) }  return order }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.own = owned(shop.own, i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.byId = shop.byId.merging([i: Item(id: i)]) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.pair = (i, shop.pair.1.inserting(Own(n: i))) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.own = shop.own.union(Set.from([Own(n: i)])) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.nested = shop.nested.inserting(Outer(own: Own(n: i))) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.boxes = shop.boxes.merging([i: Box(item: Item(id: i))]) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.lists = shop.lists.merging([i: [Item(id: i)]]) } }",
        "func f(_ shop: Shop) { var i = 0  while i < 9 { if i > 2 { shop.own = shop.own.removing(Own(n: i)) }  i += 1 } }",
    ] {
        let source = format!("{types}{copied}");
        assert_eq!(codes(&source), ["L0029"], "{copied}");
    }
    // These wait, and then the field must not be empty.
    for copied in [
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.logged(i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.items = counted(shop.items, i) } }",
    ] {
        let source = format!("{types}{copied}");
        assert_eq!(codes(&source), ["L0034"], "{copied}");
    }
    for reused in [
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.grown(i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.four(i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.adding(i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.three(i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = Order.more(shop.order, i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.items = Side.left.pushed(shop.items, i) } }",
        "func f(_ shop: Shop, _ item: Item) { for i in 0..<9 { shop.items = item.pushed(shop.items, i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.keys[Key(n: i)] = i } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = shop.order.shown(i) } }",
        "func f(_ shop: Shop) { shop.own = shop.own.inserting(Own(n: 1)) }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.items = pushed(shop.items, i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.keys = shop.keys.merging([Key(n: i): i]) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.byId = shop.byId.inserting(Item(id: i), forKey: i) } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.text += \"x\"  shop.text = f\"{shop.text}{i}\" } }",
        "func f(_ shop: Shop) { for i in 0..<9 { shop.order = Order(items: shop.order.items.appending(i), own: shop.order.own, keys: shop.order.keys) } }",
        "func f(_ start: Order) -> Int { var pair = (1, start)  for i in 0..<9 { pair = (i, pair.1.logged(i)) }  return pair.0 }",
        "func f() -> Int { var own: Set<Own> = Set()  for i in 0..<9 { own = owned(own, i) }  return own.count }",
        "func f(_ start: Order) -> Order { var order = start  for i in 0..<9 { order = order.logged(i) }  return order }",
        "func f() -> Int { var own: Set<Own> = Set()  for i in 0..<9 { own = own.inserting(Own(n: i)) }  return own.count }",
        "func f(_ shop: Shop, _ other: Shop) { for i in 0..<9 { shop.own = other.own.inserting(Own(n: i)) } }",
    ] {
        let source = format!("{types}{reused}");
        assert!(!codes(&source).iter().any(|c| c == "L0029"), "{reused}");
    }
}

/// Lint and lowering ask one query whether the hashing of a key is generated.
/// The checker refuses these two keys, so lint reads its result directly.
#[test]
fn a_key_without_an_applicable_conformance_has_no_generated_hashing() {
    let generated = "struct Key: Equatable, Hashable { let n: Int }
        class Shop { var map: [Key: Int] }
        func f(_ shop: Shop, _ key: Key) { for i in 0..<9 { shop.map[key] = i } }";
    let missing = "struct Key { let n: Int }
        class Shop { var map: [Key: Int] }
        func f(_ shop: Shop, _ key: Key) { for i in 0..<9 { shop.map[key] = i } }";
    let conditional = "trait Mark { func mark() -> Int }
        struct Key<T: Equatable>: Equatable { let n: T }
        impl<T: Equatable & Mark> Hashable for Key<T> {
            func hash(into hasher: Hasher) { hasher.combine(self.n.mark()) }
        }
        class Shop { var map: [Key<Int>: Int] }
        func f(_ shop: Shop, _ key: Key<Int>) { for i in 0..<9 { shop.map[key] = i } }";
    for (source, is_accepted, copies) in [
        (generated, true, 0),
        (missing, false, 1),
        (conditional, false, 1),
    ] {
        let input = PackageInput::single_file("program.finch", source);
        let checked = check_package(&input, SemaConfig::default());
        assert_eq!(checked.is_ok(), is_accepted, "{source}");
        let config = LintConfig::new();
        let found = lint_checked_package(&checked.package, &checked.source_map, &config, None);
        let found = found.diagnostics().iter();
        let found = found.filter(|d| d.code.is_some_and(|code| code.as_str() == "L0029"));
        assert_eq!(found.count(), copies, "{source}");
    }
}

#[test]
fn copies_through_a_variable_are_reported_when_the_place_still_holds_the_value() {
    let types = "enum Side: Equatable, Hashable { case left }
        class Rooms { var members: [String: [Int: Int]]  var list: [Int]  var rows: [[Int]]
            var tags: Set<Int>  var sides: [Side: [Int]]  var text: String  var key: String }
        ";
    for copied in [
        "func f(_ r: Rooms, _ k: String) { var m = r.members[k] ?? [:]  m[1] = 1  r.members[k] = m }",
        "func f(_ r: Rooms, _ k: String) { var m = r.members.get(k, default: [:])  m[1] = 1  r.members[k] = m }",
        "func f(_ r: Rooms) { var m = r.members[\"a\"] ?? [:]  m = m.removing(1)  r.members[\"a\"] = m }",
        "func f(_ r: Rooms) { var m = r.members[r.key] ?? [:]  m[1] = 1  r.members[r.key] = m }",
        "func f(_ r: Rooms) { var s = r.sides[.left] ?? []  s = s.appending(1)  r.sides[.left] = s }",
        "func f(_ r: Rooms) { var l = r.list  l = l.appending(1)  r.list = l }",
        "func f(_ r: Rooms) { var l = r.list  l += [1]  r.list = l }",
        "func f(_ r: Rooms) { var l = r.list  l = l + [1]  r.list = l }",
        "func f(_ r: Rooms) { var l = r.list  for i in 0..<9 { if i > 2 { l = l.appending(i) } }  r.list = l }",
        "func f(_ r: Rooms) { var l = r.list  l[0] = 1  if l.count > 3 { r.list = l } }",
        "func f(_ r: Rooms) { var l = r.list  l[0] = 1  r.list = l.appending(2) }",
        "func f(_ r: Rooms) { var t = r.tags  t = t.inserting(1)  r.tags = t }",
        "func f(_ r: Rooms) { var l = r.list  l = l.appending(1).appending(2)  r.list = l }",
        "func f(_ r: Rooms, _ k: String) { var m = r.members[k] ?? [:]  for i in 0..<9 { m = if i > 2 { m.inserting(i, forKey: i) } else { m.removing(i) } }  r.members[k] = m }",
        "func f(_ r: Rooms, _ i: Int) { var l = r.list  l = match i { case 0 => l  case _ => l.appending(i) }  r.list = l }",
        "func f(_ r: Rooms, _ i: Int) { var row = r.rows[i]  row[0] = 1  r.rows[i] = row }",
        "func f(_ k: Int) -> Int { var all: [Int: [Int]] = [:]  for i in 0..<9 { var one = all[k] ?? []  one = one.appending(i)  all[k] = one }  return all.count }",
    ] {
        let source = format!("{types}{copied}");
        assert_eq!(codes(&source), ["L0030"], "{copied}");
    }
    for silent in [
        // The compiler updates the first two in place.
        "func f(_ r: Rooms, _ k: String) { r.members[k] = (r.members[k] ?? [:]).inserting(1, forKey: 1) }",
        "func f(_ r: Rooms) { let l = r.list  r.list = l.appending(1) }",
        "func f(_ r: Rooms) { var l = r.list  r.list = []  l = l.appending(1)  r.list = l }",
        "func f(_ r: Rooms, _ k: String) { var m = r.members[k] ?? [:]  r.members[k] = [:]  m[1] = 1  r.members[k] = m }",
        "func f(_ r: Rooms, _ k: String) { var m = r.members[k] ?? [:]  r.members = [:]  m[1] = 1  r.members[k] = m }",
        // Somebody else keeps the old value, or nothing goes back.
        "func f(_ r: Rooms, _ s: Rooms) { var l = r.list  l = l.appending(1)  s.list = l }",
        "func f(_ r: Rooms) -> [Int] { var l = r.list  l = l.appending(1)  return l }",
        "func f(_ r: Rooms, _ k: String, _ n: String) { var m = r.members[k] ?? [:]  m[1] = 1  r.members[n] = m }",
        "func f(_ r: Rooms, _ s: String) { var k = s  var m = r.members[k] ?? [:]  k = \"b\"  m[1] = 1  r.members[k] = m }",
        "func f(_ r: Rooms) { var l = r.list  l = [1]  l = l.appending(2)  r.list = l }",
        "func f(_ r: Rooms, _ i: Int) { var l = r.list  l = if i > 2 { [] } else { l.appending(1) }  r.list = l }",
        "func f(_ start: [Int]) -> [Int] { var a = start  var b = a  b = b.appending(1)  a = b  return a }",
        "func f(_ r: Rooms) { var l = r.list  l[0] = 1  r.list += l }",
        "func f(_ r: Rooms) { var t = r.text  t += \"x\"  r.text = t }",
    ] {
        let source = format!("{types}{silent}");
        assert!(!codes(&source).iter().any(|c| c == "L0030"), "{silent}");
    }
}

#[test]
fn an_operator_that_does_no_arithmetic_is_reported() {
    let types = "struct Layer: Equatable { let name: String }\n\
                 struct Packet { let layers: [Layer]; let label: String; let tags: Set<Int>; let size: Int }\n";
    let rest = "func subtracting(_ other: Packet) -> Packet { Packet(layers: self.layers, label: self.label, tags: self.tags, size: self.size - other.size) }";
    for (reported, part) in [
        // scapy's `IP() / TCP()`, written with `+`.
        (
            "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers.appending(contentsOf: other.layers), label: self.label, tags: self.tags, size: self.size) }",
            "joins",
        ),
        (
            "func adding(_ other: Packet) -> Packet { let all = other.layers.appending(contentsOf: self.layers)  return Packet(layers: all, label: self.label, tags: self.tags, size: 0) }",
            "joins",
        ),
        (
            "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers, label: self.label + other.label, tags: self.tags, size: 0) }",
            "joins",
        ),
        (
            "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers, label: f\"{self.label}/{other.label}\", tags: self.tags, size: 0) }",
            "joins",
        ),
        (
            "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers, label: self.label, tags: self.tags.union(other.tags), size: 0) }",
            "joins",
        ),
        (
            "func adding(_ other: Packet) -> Packet { self }",
            "never reads its other side",
        ),
        (
            "func adding(_ other: Packet) -> Packet { precondition(false)  return self }",
            "always stops",
        ),
    ] {
        let source = format!("{types}impl Additive for Packet {{\n{reported}\n{rest}\n}}");
        let report = lint_source("program.finch", &source, &LintConfig::new());
        let shown = report.render(ColorMode::Plain);
        assert_eq!(codes(&source), ["L0031"], "{reported}\n{shown}");
        assert!(shown.contains(part), "{reported}\n{shown}");
    }
    for silent in [
        // A number may keep its digits in an array.
        "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers, label: self.label, tags: self.tags, size: self.size + other.size) }",
        "func adding(_ other: Packet) -> Packet { precondition(other.size > 0)  return Packet(layers: [], label: \"\", tags: self.tags, size: self.size + other.size) }",
        "func adding(_ other: Packet) -> Packet { let longer = self.layers.appending(contentsOf: self.layers)  return Packet(layers: longer, label: self.label, tags: self.tags, size: other.size) }",
        "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers.appending(Layer(name: \"carry\")), label: self.label, tags: self.tags, size: self.size + other.size) }",
        "// finch-lint: allow(operator-not-arithmetic)\nfunc adding(_ other: Packet) -> Packet { self }",
    ] {
        let source = format!("{types}impl Additive for Packet {{\n{silent}\n{rest}\n}}");
        assert!(codes(&source).is_empty(), "{silent}");
    }
    // A list has `+` and no other sign, as an array does.
    let join = "func adding(_ other: Packet) -> Packet { Packet(layers: self.layers + other.layers, label: self.label, tags: self.tags, size: 0) }";
    let list = format!("{types}impl Addable for Packet {{ {join} }}");
    assert!(codes(&list).is_empty());
    let number = format!(
        "{list}\nimpl Multiplicative for Packet {{ func multiplied(by other: Packet) -> Packet {{ self.copy(size: other.size) }} }}"
    );
    assert_eq!(codes(&number), ["L0031"]);
    // A method of the same name outside the traits is not an operator.
    let named =
        format!("{types}impl Packet {{ func adding(_ other: Packet) -> Packet {{ self }} }}");
    assert!(codes(&named).is_empty());
}
