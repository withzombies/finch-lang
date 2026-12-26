//! The `==` or `hash` of a key finishes before a cancellation from outside
//! stops its task, also when it opens a scope or sets a time limit.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

fn finishes(release: bool) {
    let source = include_str!("../../../stress/key_callbacks.finch");
    let (_dir, program) = common::build_finch_profile("key_callbacks", source, release);
    let out = common::run_bounded(&mut Command::new(&program), Duration::from_secs(60));
    let printed = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        printed, "ok key_callbacks every key was stored and every limit arrived\n",
        "{}: {errors}",
        out.status
    );
    assert!(out.status.success(), "{}: {errors}", out.status);
}

#[test]
fn keys_finish_in_a_debug_build() {
    finishes(false);
}

#[test]
fn keys_finish_in_a_release_build() {
    finishes(true);
}

/// A generated hash passes a plain word along and makes a `Hasher` only for a
/// `hash(into:)` that a program wrote. Both ways have to give the same hash.
const MIXED: &str = r#"
struct Loose: Debug { let number: Int }
impl Equatable for Loose {
    func equals(_ other: Loose) -> Bool { self.number % 1000 == other.number % 1000 }
}
impl Hashable for Loose {
    func hash(into hasher: Hasher) { hasher.combine(self.number % 1000) }
}

enum Tree: Equatable, Hashable, Debug { case leaf  case named(Loose)  case both([Tree], Int?) }

struct Key<T: Hashable>: Equatable, Hashable {
    let name: Loose
    let tree: Tree
    let more: T
    let pair: (Bool, Float64)
}

struct Outer: Equatable, Hashable { let key: Key<Set<Int>>  let nothing: Void }

func made(_ number: Int, _ n: Int, _ more: [Int]) -> Outer {
    let tree = Tree.both([.leaf, .named(Loose(number: number)), .both([], .some(n))], nil)
    let key = Key(name: Loose(number: number), tree: tree, more: Set.from(more), pair: (n > 3, 0.5))
    return Outer(key: key, nothing: ())
}

func hashed<T: Hashable>(_ value: T) -> Int {
    let hasher = Hasher()
    value.hash(into: hasher)
    return hasher.finish()
}

func combined(_ value: Outer) -> Int {
    let hasher = Hasher()
    hasher.combine(value)
    return hasher.finish()
}

func byFields(_ value: Outer) -> Int {
    let hasher = Hasher()
    hasher.combine(value.key.name)
    value.key.tree.hash(into: hasher)
    hasher.combine(value.key.more)
    hasher.combine(value.key.pair)
    return hasher.finish()
}

func main() {
    var places: [Outer: Int] = [:]
    for n in 0..<200 { places[made(n, n, [n, 7, 9])] = n }
    var found = 0
    for n in 0..<200 {
        if places[made(n + 1000, n, [9, n, 7, 7])] == .some(n) { found += 1 }
        if places[made(n, n + 1, [9, n, 7])] != nil { found += 1000 }
    }
    let one = made(5, 2, [1, 2, 3])
    let same = made(2005, 2, [3, 2, 1])
    print(f"{places.count} {found}")
    print(f"{one == same} {hashed(one) == hashed(same)} {hashed(one) == combined(one)} {hashed(one) == byFields(one)}")
    print(hashed(one) == hashed(made(5, 3, [1, 2, 3])))
    print(Set.from([Tree.leaf, .named(Loose(number: 1)), .named(Loose(number: 1001)), .leaf]).count)
}
"#;

#[test]
fn a_hash_is_the_same_with_and_without_a_hasher() {
    let expected = "200 200\ntrue true true true\nfalse\n2\n";
    for release in [false, true] {
        let (_dir, program) = common::build_finch_profile("mixed_keys", MIXED, release);
        let out = common::run_bounded(&mut Command::new(&program), Duration::from_secs(60));
        let errors = String::from_utf8_lossy(&out.stderr);
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{errors}");
    }
    let dir = tempfile::tempdir().expect("create source directory");
    let source = dir.path().join("mixed_keys.finch");
    std::fs::write(&source, MIXED).expect("write source");
    let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
    command.args(["interpret", "--compare"]).arg(&source);
    let out = common::run_bounded(&mut command, Duration::from_secs(60));
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{errors}");
}
