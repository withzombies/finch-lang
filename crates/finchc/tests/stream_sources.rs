//! Every built-in function that takes an `Iterable`, with every kind of source.
//!
//! `streams.chain`, `merge` and `zip` once passed a string, a dictionary or a
//! cursor to the runtime as if it were a stream. The runtime took it for an
//! empty one, so the items were lost without an error.

#![allow(clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fmt::Write;
use std::process::Command;
use std::time::Duration;

use finch_sema::traits::builtin_iterable_item;
use finch_sema::{DefId, DiagnosticBag, IntKind, PackageInput, Ty, WellKnown, module_loader};

pub mod common;

const TYPES: &str = r#"
import iter
import ranges
import streams

class Countdown {
    var left: Int
}
impl Cursor for Countdown {
    func next() -> Int? {
        if self.left <= 0 { return nil }
        self.left -= 1
        return .some(self.left + 1)
    }
}
struct Rocket { let from: Int }
impl Sequence for Rocket {
    func iter() -> Countdown { Countdown(left: self.from) }
}
struct Producer { let from: Int }
impl Iterable for Producer {
    func cursor(in scope: Scope) -> Countdown { Countdown(left: self.from) }
}
func lines(_ name: String, _ items: [String]) {
    print(f"{name}: {items.sorted().join(" ")}")
}
"#;

struct Source {
    name: String,
    /// A new source for each use.
    code: String,
    items: Vec<String>,
    /// The body of a closure that turns `n` into text.
    text: &'static str,
    /// Whether two tasks may read it, which `merge` requires.
    shared: bool,
}

fn source(name: &str, code: &str, items: &[&str], shared: bool) -> Source {
    Source {
        name: name.to_owned(),
        code: code.to_owned(),
        items: items.iter().map(|&item| item.to_owned()).collect(),
        text: if name.starts_with("Dict") {
            "f\"{n.0}{n.1}\""
        } else {
            "f\"{n}\""
        },
        shared,
    }
}

/// The library types that the compiler itself can walk, by their identity.
fn built_in() -> Vec<(WellKnown, Source)> {
    let mut all = vec![
        (
            WellKnown::Utf8View,
            source("Utf8View", "\"ab\".utf8", &["97", "98"], true),
        ),
        (
            WellKnown::Utf16View,
            source("Utf16View", "\"ab\".utf16", &["97", "98"], true),
        ),
        (
            WellKnown::Utf32View,
            source("Utf32View", "\"ab\".utf32", &["97", "98"], true),
        ),
        (
            WellKnown::ScalarView,
            source("ScalarView", "\"ab\".scalars", &["a", "b"], true),
        ),
        (
            WellKnown::Stream,
            source("Stream", "[1, 2].stream()", &["1", "2"], true),
        ),
    ];
    let widths = ["", "8", "16", "32", "64"];
    for kind in widths
        .iter()
        .flat_map(|w| [format!("Int{w}"), format!("UInt{w}")])
    {
        assert!(IntKind::from_name(&kind).is_some(), "{kind}");
        for (family, operator, items) in [
            (WellKnown::Range, "..<", &["3", "4"][..]),
            (WellKnown::ClosedRange, "...", &["3", "4", "5"][..]),
        ] {
            let code = format!("({kind}(3){operator}{kind}(5))");
            all.push((
                family,
                source(&format!("{family:?}{kind}"), &code, items, true),
            ));
        }
    }
    all
}

fn sources() -> Vec<Source> {
    let mut all: Vec<_> = built_in().into_iter().map(|(_, source)| source).collect();
    all.extend([
        source("Array", "[1, 2]", &["1", "2"], true),
        source("Set", "Set.from([1, 2])", &["1", "2"], true),
        source("Dict", "[\"a\": 1, \"b\": 2]", &["a1", "b2"], true),
        source("String", "\"ab\"", &["a", "b"], true),
        source("ArrayCursor", "[1, 2].iter()", &["1", "2"], false),
        source(
            "DictCursor",
            "[\"a\": 1, \"b\": 2].iter()",
            &["a1", "b2"],
            false,
        ),
        source("StringCursor", "\"ab\".iter()", &["a", "b"], false),
        source("RangeCursor", "(1...2).iter()", &["1", "2"], false),
        source("View", "[1, 2].view()", &["1", "2"], false),
        source("Pull", "iter.pullSequence([1, 2])", &["1", "2"], false),
        source("UserCursor", "Countdown(left: 2)", &["1", "2"], false),
        source("UserSequence", "Rocket(from: 2)", &["1", "2"], true),
        source("UserIterable", "Producer(from: 2)", &["1", "2"], true),
    ]);
    all
}

/// How to call each built-in function with two sources `A` of the same kind.
/// `merge` starts tasks, so its sources must be shareable.
const BUILTINS: [(WellKnown, &str, bool); 4] = [
    (WellKnown::StreamsChain, "streams.chain(A, A)", false),
    (WellKnown::StreamsMerge, "streams.merge(A, A)", true),
    (
        WellKnown::StreamsMergeCollection,
        "streams.merge([A, A])",
        true,
    ),
    (WellKnown::StreamsZip, "streams.zip(A, A)", false),
];

/// Ask the compiler which functions and types there are. A new one fails here
/// until the tables above include it.
#[test]
fn the_tables_name_every_builtin_and_every_source() {
    let input = PackageInput::single_file("all.finch", format!("{TYPES}func main() {{}}"));
    let mut problems = DiagnosticBag::new();
    let loaded = module_loader::load_package(
        &input,
        finch_sema::target_env_for(finch_sema::SemaConfig::default().target),
        &mut problems,
    );
    let checked = finch_sema::analyze_loaded_package(&loaded, &mut problems);
    assert!(!problems.has_errors(), "{:?}", problems.diagnostics());
    let bounds =
        [WellKnown::Iterable, WellKnown::Sequence, WellKnown::Cursor].map(WellKnown::def_id);
    let found: BTreeSet<_> = checked
        .ctx
        .funcs
        .values()
        .filter(|f| {
            f.generics
                .iter()
                .any(|g| g.bounds.iter().any(|b| bounds.contains(b)))
        })
        .filter_map(|f| WellKnown::from_def_id(f.def_id))
        .map(|f| format!("{f:?}"))
        .collect();
    // `iter.asStream` is the only caller of this private function, which gets
    // a function that opens the cursor instead of a source.
    let mut expected = BTreeSet::from([format!("{:?}", WellKnown::StreamFromPull)]);
    expected.extend(BUILTINS.map(|(id, ..)| format!("{id:?}")));
    assert_eq!(found, expected);

    let walked: BTreeSet<_> = (0..WellKnown::FIRST_USER_DEF)
        .filter_map(|id| WellKnown::from_def_id(DefId(id)))
        .filter(|&id| builtin_iterable_item(&Ty::well_known_opaque(id, vec![Ty::int()])).is_some())
        .map(|id| format!("{id:?}"))
        .collect();
    let named = built_in().iter().map(|(id, _)| format!("{id:?}")).collect();
    assert_eq!(walked, named);
}

#[test]
fn every_builtin_reads_every_item_of_every_source() {
    let program = String::from(TYPES);
    let mut main = String::from("func main() {\n");
    let mut expected = Vec::new();
    for source in sources() {
        let Source {
            name,
            code,
            items,
            text,
            shared,
        } = &source;
        let twice = [&items[..], items].concat();
        let pairs: Vec<_> = items.iter().map(|item| format!("{item}+{item}")).collect();
        let mut line = |label: &str, made: String, items: &[String]| {
            writeln!(main, "    lines(\"{name} {label}\", {made})").expect("write");
            let mut items = items.to_vec();
            items.sort();
            expected.push(format!("{name} {label}: {}", items.join(" ")));
        };
        for (id, call, needs_send) in BUILTINS {
            if needs_send && !shared {
                continue;
            }
            let call = call.replace('A', code);
            if id == WellKnown::StreamsZip {
                let [left, right] = ["n.0", "n.1"].map(|side| match text.contains("n.0") {
                    true => format!("f\"{{{side}.0}}{{{side}.1}}\""),
                    false => format!("f\"{{{side}}}\""),
                });
                let made = format!("{call}.map {{ n in {left} + \"+\" + {right} }}.toArray()");
                line("zip", made, &pairs);
            } else {
                line(
                    &format!("{id:?}"),
                    format!("{call}.map {{ n in {text} }}.toArray()"),
                    &twice,
                );
            }
        }
        for convert in ["iter.asStream", "ranges.stream"] {
            line(
                convert,
                format!("{convert}({code}).map {{ n in {text} }}.toArray()"),
                items,
            );
        }
        line(
            "pull",
            format!("ranges.toArray({code}).map {{ n in {text} }}"),
            items,
        );
    }
    let program = format!("{program}{main}}}\n");
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("stream_sources", &program, release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(30),
        );
        assert!(output.status.success(), "release={release}, {output:?}");
        let text = String::from_utf8(output.stdout).expect("UTF-8 output");
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            expected,
            "release={release}"
        );
    }
}

/// A source that belongs to one task is refused by the checker.
#[test]
fn merge_refuses_every_source_that_belongs_to_one_task() {
    let mut wrong = Vec::new();
    for Source {
        name, code, shared, ..
    } in sources()
    {
        for (id, call, needs_send) in BUILTINS {
            let call = call.replace('A', &code);
            let program = format!("{TYPES}func main() {{\n    let _ = {call}\n}}\n");
            let checked = finch_sema::check_source("merge.finch", &program);
            let codes: BTreeSet<_> = checked
                .diagnostics
                .diagnostics()
                .iter()
                .filter_map(|d| d.code.map(|code| code.as_str().to_owned()))
                .collect();
            let refused = needs_send && !shared;
            if codes != refused.then(|| "E0368".to_owned()).into_iter().collect() {
                wrong.push(format!("{id:?} {name}: {codes:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A cursor keeps its position, a shared one advances for both sides, and a
/// sequence opens again for each traversal.
#[test]
fn joined_cursors_keep_their_position() {
    let main = r#"
func main() {
    let cursor = [1, 2, 3, 4].iter()
    print(f"{cursor.next()!r}")
    for n in streams.chain(cursor, [9]) {
        print(n)
        if n == 2 { break }
    }
    print(f"{cursor.next()!r}")
    let same = Countdown(left: 5)
    for (a, b) in streams.zip(same, same) { print(f"{a} {b}") }
    let join: (String, String) -> Stream<String> = streams.chain
    print(join("ab", "cd").toArray().join(""))
    let twice = streams.chain(Rocket(from: 1), Rocket(from: 0))
    print(twice.toArray().count + twice.toArray().count)
}
"#;
    for release in [false, true] {
        let (dir, bin) =
            common::build_finch_profile("joined_cursors", &format!("{TYPES}{main}"), release);
        let output = common::run_bounded(
            Command::new(bin).current_dir(dir.path()),
            Duration::from_secs(30),
        );
        assert!(output.status.success(), "release={release}, {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "some(1)\n2\nsome(3)\n5 4\n3 2\nabcd\n2\n",
            "release={release}"
        );
    }
}
