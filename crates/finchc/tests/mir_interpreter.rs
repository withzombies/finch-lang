//! Compare observations against a hand-written answer and the native backend.
//! Native execution is only part of this test, never a fallback in the CLI.
#![allow(clippy::expect_used)]

use std::fs;
use std::process::{Command, Output};
use std::time::Duration;

#[allow(clippy::panic)]
pub mod common;

fn interpret(source: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("temporary program directory");
    let path = dir.path().join("sample.finch");
    fs::write(&path, source).expect("write test program");
    common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .current_dir(common::workspace_root())
            .env("NO_COLOR", "1")
            .env("FINCH_RT_LIB", dir.path().join("does-not-exist.a"))
            .arg("interpret")
            .arg(path)
            .args(args),
        Duration::from_secs(120),
    )
}

fn succeeds(out: &Output, expected: &str) {
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

fn both_backends(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile(name, source, release);
        let native = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        succeeds(&native, expected);
        let args: &[&str] = if release { &["--release"] } else { &[] };
        let interpreted = interpret(source, args);
        succeeds(&interpreted, expected);
        assert_eq!(
            interpreted.stderr, native.stderr,
            "{name} (release={release})"
        );
    }
}

#[test]
fn direct_tail_calls_reuse_the_same_frame_and_snapshot_all_arguments() {
    both_backends(
        "flip",
        r#"
func flip(_ n: Int, _ a: Int, _ b: Int) -> Int {
    if n == 0 { return a }
    return flip(n - 1, b, a)
}
func main() {
    print(flip(4_097, 3, 7))
    print(flip(4_096, 3, 7))
}
"#,
        "7\n3\n",
    );
}

/// Both backends take the text of a trap from one table. The native program
/// writes it after `finch runtime trap: ` and before the place. The interpreter
/// ends a line with it.
#[test]
fn traps_read_the_same_in_both_backends() {
    use finch_abi::traps;
    const PREFIX: &str = "finch runtime trap: ";
    let float = "func whole(_ x: Float64) -> Int {\n    Int(x)\n}\nfunc main() {\n    print(whole(1.0e30))\n}\n";
    let division = "func ratio(_ a: Int, _ b: Int) -> Int {\n    a / b\n}\nfunc main() {\n    print(ratio(Int.min, -1))\n}\n";
    let nan = "func whole(_ x: Float64, _ y: Float64) -> Int {\n    Int(x / y)\n}\nfunc main() {\n    print(whole(0.0, 0.0))\n}\n";
    for (name, source, reason) in [
        // The native conversion reports a number out of range as an overflow
        // and only NaN as a number that does not fit.
        ("trap_range", float, traps::OVERFLOW),
        ("trap_nan", nan, traps::CONVERSION),
        ("trap_overflow", division, traps::OVERFLOW),
    ] {
        for release in [false, true] {
            let (_dir, exe) = common::build_finch_profile(name, source, release);
            let native = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
            assert!(!native.status.success(), "{native:?}");
            let native_stderr = String::from_utf8_lossy(&native.stderr);
            let native_text = native_stderr
                .lines()
                .find_map(|line| line.strip_prefix(PREFIX))
                .map(|rest| rest.split(" at ").next().unwrap_or(rest))
                .expect("the native program names its trap");
            assert_eq!(native_text, traps::message(reason), "{native_stderr}");

            let out = interpret(source, if release { &["--release"] } else { &[] });
            assert!(!out.status.success(), "{out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.lines().any(|line| line.ends_with(native_text)),
                "{name} (release={release}): the native program says {native_text:?}, the interpreter says\n{stderr}"
            );
        }
    }
}

#[test]
fn formatted_fields_use_the_same_rules_in_mir_and_native_programs() {
    let source = r#"
func mark(_ n: Int) -> Int {
    print(n)
    return n
}
func main() {
    let title = "e\u{301}🐦!"
    let file = "a\tb"
    print(f"|{title:.^5.2s}| {file=}")
    print(f"{Int8.min} {UInt64.max:,d} {-42:#08x} {UInt8.max:08b}")
    print(f"{0.125:.2f} {0.875:>7.1%} {1234.5:,.2f} {0.00125:.2e}")
    print(f"{mark(1):0{mark(4)}d} {1.125:{mark(6)}.{mark(2)}f}")
}
"#;
    both_backends(
        "formatted_fields",
        source,
        concat!(
            "|.e\u{301}🐦..| file=\"a\\tb\"\n",
            "-128 18,446,744,073,709,551,615 -0x0002a 11111111\n",
            "0.12   87.5% 1,234.50 1.25e-03\n",
            "1\n4\n6\n2\n0001   1.12\n"
        ),
    );
}

#[test]
fn interpreted_dimensions_are_bounded_before_allocating() {
    for field in ["{1:{n}d}", "{1.5:.{n}f}", "{title:🐦>{n}s}"] {
        let source =
            format!("func main() {{ let n = Int.max; let title = \"ok\"; print(f\"{field}\") }}");
        let out = interpret(&source, &[]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(
            message.contains("formatted field is too large") && message.contains("sample.finch:"),
            "{source}\n{message}"
        );
    }
}

#[test]
fn forward_constant_references_preserve_the_value_at_every_use() {
    let source = r#"
let total = sum + sum
let sum = first + second
let first = base.saturatingAdd(1)
let second = (base &+ 3)
let base: UInt8 = 19
let bounds: (UInt8, UInt8) = (first, second)
func read(_ n: UInt8 = total) -> UInt8 { n }
func main() {
    let (low, high) = bounds
    print(low)
    print(high)
    print(read())
}
"#;
    both_backends("forward_constants", source, "20\n22\n84\n");
}

#[test]
fn folded_numbers_match_runtime_expressions_and_defaults() {
    let source = r#"
let byte = UInt8.max == 255
let half = UInt16.min == 0
let word = UInt32.max != 0xFFFF_FFFF
let wide = UInt64.max == 0xFFFF_FFFF_FFFF_FFFF
let signed = Int8.min == -128
let next = UInt8.max &+ 1 == 0
let previous = Int8.min &- 1 == 127
let sum = Int16(2) + 3 == 5
let reduced = UInt32(4294967296 % 3)
struct Defaults {
    let flag: Bool = UInt8.max == 255
}
func compare(_ flag: Bool = Int8.max == (126 + 1), _ value: Int8 = Int8(128 - 1)) -> Bool {
    flag && value == 127
}
func main() {
    print(byte)
    print(half)
    print(word)
    print(wide)
    print(signed)
    print(next)
    print(previous)
    print(sum)
    print(reduced)
    print(Defaults().flag)
    print(compare())
    precondition(byte == (UInt8.max == 255))
    precondition(wide == (UInt64.max == 0xFFFF_FFFF_FFFF_FFFF))
    precondition(next == (UInt8.max &+ 1 == 0))
    precondition(previous == (Int8.min &- 1 == 127))
    precondition(reduced == UInt32(4294967296 % 3))
}
"#;
    both_backends(
        "folded_numbers",
        source,
        "true\ntrue\nfalse\ntrue\ntrue\ntrue\ntrue\ntrue\n1\ntrue\ntrue\n",
    );
}

#[test]
fn aliases_preserve_position_across_nested_relay_break_and_return() {
    let source = format!(
        r#"
struct Relay<S> {{ let source: S }}
impl<S: Sequence> Sequence for Relay<S> {{
    func iter() -> S.Iter {{ self.source.iter() }}
}}
func first<S: Iterable>(_ seq: S) -> S.Item? {{
    for n in seq {{ return .some(n) }}
    return nil
}}
func main() {{
    var items = ["a", "b", "c", "d"]
    let original = items.iter()
    let alias = {}original{}.iter()
    items[1] = "new"
    print(first(alias).unwrapOr("?"))
    for x in original {{
        print(x)
        break
    }}
    print(alias.next().unwrapOr("?"))
    print(first(original).unwrapOr("?"))
    precondition(alias.next().isNone && original.next().isNone)
    print(items[1])
}}
"#,
        "Relay(source: ".repeat(24),
        ")".repeat(24)
    );
    both_backends("aliases", &source, "a\nb\nc\nd\nnew\n");
}

#[test]
fn original_iterator_stress_has_a_separate_pull_count_and_checksum_oracle() {
    let source = include_str!("../../../stress/iterator_resume.finch");
    let expected = "ok iterator_resume pulls=32769 checksum=134217728\n";
    let output = interpret(source, &["--compare", "--stats"]);
    succeeds(&output, expected);
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(
        report.contains("MIR baseline") && report.contains("MIR optimized"),
        "{report}"
    );
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile("iterator_resume", source, release);
        succeeds(
            &common::run_bounded(&mut Command::new(exe), Duration::from_secs(60)),
            expected,
        );
    }
}

#[test]
fn main_result_stderr_and_exit_are_only_observed_once() {
    let out = interpret(
        r#"func main() -> Result<Void, String> { .err("oops") }"#,
        &["--compare"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"oops\n");
}

#[test]
fn source_diagnostic_includes_failing_operation_caller_and_prior_output() {
    let out = interpret(
        "func half(_ n: Int) -> Int {\n    100 / n\n}\nfunc main() {\n    print(2)\n    print(half(0))\n}\n",
        &["--compare", "--trace"],
    );
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"2\n");
    let message = String::from_utf8_lossy(&out.stderr);
    for part in [
        "division by zero",
        "sample.finch:2:5",
        "100 / n",
        "called from finch_main",
        "sample.finch:6:11",
        "MIR trace (baseline",
        "MIR trace (optimized",
    ] {
        assert!(message.contains(part), "{message}");
    }
    assert!(!message.contains("disagree"));
}

#[test]
fn comparison_holds_assertions_constant() {
    let src = "func main() {\n    assert(false)\n    print(42)\n}";
    let out = interpret(src, &["--compare"]);
    assert!(!out.status.success());
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("assertion failed") && !message.contains("disagree"),
        "{message}"
    );
    succeeds(&interpret(src, &["--release", "--compare"]), "42\n");
}

#[test]
fn endian_words_use_byte_offsets_and_leave_the_original_unchanged() {
    both_backends(
        "endian_words",
        r#"
import endian
func main() {
    let prefix: [UInt8] = [0xee]
    let short = endian.appendU16(0x1234, to: prefix, order: .big)
    let mid = endian.appendU32(0x0102_0304, to: short, order: .little)
    let frame = endian.appendU64(0xfedc_ba98_7654_3210, to: mid, order: .big)
    precondition(prefix.count == 1 && short.count == 3 && mid.count == 7)
    precondition(endian.readU16(frame, at: 1, order: .little) == .some(0x3412))
    precondition(endian.readU32(frame, at: 3, order: .big) == .some(0x0403_0201))
    precondition(endian.readU64(frame, at: 7, order: .little) == .some(0x1032_5476_98ba_dcfe))
    let a = endian.writeI16(-2, into: frame, at: 1, order: .little).unwrapOr([])
    let b = endian.writeU32(0x0506_0708, into: a, at: 3, order: .big).unwrapOr([])
    let c = endian.writeU64(UInt64.max, into: b, at: 7, order: .little).unwrapOr([])
    precondition(endian.readI16(c, at: 1, order: .little) == .some(-2))
    precondition(endian.readU32(c, at: 3, order: .little) == .some(0x0807_0605))
    precondition(endian.readU64(c, at: 7, order: .big) == .some(UInt64.max))
    precondition(endian.readU64(frame, at: 7, order: .big) == .some(0xfedc_ba98_7654_3210))
    for offset in [-1, 8, Int.max] {
        precondition(endian.readU64(c, at: offset, order: .big).isNone)
        precondition(endian.writeU64(0, into: c, at: offset, order: .big).isNone)
    }
    print(c.count)
}
"#,
        "15\n",
    );
}

#[test]
fn binary32_conversions_and_decimal_parsing_preserve_float_bits() {
    both_backends(
        "float_words",
        r#"
import endian
import strings
func main() {
    let words: [UInt32] = [0, 0x8000_0000, 1, 0x7f80_0000, 0xff80_0001, 0x7fc1_2345]
    for word in words {
        let wide = Float32.fromBits(word).toFloat64()
        precondition(Float32.fromFloat64(wide).toBits() == word)
    }
    let tie = Float64.fromBits(0x3ff0_0000_1000_0000)
    precondition(Float32.fromFloat64(tie).toBits() == 0x3f80_0000)
    let tinyPayload = Float64.fromBits(0xfff0_0000_0000_0001)
    precondition(Float32.fromFloat64(tinyPayload).toBits() == 0xff80_0001)
    precondition(Float64.parse("+.25e2") == .ok(25.0))
    let zero = Float64.parse("-1e-500").unwrapOr(1.0)
    precondition(zero.toBits() == 0x8000_0000_0000_0000)
    for bad in ["NaN", "inf", "1e999", " 1", "1_2", "1e"] {
        precondition(Float64.parse(bad).isErr)
    }
    print(words.count)
}
"#,
        "6\n",
    );
}

#[test]
fn scalar_conversions_preserve_pack_specifiers_and_non_ascii_text() {
    both_backends(
        "scalar_pack",
        r#"
import bytes
import strings
func main() {
    let data = bytes.pack(">HI", [.u16(0x0102), .u32(0xaabb_ccdd)]).unwrapOr([])
    precondition(data == [1, 2, 0xaa, 0xbb, 0xcc, 0xdd])
    let bird = strings.chr(0x1f426).unwrapOr("?")
    precondition(strings.ord(bird) == .some(0x1f426))
    for bad in [-1, 0xd800, 0xdfff, 0x110000, Int.max] {
        precondition(strings.chr(bad).isNone)
    }
    let text = "Finch " + bird
    print(String.fromScalars(text.scalars.toArray()))
}
"#,
        "Finch 🐦\n",
    );
}

#[test]
fn an_unreached_unsupported_call_is_harmless_but_a_spawn_stops_execution() {
    let src = r#"
import process
func plus(_ n: Int) -> Int { n + 1 }
func main() {
    if process.args().contains("--spawn") {
        par let x = plus(4)
        print(x)
    } else {
        print(4)
    }
}"#;
    succeeds(&interpret(src, &["--compare"]), "4\n");
    let out = interpret(src, &["--compare", "--", "--spawn"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("unsupported in the MIR interpreter") && message.contains("par let"),
        "{message}"
    );
}

#[test]
fn entry_releases_an_owned_non_status_result_once() {
    let source = r#"
class Ticket { let number: Int }
impl Drop for Ticket {
    func drop() { let _ = self.number }
}
func main() -> Ticket {
    print(42)
    return Ticket(number: 1)
}
"#;
    both_backends("entry_drop", source, "42\n");
    let output = interpret(source, &["--compare", "--stats"]);
    succeeds(&output, "42\n");
    let stats = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stats.matches("drops=1").count(), 2, "{stats}");
}

#[test]
fn runs_selected_finch_tests_and_explains_a_failed_expectation() {
    let src = r#"
@Test
func resume() {
    let c = [4, 5].iter()
    #expect(c.next() == .some(4))
    #expect(c.next() == .some(5))
}
@Test
func fail() {
    let n = 41
    #expect(n == 42)
}"#;
    let out = interpret(src, &["--test", "--compare", "--filter", "resume"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(common::passed_count(&stdout), Some(1));
    assert!(stdout.contains("resume") && !stdout.contains("fail"));
    let out = interpret(src, &["--test", "--compare"]);
    assert!(!out.status.success());
    let message = String::from_utf8_lossy(&out.stderr);
    for part in [
        "#expect(n == 42)",
        "n was 41",
        "expected 42",
        "sample.finch:",
    ] {
        assert!(message.contains(part), "{message}");
    }
    let returns = r#"
@Test func works() -> Result<Void, String> { .ok(()) }
@Test func stops() -> Result<Void, String> { .err("no file") }"#;
    let out = interpret(returns, &["--test", "--compare", "--filter", "works"]);
    assert!(out.status.success(), "{out:?}");
    let out = interpret(returns, &["--test", "--compare"]);
    assert!(!out.status.success());
    let message = String::from_utf8_lossy(&out.stderr);
    let expected = "test stops returned an error\n  error was \"no file\"";
    assert!(message.contains(expected), "{message}");
    let none = interpret(src, &["--test", "--filter=unknown"]);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("no Finch tests match"));
}

#[test]
fn bounds_a_finch_loop_and_rejects_mistyped_flags() {
    let src = "func main() { while true {} }";
    let out = interpret(src, &["--steps=40", "--trace"]);
    assert!(!out.status.success());
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("step limit of 40") && message.contains("last 32 steps"),
        "{message}"
    );
    for flags in [
        &["--steps", "0"][..],
        &["--steps"],
        &["--filter=x"],
        &["--other"],
    ] {
        let out = interpret(src, flags);
        assert!(!out.status.success(), "{out:?}");
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn last_release_observes_the_replacement_and_weak_invalidation() {
    both_backends(
        "weakreplace",
        r#"
import sync
let drops = Atomic(0)
class Book { var items: [Int: Page] = [:] }
class Marker { weak var page: Page? = nil }
class Page {
    let number: Int
    let marker: Marker
    weak var book: Book? = nil
}
impl Drop for Page {
    func drop() {
        precondition(self.marker.page.isNone)
        if let owner = self.book {
            precondition(owner.items[0]?.number == .some(2))
        }
        _ = drops.add(1)
    }
}
func watching(_ book: Book) -> Page {
    let first = Page(number: 1, marker: Marker())
    first.marker.page = .some(first)
    first.book = .some(book)
    return first
}
func replace() {
    let book = Book()
    book.items[0] = watching(book)
    precondition(drops.read() == 0)
    book.items[0] = Page(number: 2, marker: Marker())
    print(drops.read())
}
func main() {
    replace()
    print(drops.read())
}
"#,
        "1\n2\n",
    );
}

#[test]
fn collection_snapshots_pair_entries_and_preserve_absent_vs_nil() {
    both_backends(
        "tables",
        r#"
func main() {
    var byKey: [String: Int?] = [:]
    byKey["a"] = nil
    byKey["b"] = .some(3)
    let original = byKey
    var ids = Set<Int>()
    ids = ids.inserting(3).inserting(5)
    let cursor = ids.iter()
    ids = ids.removing(5)
    byKey = byKey.removing("b")
    byKey["a"] = .some(7)
    precondition(original["a"] == .some(nil) && byKey["b"] == nil)
    precondition("a" < "b")
    var total = 0
    for (name, score) in original {
        precondition(original[name] == .some(score))
        total += score ?? 0
    }
    for n in cursor { total += n }
    print(total)
    print(ids.count)
    print(byKey.count)
}
"#,
        "11\n1\n1\n",
    );
}

#[test]
fn sibling_drop_hooks_use_the_native_worklist_order_and_bounded_depth() {
    both_backends(
        "drop_reverse",
        r#"
import sync
let count = Atomic(0)
class Ticket { let number: Int }
impl Drop for Ticket {
    func drop() {
        precondition(count.fetchAdd(1) == 1099 - self.number)
    }
}
func useAll(_ n: Int) {
    var tickets: [Ticket] = []
    for i in 0..<n {
        tickets = tickets.appending(Ticket(number: i))
    }
    precondition(tickets.count == n)
}
func main() {
    useAll(1100)
    print(count.read())
}
"#,
        "1100\n",
    );
}

#[test]
fn indexed_writes_run_finch_key_callbacks_before_publishing_replacements() {
    let source = include_str!("../../../stress/indexed_writes.finch");
    both_backends(
        "indexed_writes",
        source,
        "ok indexed_writes keys=4096 reads=2048 replacements=64\n",
    );
}

#[test]
fn a_cycle_releases_an_acyclic_resource_after_invalidating_weak_links() {
    let source = r#"
import sync
let drops = Atomic(0)
class Leaf {
    let id: Int
    weak var owner: Link? = nil
}
impl Drop for Leaf {
    func drop() {
        precondition(self.id == 42)
        precondition(self.owner.isNone)
        _ = drops.add(1)
    }
}
class Link {
    let leaf: Leaf
    var next: Link? = nil
}
func build() {
    let item = Link(leaf: Leaf(id: 42))
    item.leaf.owner = .some(item)
    item.next = .some(item)
}
func main() {
    build()
    print(drops.read())
}
"#;
    // The count is printed before exit. The collector then removes the
    // Link, invalidates Leaf.owner and queues the hook exactly once.
    both_backends("cycle_resource", source, "0\n");
    let out = interpret(source, &["--compare", "--stats"]);
    succeeds(&out, "0\n");
    let stats = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stats.matches("drops=1").count(), 2, "{stats}");
}

#[test]
fn array_and_keyed_edits_agree_on_order_and_missing_positions() {
    let source = r#"
class Node { let id: Int }
struct Key: Equatable, Hashable { let id: Int }
class Box { var nodes: [Node] = []
  var keyed: [Key: Node] = [:] }
func main() {
    let box = Box()
    for i in 0..<4 { box.nodes = box.nodes.inserting(Node(id: i), at: i / 2) }
    let old = box.nodes
    box.nodes = box.nodes.removing(at: 1).removingFirst()
    box.nodes = box.nodes.removing(at: 9).inserting(Node(id: 8), at: -3)
    box.nodes = box.nodes.replacing(at: 1, with: Node(id: 7))
    box.nodes = box.nodes.removingLast()
    print(old.map { n in f"{n.id}" }.join(","))
    print(box.nodes.map { n in f"{n.id}" }.join(","))
    box.keyed = box.keyed.inserting(Node(id: 1), forKey: Key(id: 1))
    box.keyed[Key(id: 1)] = Node(id: 2)
    box.keyed = box.keyed.removing(Key(id: 1))
    print(f"{box.keyed.count} {box.nodes.removingLast().removingLast().count}")
}
"#;
    both_backends("collection_edits", source, "1,3,2,0\n8,7\n0 0\n");
}

/// Every reader of an old value must keep it, wherever the update is written.
/// An update that returns early leaves everything as it was.
#[test]
fn updates_inside_other_values_keep_every_other_copy_intact() {
    let source = r#"
struct Part { let id: Int
    let items: [Int]
    let name: String = "n" }
struct Queue<T: Send> { let front: [T]
    let back: [T] }
func push<T: Send>(_ queue: Queue<T>, _ value: T) -> Queue<T> {
    Queue(front: queue.front, back: queue.back.appending(value))
}
func both(_ items: [Int]) -> ([Int], [Int]) { (items.appending(1), items.appending(2)) }
func dropLast(_ items: [Int]) -> [Int] { return items.removing(at: items.count - 1) }
func show(_ items: [Int]) { print(f"{items!r}") }
func fails(_ x: Int) -> Result<Int, String> { if x < 0 { .err("no") } else { .ok(x) } }

class Bag {
    var byId: [Int: [Int]] = [:]
    var maybe: [Int]? = nil
    var pair: (Int, [Int]) = (0, [])
    var part: Part = Part(id: 0, items: [])
    var queue: Queue<String> = Queue(front: [], back: [])
    var grid: [[[Int]]] = [[[]]]
    var text: String = "a"
}
impl Bag {
    func reset() -> Int { self.byId = [1: [50]]
        self.maybe = nil
        self.part = Part(id: 9, items: [90])
        return 7 }
    func early(_ x: Int) -> Result<Void, String> {
        self.byId[1] = self.byId.get(1, default: []).appending(fails(x)?)
        self.part = Part(id: 5, items: self.part.items.appending(fails(x)?))
        self.pair = (5, self.pair.1.appending(fails(x)?))
        self.grid[0][0] = self.grid[0][0].appending(fails(x)?)
        return .ok(())
    }
}

func main() {
    let bag = Bag()
    for i in 0..<3 { bag.byId[1] = bag.byId.get(1, default: []).appending(i) }
    let byId = bag.byId
    let row = bag.byId.get(1, default: [])
    bag.byId[1] = (bag.byId[1] ?? []).appending(3)
    if let held = bag.byId[1] {
        bag.byId[1] = held.appending(4)
        show(held)
    }
    bag.byId[2] = (bag.byId[1] ?? []).appending(5)
    show(byId.get(1, default: []))
    show(row)
    show(bag.byId.get(1, default: []))
    show(bag.byId.get(2, default: []))

    bag.maybe = .some([1])
    let maybe = bag.maybe
    if let held = bag.maybe { bag.maybe = .some(held.appending(2)) }
    show(maybe ?? [])
    show(bag.maybe ?? [])

    let pair = bag.pair
    bag.pair = (bag.pair.0 + 1, bag.pair.1.appending(bag.pair.0))
    bag.pair = (bag.pair.1.count, bag.pair.1.appending(bag.pair.1.count))
    print(f"{pair.0} {pair.1.count} {bag.pair.0}")
    show(bag.pair.1)
    bag.pair = (bag.pair.0, both(bag.pair.1).1)
    show(bag.pair.1)

    let part = bag.part
    bag.part = Part(id: bag.part.items.count, items: bag.part.items.appending(1).appending(2))
    bag.part = Part(id: bag.part.items.count, items: dropLast(bag.part.items), name: bag.part.name + "!")
    print(f"{part.items.count} {bag.part.id} {bag.part.name}")
    show(bag.part.items)

    let queue = push(bag.queue, "a")
    bag.queue = push(push(queue, "b"), "c")
    bag.queue = push(bag.queue, bag.queue.back[0])
    print(f"{queue.back.join("")} {bag.queue.back.join("")}")

    let grid = bag.grid
    bag.grid[0][0] = bag.grid[0][0].appending(1)
    let inner = bag.grid[0]
    bag.grid[0][0] = bag.grid[0][0].appending(2)
    bag.grid[0][0][0] = 8
    print(f"{grid[0][0].count} {inner[0].count} {bag.grid[0][0].count} {bag.grid[0][0][0]} {inner[0][0]}")

    // An operand can replace the value that is being updated.
    bag.byId[1] = bag.byId.get(1, default: []).appending(bag.reset())
    show(bag.byId.get(1, default: []))
    bag.maybe = .some([1, 2])
    if let held = bag.maybe { bag.maybe = .some(held.appending(bag.reset())) }
    show(bag.maybe ?? [])
    bag.part = Part(id: 1, items: bag.part.items.appending(bag.reset()))
    show(bag.part.items)
    var local = [1]
    local = both(local).0.appending({ () -> Int in local = [5]
        return local.count }())
    show(local)

    print(f"{bag.early(-1).isErr} {bag.byId.get(1, default: []).count} {bag.part.id} {bag.pair.0}")
    print(f"{bag.early(6).isOk} {bag.byId.get(1, default: []).count} {bag.part.id} {bag.pair.0}")

    let text = bag.text
    bag.text = f"{bag.text}{bag.text}-{bag.text.count}"
    bag.text += bag.text
    bag.text = bag.text + text
    print(f"{text} {bag.text}")

    print("done")
}
"#;
    both_backends(
        "updates_inside_other_values",
        source,
        concat!(
            "[0, 1, 2, 3]\n[0, 1, 2]\n[0, 1, 2]\n[0, 1, 2, 3, 4]\n[0, 1, 2, 3, 4, 5]\n",
            "[1]\n[1, 2]\n0 0 1\n[0, 1]\n[0, 1, 2]\n0 2 n!\n[1]\na abca\n0 1 2 8 1\n",
            "[0, 1, 2, 3, 4, 7]\n[1, 2, 7]\n[90, 7]\n[1, 1, 1]\n",
            "true 1 1 1\ntrue 2 5 5\na aa-1aa-1a\ndone\n",
        ),
    );
}

/// The snapshot behind a `copy` can be the last owner of the value being
/// replaced. It is released after the store, however the result gets there.
#[test]
fn copies_of_the_assigned_value_can_be_chained_and_nested() {
    let source = r#"
struct R { let route: String
    let tags: [String]
    let limit: Int }
impl R { func named(_ s: String) -> R { self.copy(route: s) } }
struct Box { let r: R
    let n: Int }
func id(_ r: R) -> R { r }
func main() {
    var x = R(route: "start", tags: ["a"], limit: 8)
    var b = Box(r: x, n: 1)
    var o: R? = .some(x)
    var p = (x, 1)
    for i in 0..<4 {
        x = x.copy(route: f"n{i}").copy(limit: i)
        x = (x.copy(route: "t"), 1).0
        x = id(x.copy(limit: x.limit + 1))
        x = x.named("q").named(x.route + "z").copy(tags: x.tags.appending("b"))
        x = [x.copy(limit: 5)][0]
        x = if i > 1 { x.copy(limit: 6) } else { x.copy(limit: 7) }
        x = (o ?? x).copy(limit: 9)
        x = { x.copy(limit: x.limit + 1) }()
        b = b.copy(r: b.r.copy(limit: b.r.limit + 1), n: 2)
        b = Box(r: b.r.copy(route: "bb"), n: b.n)
        if let v = o { o = .some(v.copy(tags: v.tags.appending("o"))) }
        o = .some((o ?? x).copy(route: "oo"))
        p = (p.0.copy(limit: p.1), p.0.limit + 1)
    }
    print(f"{x.route} {x.tags!r} {x.limit} {b.r.route} {b.r.limit} {b.n} {(o ?? x).tags!r} {p.0.limit} {p.1}")
}
"#;
    both_backends(
        "chained_copies",
        source,
        "oo [\"a\", \"o\", \"o\", \"o\"] 10 bb 12 2 [\"a\", \"o\", \"o\", \"o\", \"o\"] 10 3\n",
    );
}

/// A bad index traps before later operands run and before anything changes.
#[test]
fn an_update_with_a_bad_index_traps_in_source_order() {
    let source = r#"
struct Part { let items: [Int]
    let count: Int }
class Bag { var part: Part }
func note() -> Int { print("later")
    return 1 }
func main() {
    let bag = Bag(part: Part(items: [1], count: 0))
    bag.part = Part(items: bag.part.items.replacing(at: 0, with: 2), count: note())
    print(bag.part.items[0])
    bag.part = Part(items: bag.part.items.replacing(at: 5, with: 3), count: note())
}
"#;
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile("bad_index", source, release);
        let native = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        let interpreted = interpret(source, if release { &["--release"] } else { &[] });
        for out in [native, interpreted] {
            assert!(!out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "later\n2\n");
        }
    }
}

/// An operand after an update can read the same field again. Compare each
/// combination with a program that saves both operands in variables first.
/// The value read is not used afterwards, so its storage may be reused.
#[test]
fn a_later_operand_reads_the_value_from_before_the_update() {
    let parts = [
        ("P(xs: [0, 1, 2], n: 1)", "root", ["root = ", ""]),
        (
            "Q(p: P(xs: [0, 1, 2], n: 1), k: 2)",
            "root.p",
            ["root.p = ", ""],
        ),
        (
            "(P(xs: [0, 1, 2], n: 1), 2)",
            "root.0",
            ["root = (", ", 2)"],
        ),
    ];
    let updates = [
        "PART.xs.appending(4)",
        "PART.xs.replacing(at: 1, with: 8).appending(5)",
        "PART.xs.appending(4).replacing(at: 0, with: 9)",
        "pushed(PART.xs.removingLast(), 6).replacing(at: 0, with: 7)",
        "pushed(PART.xs, 6)",
    ];
    let reads = ["PART.xs", "PART.xs.appending(2)", "[PART.xs.count]"];
    let results = [
        "return (UPDATE, READ)",
        "let r = Pair(a: UPDATE, b: READ)\n    return (r.a, r.b)",
        "let r = Pair(a: [], b: []).copy(a: UPDATE, b: READ)\n    return (r.a, r.b)",
        "let r = (PART.copy(xs: UPDATE).copy(n: 3), READ)\n    return (r.0.xs, r.1)",
        "let r = (PART.adding(4).copy(n: 3), READ)\n    return (r.0.xs, r.1)",
        "let r = (Pair(a: [], b: []).with(UPDATE).copy(b: [1]), READ)\n    return (r.0.a, r.1)",
        "BEFOREP(xs: UPDATE, n: READ.count)AFTER\n    return (PART.xs, [PART.n])",
        "BEFOREPART.adding(3).copy(xs: UPDATE, n: READ.count)AFTER\n    return (PART.xs, [PART.n])",
    ];
    let mut functions = String::new();
    let mut calls = String::new();
    let mut count = 0;
    for (start, part, [before, after]) in parts {
        for (update, read) in updates
            .iter()
            .flat_map(|update| reads.map(|read| (update, read)))
        {
            // One large `main` would take most of the compile time.
            functions += &format!("func check{count}() {{\n");
            calls += &format!("    check{count}()\n");
            let mut cases = String::new();
            for result in results {
                let direct = result.replace("UPDATE", update).replace("READ", read);
                let saved = result.replace("UPDATE", "u").replace("READ", "r0");
                for (name, body) in [
                    ("direct", direct),
                    (
                        "saved",
                        format!("let u = {update}\n    let r0 = {read}\n    {saved}"),
                    ),
                ] {
                    cases += &format!(
                        "func {name}{count}() -> ([Int], [Int]) {{\n    var root = {start}\n    {}\n}}\n",
                        body.replace("BEFORE", before)
                            .replace("AFTER", after)
                            .replace("PART", part)
                    );
                }
                functions += &format!(
                    "    if direct{count}() != saved{count}() {{ print(\"{count}: {} {}\") }}\n",
                    result.lines().next().unwrap_or_default(),
                    update.replace("PART", part),
                );
                count += 1;
            }
            functions += &format!("}}\n{cases}");
        }
    }
    let source = format!(
        "struct P {{ let xs: [Int]\n    let n: Int }}\n\
         impl P {{ func adding(_ x: Int) -> P {{ self.copy(xs: self.xs.appending(x)) }} }}\n\
         struct Q {{ var p: P\n    let k: Int }}\n\
         struct Pair {{ let a: [Int]\n    let b: [Int] }}\n\
         impl Pair {{ func with(_ a: [Int]) -> Pair {{ self.copy(a: a.appending(0)) }} }}\n\
         func pushed(_ xs: [Int], _ x: Int) -> [Int] {{ xs.appending(x) }}\n\
         {functions}func main() {{\n{calls}    print({count})\n}}\n"
    );
    both_backends("later_reads", &common::folded(&source), "360\n");
}

/// The interpreter reports a claim that is lost or released twice, whether
/// an operand is used again, used for the last time or on both sides.
#[test]
fn set_algebra_accounts_for_every_operand() {
    let source = r#"
func sorted(_ set: Set<Int>) -> String {
    var found = ""
    for i in 0..<9 { if set.contains(i) { found += f"{i}" } }
    return found
}
func made(_ items: [Int]) -> Set<Int> { Set.from(items) }
func last(_ items: [Int], _ more: [Int]) -> String {
    let a = made(items)
    let b = made(items)
    let c = made(items)
    let d = made(items)
    let other = made(more)
    return f"{sorted(a.union(other))} {sorted(b.intersection(other))} {sorted(c.subtracting(other))} {sorted(d.symmetricDifference(other))}"
}
func main() {
    let left = made([1, 2, 3])
    for more in [[3, 4], [2], [1, 2, 3, 4], []] {
        let right = made(more)
        print(f"{sorted(left.union(right))} {sorted(left.intersection(right))} {sorted(left.subtracting(right))} {sorted(left.symmetricDifference(right))}")
        print(last([1, 2, 3], more))
        print(last(more, [1, 2, 3]))
        assert(sorted(left) == "123" && right.count == more.count)
    }
    print(f"{sorted(left.union(left))} {sorted(left.intersection(left))} {sorted(left.subtracting(left))}|{sorted(left.symmetricDifference(left))}")
    let alias = left
    print(f"{sorted(left.subtracting(alias))}|{sorted(alias)}")
}
"#;
    both_backends(
        "set_algebra",
        source,
        concat!(
            "1234 3 12 124\n1234 3 12 124\n1234 3 4 124\n",
            "123 2 13 13\n123 2 13 13\n123 2  13\n",
            "1234 123  4\n1234 123  4\n1234 123 4 4\n",
            "123  123 123\n123  123 123\n123   123\n",
            "123 123 |\n|123\n",
        ),
    );
}

/// The first assignment creates the cell that the closure shares, on every
/// path and once per loop turn.
#[test]
fn closures_share_a_variable_assigned_after_its_declaration() {
    let source = r#"
class Bird { let id: Int }
func branches(_ flag: Bool) -> Int {
    var total: Int
    if flag { total = 10 } else { total = 20 }
    let add = { total = total + 1 }
    add()
    total = total + 100
    add()
    return total
}
func loops() -> [Int] {
    var readers: [() -> Int] = []
    for i in 0..<3 {
        var seen: Int
        seen = i
        readers = readers.appending({ seen = seen + 10
            return seen })
        seen = seen + 1
    }
    return readers.map { r in r() + r() }
}
func objects() -> (Int, String) {
    var bird: Bird
    var name: String
    (bird, name) = (Bird(id: 7), "wren")
    let swap = { bird = Bird(id: bird.id + 1)
        name = name + "!" }
    swap()
    swap()
    return (bird.id, name)
}
func unused(_ flag: Bool) -> Int {
    var total: Int
    if flag { return 0 }
    total = 5
    [1, 2].forEach { n in total = total + n }
    return total
}
func inside() -> Int {
    let outer = { () -> Int in
        var n: Int
        n = 1
        let bump = { n = n * 3 }
        bump()
        bump()
        return n
    }
    return outer()
}
func matched(_ x: Int?) -> Int {
    var n: Int
    match x { case .some(let v) => { n = v }
        case .none => { n = -1 } }
    let bump = { n = n + 1 }
    bump()
    return n
}
func main() {
    print(f"{branches(true)} {branches(false)} {loops()!r}")
    let (id, name) = objects()
    print(f"{id} {name}")
    print(f"{unused(false)} {unused(true)} {inside()} {matched(.some(4))} {matched(nil)}")
}
"#;
    both_backends(
        "late_values",
        source,
        "112 122 [32, 34, 36]\n9 wren!!\n8 0 9 5 0\n",
    );
}
