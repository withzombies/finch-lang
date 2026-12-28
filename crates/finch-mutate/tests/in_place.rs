//! A literal that has other forms still lets the call before it work in place.
//! Otherwise a program with changes would copy a whole queue for each item.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use finch_mir::pretty::format_module;
use finch_mir::{Borrow, LowerOptions, lower_typed_package};
use finch_mutate::Kind;

/// How many values the program gives away before it makes new ones.
fn vacated(source: &str, kinds: Vec<Kind>) -> usize {
    let changed = support::changes(source, kinds);
    let options = LowerOptions {
        debug_assertions: true,
        optimize: true,
        borrow: Borrow::All,
        test_mode: false,
        holds_changes: true,
    };
    let lowered = lower_typed_package(&changed.sema.package, &options).unwrap();
    format_module(lowered.as_module())
        .matches("Vacated(")
        .count()
}

#[test]
fn a_literal_with_changes_keeps_an_update_in_place() {
    let source = "import collections
import sync

func push(_ line: sync.Mutex<collections.Deque<String>>, _ item: String) -> Bool {
    return line.withLock { items in
        if items.isEmpty { return (items, false) }
        return (items.appending(item), true)
    }
}

func main() {
    let line = sync.Mutex(collections.Deque<String>())
    _ = push(line, \"a\")
}
";
    let plain = vacated(source, Vec::new());
    assert!(plain > 0);
    let flag = Kind::named("flag").unwrap();
    assert_eq!(support::of(flag, source), ["false: true", "true: false"]);
    assert_eq!(vacated(source, vec![flag]), plain);
}
