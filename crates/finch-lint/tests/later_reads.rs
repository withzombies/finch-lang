//! `L0033`: a change copies a collection because of a later read.
//!
//! `stress/updates-in-place/lint.py` runs the same bodies and compares the
//! copies that they make with what is reported.

#![allow(clippy::expect_used, clippy::panic)]

use finch_lint::{ColorMode, LintConfig, lint_source};

const PROGRAMS: &str = include_str!("../../../stress/updates-in-place/later_reads.finch");

/// The lines with a warning, and the whole report.
fn reported(source: &str) -> (Vec<usize>, String) {
    let report = lint_source("later_reads.finch", source, &LintConfig::new());
    let shown = report.render(ColorMode::Plain);
    assert!(!report.has_errors(), "{shown}");
    let found = report.diagnostics.diagnostics().iter();
    let mut lines: Vec<_> = found
        .filter(|d| d.code.is_some_and(|code| code.as_str() == "L0033"))
        .filter_map(|d| d.primary_span())
        .map(|span| source[..span.start.0 as usize].lines().count())
        .collect();
    lines.sort_unstable();
    (lines, shown)
}

#[test]
fn a_change_that_copies_because_of_a_later_read_is_reported() {
    let (lines, shown) = reported(PROGRAMS);
    let wanted: Vec<_> = PROGRAMS
        .lines()
        .zip(1..)
        .filter(|(line, _)| line.ends_with("// copies"))
        .map(|(_, number)| number)
        .collect();
    assert_eq!(lines, wanted, "{shown}");
}

#[test]
fn the_message_names_both_lines() {
    let source = "struct Deck { let cards: [Int]; let left: Int }
impl Deck {
    func dealing() -> Deck {
        let cards = self.cards.removingLast()
        return self.copy(cards: cards, left: self.cards.count - 1)
    }
}
";
    let (lines, shown) = reported(source);
    assert_eq!(lines, [4], "{shown}");
    for text in [
        "its old value is needed later",
        "later_reads.finch:4:21",
        "changing it copies it",
        "the old value is read here",
        "read what you need from `self.cards` before the change",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
}

#[test]
fn one_copy_outside_a_loop_is_no_fault() {
    let source = "func both(_ items: [Int]) -> Int {
    let more = items.appending(1)
    return more.count + items.count
}
";
    assert!(reported(source).0.is_empty());
}

#[test]
fn new_values_from_one_variable_need_the_copies() {
    let source = "func longer(_ prefix: [Int], _ more: [Int]) -> [[Int]] {
    var all: [[Int]] = []
    for item in more {
        if !prefix.contains(item) { all = all.appending(prefix.appending(item)) }
    }
    return all
}
";
    assert!(reported(source).0.is_empty());
}

#[test]
fn a_comment_allows_a_copy_that_is_meant() {
    let source = "struct Deck { let cards: [Int]; let before: [Int] }
impl Deck {
    func dealing() -> Deck {
        // finch-lint: allow(collection-read-after-change)
        let cards = self.cards.removingLast()
        return Deck(cards: cards, before: self.cards)
    }
}
";
    assert!(reported(source).0.is_empty());
}

/// Each round has new variables, so the next round does not read the old value.
#[test]
fn a_variable_of_a_pattern_begins_again_in_each_round() {
    let source = "struct Bag { let items: [Int] }
func grouped(_ bags: [Bag?], _ all: [Bag]) -> Int {
    var total = 0
    for bag in bags {
        if let bag = bag {
            total += bag.items.count
            total += bag.items.appending(total).count
        }
        if case let .some(bag) = bag { total += bag.items.count + bag.items.appending(1).count }
        total += match bag {
            case let .some(bag) => bag.items.count + bag.items.appending(2).count
            case nil => 0
        }
    }
    for bag in all {
        total += bag.items.count
        total += bag.items.appending(3).count
    }
    return total
}
";
    let (lines, shown) = reported(source);
    assert!(lines.is_empty(), "{shown}");
}
