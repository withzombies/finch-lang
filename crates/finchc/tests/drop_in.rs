//! Only the written type changes: the same program with a dictionary and an
//! `OrderedDict`, with a set and an `OrderedSet`, with an array and a `Deque`.
//! It prints the same both ways. The programs sort what a native type gives in
//! no fixed order. `stdlib_docs/variants.rs` compares the lists of members, so
//! a new native method is noticed.
#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use std::process::Command;

use common::{PROGRAM_LIMIT, build_finch_profile, run_bounded};

const IMPORTS: &str = "import collections\nimport json\nimport strings\nimport sync\n";

fn printed(name: &str, types: &str, program: &str, release: bool) -> String {
    let source = format!("{IMPORTS}{types}\n{program}");
    let (_directory, binary) = build_finch_profile(name, &source, release);
    let out = run_bounded(&mut Command::new(binary), PROGRAM_LIMIT);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && error.is_empty(), "{types}: {error}");
    String::from_utf8(out.stdout).expect("text")
}

fn agree(name: &str, native: &str, variant: &str, program: &str) {
    for release in [false, true] {
        let expected = printed(name, native, program, release);
        assert!(expected.lines().count() > 25, "{expected}");
        assert_eq!(printed(name, variant, program, release), expected);
    }
}

#[test]
fn an_ordered_dictionary_stands_in_for_a_dictionary() {
    agree(
        "dictionary",
        "typealias Table<K: Hashable, V> = [K: V]",
        "typealias Table<K: Hashable, V> = collections.OrderedDict<K, V>",
        include_str!("fixtures/drop_in/dictionary.finch"),
    );
}

#[test]
fn an_ordered_set_stands_in_for_a_set() {
    agree(
        "set",
        // A static method is not found through another name for `Set`.
        "typealias Bag<T: Hashable> = Set<T>
func unique(_ items: [String]) -> Set<String> { Set<String>.from(items) }",
        "typealias Bag<T: Hashable> = collections.OrderedSet<T>
func unique(_ items: [String]) -> collections.OrderedSet<String> {
    collections.OrderedSet<String>.from(items)
}",
        include_str!("fixtures/drop_in/set.finch"),
    );
}

#[test]
fn a_deque_stands_in_for_an_array() {
    agree(
        "array",
        "typealias List<T> = [T]",
        "typealias List<T> = collections.Deque<T>",
        include_str!("fixtures/drop_in/array.finch"),
    );
}
