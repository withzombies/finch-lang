//! Recursive children share their parent's stack when the parent only waits.
//! Endless recursion then reaches the stack limit instead of taking all of
//! the machine's memory in small tasks.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

/// Cap the memory a regression can touch. The stack limit is 1 GiB
/// and a complete run peaks well below this.
const MEMORY_KIB: u64 = 6 * 1024 * 1024;

/// Kill a program that keeps growing, long before it hurts the machine.
#[allow(clippy::expect_used)]
fn run_watched(binary: &Path, args: &[&str]) -> (Output, u64) {
    let child = Command::new(binary)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start program");
    let pid = child.id().to_string();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let start = std::time::Instant::now();
            let mut peak = 0;
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                let out = Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid])
                    .output()
                    .expect("read memory use");
                let now = String::from_utf8_lossy(&out.stdout);
                peak = peak.max(now.trim().parse().unwrap_or(0));
                if peak > MEMORY_KIB || start.elapsed() > Duration::from_secs(60) {
                    let _ = Command::new("kill").args(["-9", &pid]).status();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            peak
        });
        let output = child.wait_with_output().expect("wait for program");
        done.store(true, std::sync::atomic::Ordering::Release);
        (output, watcher.join().expect("watch memory"))
    })
}

const ENDLESS: &str = r#"import process

func total(_ n: Int) -> Int {
    par let rest = total(n &+ 1)
    return rest &+ 1
}

func first(_ n: Int) -> Int {
    par let next = second(n &+ 1)
    return next &+ 1
}

func second(_ n: Int) -> Int {
    par let next = third(n &+ 1)
    return next &+ 1
}

func third(_ n: Int) -> Int {
    par let next = first(n &+ 1)
    return next &+ 1
}

func visit(_ n: Int) {
    withScope { scope in
        scope.spawn { visit(n &+ 1) }
    }
}

func main() {
    if process.args().contains("spawn") { visit(0) }
    if process.args().contains("one") { print(total(0)) }
    if process.args().contains("three") { print(first(0)) }
}
"#;

#[test]
fn endless_children_stop_with_a_message_and_a_line() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("endless", ENDLESS, release);
        for case in ["one", "three", "spawn"] {
            let (out, peak) = run_watched(&binary, &[case]);
            let error = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.signal(),
                Some(nix::libc::SIGABRT),
                "{case} release={release} peak={peak} KiB: {error}"
            );
            assert!(
                error.contains("stack overflow, probably endless recursion")
                    && error.contains("endless.finch:"),
                "{case} release={release}: {error}"
            );
        }
    }
}

/// The list decides whether this ends, so the compiler cannot place the
/// child. Finch keeps running the program and says once what is wrong.
const LOOPED_DATA: &str = r#"import process

struct Folder { let children: [Int] }

func visit(_ folders: [Folder], _ index: Int, _ left: Int) {
    if left == 0 { return }
    withScope { scope in
        for child in folders[index].children {
            scope.spawn { visit(folders, child, left - 1) }
        }
    }
}

func main() {
    let folders = [Folder(children: [1]), Folder(children: [0])]
    let levels = if process.args().contains("deep") { 101_000 } else { 90_000 }
    for _ in 0..<2 { visit(folders, 0, levels) }
    print("done")
}
"#;

#[test]
fn deeply_nested_tasks_warn_once_and_continue() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("looped", LOOPED_DATA, release);
        for deep in [false, true] {
            let args: &[&str] = if deep { &["deep"] } else { &[] };
            let (out, peak) = run_watched(&binary, args);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "peak={peak} KiB: {error}");
            assert_eq!(out.stdout, b"done\n");
            let warnings = error.matches("tasks are nested 100000 deep").count();
            assert_eq!(warnings, usize::from(deep), "release={release}: {error}");
            assert_eq!(error.contains("looped.finch:9:13"), deep, "{error}");
        }
    }
}

const LAST_SPAWN: &str = r#"import sync
import tasks

let log = Atomic(0)
// Each kind of child adds its own power of ten.
func note(_ amount: Int) { _ = log.add(amount) }
func taken() -> Int {
    let total = log.read()
    _ = log.add(-total)
    return total
}

// The last child waits for an earlier one, and the reverse.
func siblings(_ lastWaits: Bool) {
    let ready = Atomic(0)
    withScope { scope in
        scope.spawn {
            if lastWaits { _ = ready.add(1) } else { while ready.read() == 0 { tasks.yieldNow() } }
            note(1)
        }
        scope.spawn {
            if lastWaits { while ready.read() == 0 { tasks.yieldNow() } }
            note(10)
            if !lastWaits { _ = ready.add(1) }
        }
    }
    print(taken())
}
// This sibling is waited for before the scope ends, so it needs a running child.
func beside() {
    let ready = Atomic(0)
    let got = withScope { scope in
        par let seen = waitFor(ready)
        scope.spawn { _ = ready.add(1) }
        return seen
    }
    print(got)
}
func waitFor(_ ready: Atomic<Int>) -> Int {
    while ready.read() == 0 { tasks.yieldNow() }
    return ready.read()
}
func branches(_ n: Int) {
    withScope { scope in
        if n == 0 { scope.spawn { note(100) } } else {
            match n % 2 {
                case 0 => scope.spawn { note(1_000) }
                case _ => { scope.spawn { note(10_000) } }
            }
        }
    }
}
func cancelled() {
    let stop = tasks.Cancellation()
    let result = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        withScope { scope in
            stop.cancel()
            scope.spawn { note(100_000) }
        }
        return .ok(1)
    }
    print(f"{result.isOk} {taken()}")
}
func timed() {
    let result = tasks.withTimeout(milliseconds: 30) { () -> Result<Int, Never> in
        withScope { scope in
            scope.spawn { scoped { tasks.sleep(milliseconds: 5000) } onExit: { note(1_000_000) } }
        }
        return .ok(1)
    }
    print(f"{result.isOk} {taken()}")
}
func pooled() {
    let n = Atomic(0)
    tasks.withPool(limit: 2) { withScope { scope in scope.spawn { _ = n.add(1) } } }
    print(n.read())
}
func inCleanup() {
    scoped { note(10_000_000) } onExit: { note(100_000_000) }
    print(taken())
}
func depth(_ n: Int, _ seen: Atomic<Int>) {
    _ = seen.add(1)
    if n == 0 { return }
    withScope { scope in scope.spawn { depth(n - 1, seen) } }
}
func main() {
    siblings(true)
    siblings(false)
    beside()
    for n in 0..<3 { branches(n) }
    print(taken())
    cancelled()
    timed()
    pooled()
    inCleanup()
    let seen = Atomic(0)
    depth(20_000, seen)
    print(seen.read())
}
"#;

/// The last child waits for its parent's drain. Siblings, cancellation,
/// deadlines, pools and cleanup must not notice.
#[test]
fn a_last_spawn_keeps_its_scope_semantics() {
    let expected = "11\n11\n1\n11100\nfalse 0\nfalse 1000000\n1\n110000000\n20001\n";
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("last_spawn", LAST_SPAWN, release);
        for _ in 0..10 {
            let out = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(30));
            assert!(out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }
    }
}

/// Each parent waits at once, so 20,000 levels need no extra tasks. Every
/// level used to hold about 18 KiB, or 350 MiB in all.
const DEEP: &str = r#"struct Pair { let a: Int  let b: Int }

func plus(_ n: Int) -> Int {
    if n == 0 { return 0 }
    par let rest = plus(n - 1)
    return rest + 1
}

func text(_ n: Int, _ s: String) -> Int {
    if n == 0 { return s.count }
    par let rest = text(n - 1, s)
    return rest
}

func swap(_ n: Int, _ p: Pair) -> Pair {
    if n == 0 { return p }
    par let rest = swap(n - 1, Pair(a: p.b, b: p.a))
    return rest
}

func fallible(_ n: Int) -> Result<Int, String> {
    if n == 0 { return .ok(1) }
    if n < 0 { return .err("negative") }
    par let rest = fallible(n - 1)?
    return .ok(rest)
}

func even(_ n: Int) -> Bool {
    if n == 0 { return true }
    par let rest = odd(n - 1)
    return rest
}

func odd(_ n: Int) -> Bool {
    if n == 0 { return false }
    par let rest = even(n - 1)
    return rest
}

func main() {
    let depth = 20_000
    print(plus(depth))
    print(text(depth, "abc"))
    print(swap(depth + 1, Pair(a: 1, b: 2)).a)
    print(fallible(depth).unwrapOr(0))
    print(even(depth))
}
"#;

#[test]
fn deep_children_of_waiting_parents_need_little_memory() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("deep", DEEP, release);
        let (out, peak) = run_watched(&binary, &[]);
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "20000\n3\n2\n1\ntrue\n"
        );
        assert!(peak < 150 * 1024, "release={release} used {peak} KiB");
    }
}

/// The compiler lends the parent's stack only if no work could overlap.
const PLACEMENT: &str = r#"func work(_ n: Int) -> Int { n * 2 }

func waits(_ n: Int) -> Int {
    par let a = work(n)
    return a + 1
}

func lastOfTwo(_ n: Int) -> Int {
    par let a = work(n)
    par let b = work(n + 1)
    return a + b
}

func overlaps(_ n: Int) -> Int {
    par let a = work(n)
    return work(n) + a
}

func between(_ n: Int) -> Int {
    par let a = work(n)
    par let b = work(n + 1)
    return [a, work(n), b].count
}

func unread(_ n: Int) {
    par let a = work(n)
}

func main() {
    unread(1)
    print(waits(1) + lastOfTwo(2) + overlaps(3) + between(4))
}
"#;

#[test]
fn only_the_last_child_before_a_wait_can_share_the_stack() {
    let (dir, binary) = common::build_finch_profile("placement", PLACEMENT, false);
    let dump = common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-mir")
            .arg(dir.path().join("placement.finch")),
        Duration::from_secs(60),
    );
    let mir = String::from_utf8(dump.stdout).expect("UTF-8 MIR");
    let flags = |name: &str| -> Vec<bool> {
        mir.split("\n  fn ")
            .filter(|f| f.starts_with(&format!("{name}$d")))
            .filter(|f| {
                f.split('(')
                    .next()
                    .is_some_and(|s| s.contains("$par_thunk_"))
            })
            .map(|f| {
                f.lines()
                    .next()
                    .is_some_and(|s| s.contains("[parent_waits]"))
            })
            .collect()
    };
    assert_eq!(flags("waits"), [true]);
    assert_eq!(flags("lastOfTwo"), [false, true]);
    assert_eq!(flags("overlaps"), [false]);
    assert_eq!(flags("between"), [false, false]);
    assert_eq!(flags("unread"), [true]);
    let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
    assert_eq!(out.stdout, b"28\n", "{out:?}");
}

/// A shared stack must not change what a child can observe.
const BEHAVIOR: &str = r#"import sync
import tasks

let released = Atomic(0)
let finished = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket { func drop() { _ = released.add(1) } }

class Flag { let n: Atomic<Int> = Atomic(0) }
impl Flag {
    func raise() { _ = self.n.add(1) }
    func wait() { while self.n.read() == 0 { tasks.sleep(milliseconds: 1) } }
}

func meet(_ mine: Flag, _ other: Flag) -> Int {
    mine.raise()
    other.wait()
    return 1
}

func siblingsMeet(_ a: Flag, _ b: Flag) -> Int {
    par let x = meet(a, b)
    par let y = meet(b, a)
    return x + y
}

func fails(after flag: Flag) -> Result<Int, String> {
    flag.wait()
    return .err("stop")
}

func slow(_ flag: Flag) -> Int {
    let ticket = Ticket(id: 1)
    flag.raise()
    tasks.sleep(milliseconds: 20_000)
    return finished.add(1) + ticket.id
}

func siblingStops() -> Result<Int, String> {
    let flag = Flag()
    par let a = fails(after: flag)?
    par let b = slow(flag)
    return .ok(a + b)
}

func ownFailure() -> Result<Int, String> {
    let flag = Flag()
    flag.raise()
    par let a = fails(after: flag)?
    return .ok(a)
}

func timesOut() -> Result<Int, tasks.TimeoutError<String>> {
    tasks.withTimeout(milliseconds: 30) { () -> Result<Int, String> in
        par let a = slow(Flag())
        return .ok(a)
    }
}

actor Counter { var n: Int = 0 }
impl Counter {
    func add(_ k: Int) -> Int {
        self.n = self.n + k
        return self.n
    }
    func addTwice(_ k: Int) -> Int {
        par let half = double(k)
        self.n = self.n + half
        return self.n
    }
}

func double(_ k: Int) -> Int { k * 2 }

func main() {
    print(siblingsMeet(Flag(), Flag()))
    print(f"{siblingStops()!r}")
    print(f"{ownFailure()!r}")
    print(timesOut().isOk)
    print(f"{finished.read()} {released.read()}")
    let region = tasks.Scoped<String>(default: "none")
    let seen = region.withValue("west") {
        par let inner = region.withValue("east") { region.value() }
        return f"{inner} {region.value()}"
    }
    print(f"{seen} {region.value()}")
    let counter = Counter()
    par let total = counter.addTwice(5)
    print(total + counter.add(1))
}
"#;

#[test]
fn placement_preserves_overlap_failures_context_and_cleanup() {
    let expected = "2\nerr(\"stop\")\nerr(\"stop\")\nfalse\n0 2\neast west none\n21\n";
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("behavior", BEHAVIOR, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}

/// A waiting parent and the workers race for each queued child. The winner
/// must not be visible, so run every program often enough to see both.
const CLAIMS: &str = r#"import sync
import tasks

let released = Atomic(0)
let finished = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket { func drop() { _ = released.add(1) } }

class Flag { let n: Atomic<Int> = Atomic(0) }
impl Flag {
    func raise() { _ = self.n.add(1) }
    func count() -> Int { self.n.read() }
    func wait() { while self.n.read() == 0 { tasks.sleep(milliseconds: 1) } }
}

func warmUp(_ n: Int) -> Int {
    var total = 0
    for i in 0..<n { total = total &+ i }
    return total
}

func meet(_ mine: Flag, _ other: Flag) -> Int {
    mine.raise()
    other.wait()
    return 1
}

func waitsForSibling(_ a: Flag, _ b: Flag) -> Int {
    par let x = meet(a, b)
    par let y = meet(b, a)
    let base = warmUp(10)
    return x + y + base
}

func fails(after flag: Flag) -> Result<Int, String> {
    flag.wait()
    return .err("stop")
}

func slow(_ flag: Flag) -> Int {
    let ticket = Ticket(id: 1)
    flag.raise()
    tasks.sleep(milliseconds: 20_000)
    return finished.add(1) + ticket.id
}

func siblingStops() -> Result<Int, String> {
    let flag = Flag()
    par let b = slow(flag)
    par let a = fails(after: flag)?
    let base = warmUp(10)
    return .ok(b + a + base)
}

func countAll(_ n: Int) -> Int {
    let done = Flag()
    withScope { scope in
        for _ in 0..<n { scope.spawn { done.raise() } }
    }
    return done.count()
}

func timesOut() -> Result<Int, tasks.TimeoutError<String>> {
    tasks.withTimeout(milliseconds: 20) { () -> Result<Int, String> in
        withScope { scope in
            scope.spawn { _ = slow(Flag()) }
            scope.spawn { _ = slow(Flag()) }
        }
        return .ok(1)
    }
}

func main() {
    print(waitsForSibling(Flag(), Flag()))
    print(f"{siblingStops()!r}")
    print(countAll(1000))
    print(timesOut().isOk)
    print(f"{finished.read()} {released.read() >= 2}")
    let region = tasks.Scoped<String>(default: "none")
    let seen = Mutex("")
    withScope { scope in
        region.withValue("east") {
            scope.spawn { seen.withLock { _ in (region.value(), ()) } }
        }
    }
    print(seen.read())
}
"#;

#[test]
fn a_claimed_child_behaves_like_a_scheduled_one() {
    let expected = "47\nerr(\"stop\")\n1000\nfalse\n0 true\neast\n";
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("claims", CLAIMS, release);
        for _ in 0..20 {
            let out = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(15));
            assert!(out.status.success(), "release={release}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }
    }
}
