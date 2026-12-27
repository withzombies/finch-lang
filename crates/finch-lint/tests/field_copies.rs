//! `L0034`: a method copies the collection in a field, because of something
//! that it runs. The warning names what that is and where.

#![allow(clippy::expect_used, clippy::panic)]

use finch_lint::{ColorMode, LintConfig, lint_source};

/// `finchc/tests/fields_in_place.rs` checks that the compiler copies there too.
const PROGRAM: &str = include_str!("fixtures/field_copies.finch");

fn reported(source: &str) -> (Vec<usize>, String) {
    let report = lint_source("shop.finch", source, &LintConfig::new());
    let shown = report.render(ColorMode::Plain);
    assert!(!report.has_errors(), "{shown}");
    let found = report.diagnostics.diagnostics().iter();
    let mut lines: Vec<_> = found
        .filter(|d| d.code.is_some_and(|code| code.as_str() == "L0034"))
        .filter_map(|d| d.primary_span())
        .map(|span| source[..span.start.0 as usize].lines().count())
        .collect();
    lines.sort_unstable();
    (lines, shown)
}

#[test]
fn a_change_that_copies_is_reported_and_a_quiet_one_is_not() {
    let (lines, shown) = reported(PROGRAM);
    let marked = PROGRAM.lines().zip(1..);
    let wanted: Vec<_> = marked
        .filter(|(line, _)| line.ends_with("// copies"))
        .map(|(_, number)| number)
        .collect();
    assert_eq!(lines, wanted, "{shown}");
}

#[test]
fn the_message_leads_to_the_line_in_the_helper() {
    let source = "import tasks
import time
struct Bag { let items: [Int] = [] }
impl Bag {
    func adding(_ n: Int) -> Bag {
        note(n)
        let items = self.items.appending(n)
        return self.copy(items: items)
    }
}
func note(_ n: Int) {
    tasks.sleep(time.Duration.milliseconds(n))
}
actor Desk { var bag: Bag = Bag() }
impl Desk {
    func add(_ n: Int) { self.bag = self.bag.adding(n) }
}
func main() { Desk().add(1) }
";
    let (lines, shown) = reported(source);
    assert_eq!(lines, [16], "{shown}");
    for text in [
        "this copies the whole collection, because `bag` keeps the old value while `adding` runs",
        "shop.finch:16:26",
        "12 |     tasks.sleep(",
        "this can wait or start a task",
        "do this before or after the change, outside of `adding`",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
}
