//! Each turn of a loop makes its own objects, so it can move them into a
//! child while the children of earlier turns still run.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

const SHARED: &str = "class Parcel { var count: Int }
class Crate { var held: Parcel }
let total = Atomic(0)
func ship(_ parcel: Parcel) {
    parcel.count += 1
    _ = total.add(parcel.count)
}
func unpack(_ box: Crate) { ship(box.held) }
func next(_ n: Int) -> Parcel? { if n < 3 { .some(Parcel(count: n)) } else { nil } }
";

#[test]
fn a_new_object_can_move_into_a_child_on_every_turn() {
    let source = format!(
        "{SHARED}
func start(_ scope: Scope, _ n: Int) {{
    for i in 0..<n {{
        let parcel = Parcel(count: i)
        scope.spawn {{ ship(move parcel) }}
    }}
}}
func main() {{
    withScope {{ scope in
        for i in 0..<3 {{
            let parcel = Parcel(count: i)
            scope.spawn {{ ship(move parcel) }}
        }}
        for i in [0, 1, 2] {{
            let parcel = Parcel(count: i)
            if i == 1 {{ continue }}
            scope.spawn {{ ship(move parcel) }}
        }}
        var i = 0
        while let parcel = next(i) {{
            i += 1
            scope.spawn {{ ship(move parcel) }}
        }}
        for a in 0..<2 {{
            for b in 0..<2 {{
                let inner = Parcel(count: a)
                let outer = Crate(held: inner)
                outer.held.count += b
                scope.spawn {{ unpack(move outer) }}
                if b == 1 {{ break }}
            }}
        }}
        start(scope, 3)
    }}
    print(total.read())
}}
"
    );
    // 1+2+3 three times, 1+3, and 1+2+2+3.
    let expected = "30\n";
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile("turns", &source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}

#[test]
fn an_object_that_outlives_its_turn_stays_with_the_child() {
    let turns = [
        // Made before the loop.
        "let parcel = Parcel(count: 0)\nfor _ in 0..<3 { scope.spawn { ship(move parcel) } }",
        // Kept by a variable outside the loop.
        "var last = Parcel(count: 0)\nfor i in 0..<3 {\nlet parcel = Parcel(count: i)\nlet old = last\nlast = parcel\nscope.spawn { ship(move old) }\n}",
        // Kept by a field of an object outside the loop.
        "let box = Crate(held: Parcel(count: 0))\nfor i in 0..<3 {\nlet parcel = Parcel(count: i)\nbox.held = parcel\nscope.spawn { ship(move parcel) }\n}",
        // Made in an outer loop and moved in each turn of an inner one.
        "for i in 0..<3 {\nlet parcel = Parcel(count: i)\nfor _ in 0..<2 { scope.spawn { ship(move parcel) } }\n}",
        // Kept in an array.
        "var all: [Parcel] = []\nfor i in 0..<3 {\nlet parcel = Parcel(count: i)\nall = all.appending(parcel)\nscope.spawn { ship(move parcel) }\n}",
    ];
    for body in turns {
        let source = format!("{SHARED}\nfunc main() {{\nwithScope {{ scope in\n{body}\n}}\n}}\n");
        let checked = finch_sema::check_source("turns.finch", source.clone());
        let places: Vec<_> = checked
            .diagnostics
            .diagnostics()
            .iter()
            .filter(|d| d.code.is_some_and(|c| c.as_str() == "E0412"))
            .map(|d| &source[d.primary_span().expect("place").range()])
            .collect();
        assert!(
            !places.is_empty() && places.iter().all(|place| *place == "move"),
            "{source}\n{:#?}",
            checked.diagnostics.diagnostics()
        );
    }
}
