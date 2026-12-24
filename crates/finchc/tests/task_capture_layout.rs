//! An object that a new task captures has cache lines of its own. Copies,
//! weak references, the cycle collector and `drop` work on the larger object
//! as on every other, and objects that no task captures stay small.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

use common::{build_finch_profile, run_bounded, run_watched};
use finch_abi::{CACHE_LINE_BYTES, MUTEX_VALUE_OFFSET, SupportedTarget, TypeDesc};
use object::{Object, ObjectSection, ObjectSymbol};

/// The size and alignment in each type description of a compiled program.
fn layouts(source: &str, target: SupportedTarget) -> Vec<(String, usize, usize)> {
    let checked = finch_sema::check_source("test.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let options = finch_mir::LowerOptions::default();
    let module = finch_mir::lower_typed_package(&checked.package, &options)
        .unwrap_or_else(|bag| panic!("{:?}", bag.diagnostics()))
        .into_module();
    let options = finch_codegen::CodegenOptions::for_target(target);
    let compiled = finch_codegen::compile_module(&module, &options).expect("compile");
    let file = object::File::parse(compiled.object_bytes.as_slice()).expect("parse object");
    let mut found = Vec::new();
    for symbol in file.symbols() {
        let name = symbol.name().unwrap_or_default().trim_start_matches('_');
        let Some(name) = name.strip_suffix("__type_desc") else {
            continue;
        };
        let section = symbol.section_index().expect("defined description");
        let section = file.section_by_index(section).expect("section");
        let start = usize::try_from(symbol.address() - section.address()).expect("offset");
        let bytes = section.data().expect("section bytes");
        let word = |offset: usize| {
            let at = start + offset;
            let word = bytes[at..at + 8].try_into().expect("word");
            usize::try_from(u64::from_le_bytes(word)).expect("size")
        };
        found.push((
            name.to_owned(),
            word(std::mem::offset_of!(TypeDesc, size)),
            word(std::mem::offset_of!(TypeDesc, align)),
        ));
    }
    found
}

/// `Large` needs two lines. `Small` and the last two closures are the same
/// as what a task captures, except that no task captures them.
const LAYOUT: &str = r#"
class Captured { let n: Int }
class Small { let n: Int }
class Large {
    let a: (Int, Int, Int, Int, Int, Int, Int, Int)
    let b: (Int, Int, Int, Int, Int, Int, Int, Int)
}
actor Owner { var n: Int }
impl Owner { func read() -> Int { self.n } }
actor Lonely { var n: Int }
impl Lonely { func read() -> Int { self.n } }
trait Sized { func size() -> Int }
struct Boxed { let n: Int }
impl Sized for Boxed { func size() -> Int { self.n } }
trait Quiet { func quiet() -> Int }
struct Still { let n: Int }
impl Quiet for Still { func quiet() -> Int { self.n } }

func total(
    _ captured: Captured, _ large: Large, _ boxed: any Sized & Send,
    _ look: ((Int) -> Int) & Send, _ owner: Owner,
) -> Int {
    let (a, _, _, _, _, _, _, _) = large.a
    return captured.n + a + boxed.size() + look(1) + owner.read()
}
func shared(_ by: Int) -> ((Int) -> Int) & Send { { n in n + by } }
func private(_ by: Int) -> ((Int) -> Int) & Send { { n in n - by } }

func main() {
    let captured = Captured(n: 1)
    let small = Small(n: 2)
    let eight = (1, 2, 3, 4, 5, 6, 7, 8)
    let large = Large(a: eight, b: eight)
    let boxed: any Sized & Send = Boxed(n: 3)
    let still: any Quiet & Send = Still(n: 4)
    let look = shared(5)
    let lonely = Lonely(n: 7)
    let owner = Owner(n: 8)
    par let n = total(captured, large, boxed, look, owner)
    print(n + lonely.read() + small.n + still.quiet() + private(6)(1))
}
"#;

fn targets() -> &'static [SupportedTarget] {
    match SupportedTarget::host().expect("supported host") {
        SupportedTarget::LinuxX64 => &[SupportedTarget::LinuxX64],
        _ => &[SupportedTarget::MacOsArm64, SupportedTarget::LinuxArm64],
    }
}

/// The task captures the mutex with a number. No task captures the other two.
const MUTEXES: &str = r#"
class Shard { let gate: Mutex<String> }
func main() {
    let captured = Mutex(1)
    let alone = Mutex(true)
    let shard = Shard(gate: Mutex("a"))
    withScope { scope in
        scope.spawn { captured.withLock { n in (n + 1, ()) } }
    }
    print(f"{captured.read()} {alone.read()} {shard.gate.read()}")
}
"#;

#[test]
fn a_mutex_is_one_object_and_takes_whole_lines_only_if_captured() {
    for &target in targets() {
        let found = layouts(MUTEXES, target);
        let mutexes = found.iter().filter(|(name, ..)| name.contains("MutexBox"));
        let mut all: Vec<_> = mutexes.map(|(_, size, align)| (*size, *align)).collect();
        all.sort_unstable();
        let small = MUTEX_VALUE_OFFSET + 8;
        let line = CACHE_LINE_BYTES;
        let expected = [(small, 8), (small, 8), (2 * line, line)];
        assert_eq!(all, expected, "{target:?} {found:?}");
    }
}

/// An object with a lock ends the lock when it goes away. On macOS each lock
/// that was used has memory of its own, which would stay behind.
const MANY_MUTEXES: &str = r#"
func main() {
    var sum = 0
    for i in 0..<1_000_000 {
        let gate = Mutex(i)
        gate.withLock { n in (n + 1, ()) }
        sum += gate.read() - i
    }
    print(sum)
}
"#;

#[test]
fn a_million_mutexes_one_after_another_need_no_memory() {
    let (_dir, binary) = build_finch_profile("mutexes", MANY_MUTEXES, true);
    let (out, peak) = run_watched(&binary, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1000000");
    // Linux on arm64 needs up to 42,000 for the program alone. Mutexes that stay
    // would take more than 60,000.
    assert!(peak < 48_000, "peak={peak} KiB");
}

#[test]
fn only_captured_objects_take_whole_lines_on_every_arm_target() {
    for &target in targets() {
        let found = layouts(LAYOUT, target);
        let of = |part: &str| -> Vec<(usize, usize)> {
            let named = found.iter().filter(|(name, ..)| name.contains(part));
            let mut all: Vec<_> = named.map(|(_, size, align)| (*size, *align)).collect();
            all.sort_unstable();
            all
        };
        let line = CACHE_LINE_BYTES;
        assert_eq!(of("_Captured"), [(line, line)], "{target:?} {found:?}");
        assert_eq!(of("_Small"), [(24, 8)], "{target:?} {found:?}");
        assert_eq!(of("_Owner"), [(line, line)], "{target:?} {found:?}");
        assert_eq!(of("_Lonely"), [(24, 8)], "{target:?} {found:?}");
        assert_eq!(of("_Large"), [(2 * line, line)], "{target:?} {found:?}");
        assert_eq!(of("Boxed"), [(line, line)], "{target:?} {found:?}");
        assert_eq!(of("Still"), [(24, 8)], "{target:?} {found:?}");
        // One type and one kind of capture, but two descriptions. Each has a
        // header, the address of the code and one number.
        let closures = of("closure_env");
        assert_eq!(closures, [(32, 8), (line, line)], "{target:?} {found:?}");
    }
}

/// `Node` is captured by tasks in `counted` and stays private in `alone`.
const LIFETIMES: &str = r#"
import sync

let dropped: sync.Atomic<Int> = sync.Atomic(0)

class Name { let text: String }
impl Drop for Name { func drop() { _ = dropped.fetchAdd(1) } }
class Node { let name: Name; let n: Int }
class Link { let name: Name; var next: Link?; weak var back: Link? }
struct Pair { let first: Node; let second: Node }

func look(_ node: Node) -> Int { node.n + node.name.text.utf8.count }

func alone(_ i: Int) -> Int { look(Node(name: Name(text: f"a{i % 10}"), n: i)) }

func counted(_ i: Int) -> Int {
    let node = Node(name: Name(text: f"b{i % 10}"), n: i)
    let held = Mutex(Name(text: "held"))
    let pair = Pair(first: node, second: node)
    let other = pair.copy(second: Node(name: Name(text: "cc"), n: 1))
    let add = { (n: Int) -> Int in n + look(node) }
    par let a = look(pair.first)
    par let b = look(other.second)
    par let c = add(1)
    withScope { scope in
        for _ in 0..<2 {
            scope.spawn { held.withLock { old in (Name(text: old.text), ()) } }
        }
    }
    return a + b + c
}

/// Two objects that keep each other alive, given to a task as a whole.
func circle() -> Int {
    let one = Link(name: Name(text: "one"), next: nil, back: nil)
    let two = Link(name: Name(text: "two"), next: .some(one), back: .some(one))
    one.next = .some(two)
    one.back = .some(two)
    par let n = around(move one)
    return n
}

func around(_ link: Link) -> Int {
    guard let next = link.next else { return 0 }
    guard let back = link.back else { return 0 }
    return next.name.text.utf8.count + back.name.text.utf8.count
}

func work() {
    for i in 0..<200 {
        precondition(alone(i) == i + 2)
        precondition(counted(i) == 2 * i + 8)
        precondition(circle() == 6)
    }
}

func main() {
    withScope { scope in
        for _ in 0..<8 { scope.spawn { work() } }
    }
    print(dropped.read())
}
"#;

#[test]
fn a_larger_object_is_copied_collected_and_released_like_any_other() {
    for release in [false, true] {
        let (_dir, binary) = build_finch_profile("lifetimes", LIFETIMES, release);
        let out = run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(text.trim(), "12800", "release={release}: {out:?}");
    }
}

/// The class and the program are the usual case of many small objects. One
/// of them on lines of its own would take 128 bytes in place of 32.
const MILLION: &str = r#"
import tasks
import time

class Box { let n: Int }
actor Store { var all: [Int: Box] }
impl Store {
    func keep(_ box: Box) -> Int {
        self.all = self.all.inserting(box, forKey: box.n)
        return self.all.count
    }
}
func fill(_ store: Store) -> Int {
    var n = 0
    for i in 0..<1_000_000 { n = store.keep(Box(n: i)) }
    return n
}
func main() {
    let store = Store(all: [:])
    par let n = fill(store)
    print(n)
    tasks.sleep(time.Duration.milliseconds(200))
}
"#;

#[test]
fn a_million_messages_to_an_actor_stay_small() {
    let (_dir, binary) = build_finch_profile("million", MILLION, true);
    let (out, peak) = run_watched(&binary, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1000000");
    assert!((40_000..160_000).contains(&peak), "peak={peak} KiB");
}
