//! A key callback can read the dictionary during a write. It finishes before
//! a cancellation from outside stops its task, also when it opens a scope or
//! sets a time limit.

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

/// A local can give up its buffer even when the keys have a drop method.
/// Saved dictionaries, captures and fields must still show the old contents.
#[test]
fn only_a_private_dictionary_can_grow_in_place_during_key_callbacks() {
    let source = r#"
import testing

let ended = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }

struct Key {
    let token: Token
    let check: () -> Void
}
impl Equatable for Key {
    func equals(_ other: Key) -> Bool { self.token.id == other.token.id }
}
impl Hashable for Key {
    func hash(into hasher: Hasher) {
        self.check()
        hasher.combine(self.token.id)
    }
}
func key(_ n: Int) -> Key { Key(token: Token(id: n), check: {}) }
class Store { var entries: [Key: Int] = [:] }

func replacing(_ value: Result<Int, Int>) -> Result<Int, Int> {
    var entries = [key(1): 1]
    entries = entries.inserting(value?, forKey: key(1))
    return .ok(entries[key(1)] ?? -1)
}

func main() {
    testing.expectInPlace {
        var local: [Key: Int] = [:]
        for i in 0..<40 { local[key(i)] = i }
        for i in 0..<40 { local = local.inserting(i + 1, forKey: key(i)) }
        precondition(local.count == 40 && local.values().contains(40))
    }
    precondition(ended.read() == 80)
    // On failure only the original key should have been made.
    precondition(replacing(.err(7)) == .err(7) && ended.read() == 81)
    precondition(replacing(.ok(3)) == .ok(3))

    var shared = [key(1): 1]
    let saved = shared
    shared[key(1)] = 2
    precondition(saved[key(1)] == .some(1) && shared[key(1)] == .some(2))

    // Saving the old count must not hash the key a second time.
    var probes = 0
    let watched = Key(token: Token(id: 1), check: { probes += 1 })
    var counts = [key(1): 1]
    counts[watched] = 2
    counts = counts.inserting(3, forKey: watched)
    precondition(probes == 2 && counts[key(1)] == .some(3))

    var readCapture = false
    var captured = [key(1): 1]
    captured = captured.inserting(2, forKey: Key(token: Token(id: 1), check: {
        readCapture = true
        precondition(captured.count == 1)
    }))
    precondition(readCapture && captured[key(1)] == .some(2))

    var readField = false
    let store = Store()
    store.entries[key(1)] = 1
    store.entries[Key(token: Token(id: 1), check: {
        readField = true
        precondition(store.entries.count == 1)
    })] = 2
    precondition(readField && store.entries[key(1)] == .some(2))
    print("ok")
}
"#;
    common::check_both("private_dictionary", source, "ok\n");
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
    print(#{Tree.leaf, .named(Loose(number: 1)), .named(Loose(number: 1001)), .leaf}.count)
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
