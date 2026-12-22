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
    precondition(strings.parseFloat64("+.25e2") == .some(25.0))
    let zero = strings.parseFloat64("-1e-500").unwrapOr(1.0)
    precondition(zero.toBits() == 0x8000_0000_0000_0000)
    for bad in ["NaN", "inf", "1e999", " 1", "1_2", "1e"] {
        precondition(strings.parseFloat64(bad).isNone)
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
        "#expect(n == 42) failed",
        "n was 41",
        "expected 42",
        "sample.finch:",
    ] {
        assert!(message.contains(part), "{message}");
    }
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
