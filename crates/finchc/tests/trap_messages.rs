//! A program that stops at a trap instruction says why and where.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

const SOURCE: &str = r#"import process
import sync

func deep(_ n: Int) -> Int {
    if n == 0 { return Int.max + process.args().count }
    return deep(n - 1) + 1
}

func forever(_ n: Int) -> Int {
    forever(n &+ 1) &+ 1
}

func grab(_ gate: Mutex<Int>) -> Int {
    gate.withLock { n in (n + 1, n) }
}

func both(_ a: Mutex<Int>, _ b: Mutex<Int>) -> Int {
    sync.withLocks(a, b) { x, y in ((x, y), x + y) }
}

func main() {
    let args = process.args()
    let gate = Mutex(1)
    if args.contains("relock") {
        print(gate.withLock { n in (n, grab(gate)) })
    }
    if args.contains("twice") {
        print(both(gate, gate))
    }
    if args.contains("recursion") {
        print(forever(0))
    }
    if args.contains("atomic") {
        let count = Atomic(Int.max)
        print(count.add(1))
    }
    let none: Int? = args.filter { a in a == "never" }.map { a in a.utf8.count }.first
    let zero = args.count - args.count
    if args.contains("nil") {
        print(none!)
    }
    if args.contains("zero") {
        print(5 / zero)
    }
    if args.contains("convert") {
        print(UInt8(zero + 256))
    }
    if args.contains("tasks") {
        withScope { scope in
            for i in 0..<16 {
                scope.spawn { print(deep(2000 + i)) }
            }
        }
    }
    if args.contains("index") {
        print(args[zero + 90])
    }
    if args.contains("set") {
        var copy = args
        copy[zero + 90] = "x"
        print(copy.count)
    }
    if args.contains("semaphore") {
        let gate = sync.Semaphore(zero)
        gate.withPermit { print(1) }
    }
    if args.contains("byte") {
        print("abc".utf8[zero + 3])
    }
    if args.contains("release") {
        let gate = sync.Semaphore(1)
        gate.release()
    }
    print("finished")
}
"#;

#[test]
fn a_trap_names_its_cause_and_source_line_in_both_profiles() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("trap_messages", SOURCE, release);
        for (flag, cause, line) in [
            ("nil", "force unwrap of nil", 40),
            ("zero", "division by zero", 43),
            ("convert", "number does not fit the integer type", 46),
            // Many workers can trap at once with little task stack left.
            // Exactly one of them reports.
            ("tasks", "integer overflow", 5),
        ] {
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(&format!("finch runtime trap: {cause} at "))
                    && error.contains(&format!(".finch:{line}:"))
                    && error.lines().count() == 1,
                "{flag} release={release}: {error}"
            );
            assert_eq!(
                out.status.signal(),
                Some(nix::libc::SIGILL),
                "{flag} release={release}"
            );
            assert!(out.stdout.is_empty(), "{flag} release={release}");
        }
        // The runtime finds these itself and looks up the line of its caller.
        for (flag, cause, line) in [
            ("index", "array index 90 out of bounds for length 2", 56),
            ("set", "array index 90 out of bounds for length 2", 60),
            (
                "semaphore",
                "Semaphore needs at least one permit. To signal another task, cancel a tasks.Cancellation",
                64,
            ),
            (
                "recursion",
                "stack overflow, probably endless recursion, in the function",
                9,
            ),
            (
                "atomic",
                "Atomic<Int>.add overflow: 9223372036854775807 + 1",
                35,
            ),
            (
                "relock",
                "this task already holds the mutex it is locking",
                14,
            ),
            ("twice", "sync.withLocks received the same mutex twice", 18),
            ("byte", "UTF-8 index 3 out of bounds for length 3", 68),
            (
                "release",
                "Semaphore.release without a permit. Each acquire gives one permit to release",
                72,
            ),
        ] {
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(&format!("finch runtime trap: {cause} at "))
                    && error.contains(&format!(".finch:{line}:"))
                    && error.lines().count() == 1,
                "{flag} release={release}: {error}"
            );
            assert_eq!(
                out.status.signal(),
                Some(nix::libc::SIGABRT),
                "{flag} release={release}"
            );
        }
        let out = common::run_bounded(&mut Command::new(&bin), Duration::from_secs(10));
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}

/// The runtime archive holds TLS, HTTP and more. A program pays for what it uses.
#[test]
fn an_executable_leaves_out_the_runtime_that_it_cannot_reach() {
    let uses_tls = |name: &str, source: &str| {
        let (_dir, bin) = common::build_finch_profile(name, source, true);
        let out = Command::new("nm").arg(&bin).output().expect("nm");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).contains("rustls")
    };
    let connect =
        "import tls\n\nfunc main() {\n    print(tls.connect(\"127.0.0.1\", port: 1).isErr)\n}\n";
    assert!(uses_tls("with_tls", connect));
    assert!(!uses_tls("without_tls", "func main() { print(\"hi\") }\n"));
}

const OWN_KEY: &str = r#"import process
import sync

func main() {
    let args = process.args()
    let map = sync.ConcurrentMap<String, Int>.new()
    if args.contains("same") {
        print(map.getOrInsert("a") { map.getOrInsert("a") { 1 } })
    }
    if args.contains("between") {
        print(map.getOrInsert("a") { map.getOrInsert("b") { map.getOrInsert("a") { 1 } } })
    }
    if args.contains("change") {
        print(map.upsert("a", default: { map.set("a", 1) ?? 0 }, update: { n in n }))
    }
    for i in 0..<200 {
        _ = map.getOrInsert("a") { map.getOrInsert(f"key {i}") { i } }
        _ = map.remove("a")
    }
    print(map.count())
}
"#;

/// A callback that needs its own key could never finish. Other keys are fine,
/// whatever shard they are in.
#[test]
fn a_map_callback_that_asks_for_its_own_key_stops_the_program() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("own_key", OWN_KEY, release);
        for (flag, line) in [("same", 8), ("between", 11), ("change", 14)] {
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(
                    "finch runtime trap: this closure needs the key that it is working on at"
                ) && error.contains(&format!(".finch:{line}:"))
                    && !error.contains("stdlib/"),
                "{flag} release={release}: {error}"
            );
            assert_eq!(out.status.signal(), Some(nix::libc::SIGABRT), "{flag}");
        }
        let out = common::run_bounded(&mut Command::new(&bin), Duration::from_secs(10));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(out.stdout, b"200\n", "release={release}");
    }
}

const NESTED_UPDATE: &str = r#"import process
import tasks

func main() {
    let sum = tasks.Combinable<Int>.of(0)
    let args = process.args()
    if args.contains("same") {
        sum.recordAt(1) { n in
            sum.recordAt(1) { m in m + 1 }
            return n
        }
    }
    if args.contains("next") {
        sum.record { n in
            sum.record { m in m + 1 }
            return n
        }
    }
    if args.contains("child") {
        sum.recordAt(1) { n in
            withScope { scope in
                scope.spawn { sum.recordAt(1) { m in m + 1 } }
            }
            return n
        }
    }
    if args.contains("values") {
        sum.recordAt(1) { n in n + sum.values().count }
    }
    print("finished")
}
"#;

/// Without the check, some of these hang and some work until two tasks meet.
#[test]
fn a_nested_update_of_a_combinable_always_says_what_is_wrong() {
    let cause = "finch runtime trap: a tasks.Combinable was used inside its own update. Use the value that the update receives at";
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("nested_update", NESTED_UPDATE, release);
        for (flag, line) in [("same", 9), ("next", 15), ("child", 22), ("values", 28)] {
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(cause)
                    && error.contains(&format!(".finch:{line}:"))
                    && !error.contains("stdlib/"),
                "{flag} release={release}: {error}"
            );
            assert!(!out.status.success() && out.stdout.is_empty(), "{flag}");
        }
    }
}

const BELOW_ZERO: &str = r#"import process
import time

func left(until deadline: Int, now: Int) -> time.Duration {
    time.Duration.milliseconds(deadline - now)
}

func less<T: Additive>(_ a: T, _ b: T) -> T {
    a - b
}

func main() {
    let n = 2 - process.args().count * 7
    match process.args().last ?? "" {
        case "milliseconds" => print(time.Duration.milliseconds(n))
        case "seconds" => print(time.Duration.seconds(n))
        case "minutes" => print(time.Duration.minutes(n))
        case "hours" => print(time.Duration.hours(n))
        case "scaled" => print(time.Duration.seconds(1).scaled(by: n))
        case "deadline" => print(left(until: 1, now: 6))
        case "difference" => print(time.Duration.seconds(1) - time.Duration.seconds(3))
        case "generic" => print(less(time.Duration.seconds(1), time.Duration.seconds(3)))
        case _ => print(time.Duration.milliseconds(n.max(0)))
    }
}
"#;

#[test]
fn a_negative_duration_names_the_line_of_the_program() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("below_zero", BELOW_ZERO, release);
        let run = |flag: &str| {
            let mut command = Command::new(&bin);
            command.arg(flag).current_dir(dir.path());
            common::run_bounded(&mut command, Duration::from_secs(10))
        };
        for (flag, place) in [
            ("milliseconds", "15:38"),
            ("seconds", "16:33"),
            ("minutes", "17:33"),
            ("hours", "18:31"),
            ("scaled", "19:32"),
            ("deadline", "5:5"),
            ("difference", "21:36"),
            ("generic", "9:5"),
        ] {
            let out = run(flag);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(
                    "finch runtime trap: a time.Duration cannot be negative, but received -"
                ) && error.contains(&format!(".finch:{place}"))
                    && !error.contains("stdlib/"),
                "{flag} release={release}: {error}"
            );
            assert!(!out.status.success() && out.stdout.is_empty(), "{flag}");
        }
        let out = run("at least zero");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "0ms\n");
    }
}

const DEQUE: &str = r#"import collections
import process

func item<L: collections.Indexed>(_ line: L) -> L.Item { line[2] }

func main() {
    let args = process.args()
    let line = collections.Deque<Int>.from(items: [5, 6, 7]).removingFirst()
    let wrong = if args.contains("negative") { -1 } else { line.count }
    print(line.item(at: 0))
    if args.contains("brackets") { print(line[wrong]) }
    if args.contains("change") { var other = line; other[wrong] = 1; print(other.count) }
    if args.contains("remove") { print(line.removing(at: wrong).count) }
    if args.contains("generic") { print(item(line)) }
    print(line.item(at: wrong))
}
"#;

#[test]
fn a_wrong_index_of_a_deque_is_named_like_one_of_an_array() {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile("deque_index", DEQUE, release);
        for (flag, index, place) in [
            ("negative", usize::MAX, "15:11"),
            ("end", 2, "15:11"),
            ("brackets", 2, "11:42"),
            ("change", 2, "12:52"),
            ("remove", 2, "13:40"),
            ("generic", 2, "4:58"),
        ] {
            let mut command = Command::new(&binary);
            let out = common::run_bounded(command.arg(flag), Duration::from_secs(60));
            let error = String::from_utf8_lossy(&out.stderr);
            let cause = format!("array index {index} out of bounds for length 2");
            assert!(
                error.contains(&cause)
                    && error.contains(&format!(".finch:{place}\n"))
                    && !error.contains("stdlib/"),
                "{flag} release={release}: {error}"
            );
            assert!(!out.status.success(), "{flag}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "6\n", "{flag}");
        }
    }
}

const EXPECTED_IN_PLACE: &str = r#"import process
import testing

func main() {
    let kept = [1, 2, 3]
    testing.expectInPlace {
        var mine: [Int] = []
        for i in 0..<100 { mine = mine.appending(i) }
        precondition(mine.count == 100)
    }
    if process.args().contains("one") {
        testing.expectInPlace { _ = [7: kept].inserting(kept, forKey: 7) }
        testing.expectInPlace { _ = kept.removingLast().removingLast() }
    }
    testing.expectInPlace {
        let more = kept.appending(4)
        precondition(more.count == 4)
    }
    print("finished")
}
"#;

#[test]
fn a_copy_inside_expect_in_place_names_its_line_and_the_items() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("in_place", EXPECTED_IN_PLACE, release);
        for (flag, items, line) in [("one", "2 items were", 13), ("none", "3 items were", 15)] {
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with("finch runtime trap: ")
                    && error.contains(&format!(".finch:{line}: {items} copied, because"))
                    && !error.contains("stdlib/"),
                "{flag} release={release}: {error}"
            );
            assert!(!out.status.success() && out.stdout.is_empty(), "{flag}");
        }
    }
}

/// A failed check gets its file and line from code generation, which adds
/// them to the text that MIR passes. The interpreter reads the text alone.
#[test]
fn a_failed_check_names_its_file_and_line() {
    let finchc = env!("CARGO_BIN_EXE_finchc");
    for (statement, native, interpreted, debug_only) in [
        (
            "assert(zero == 1)",
            "assertion failed at {}:4\n",
            "assertion failed",
            true,
        ),
        (
            "precondition(zero == 1)",
            "precondition failed at {}:4\n",
            "precondition failed",
            false,
        ),
        (
            "#expect(zero == 1)",
            "assertion failed at {}:4: #expect(zero == 1)\n  zero was 0\n  expected 1\n",
            "assertion failed: #expect(zero == 1)",
            false,
        ),
    ] {
        let source = format!(
            "import process\nfunc main() {{\n    let zero = process.args().count - process.args().count\n    {statement}\n    print(\"finished\")\n}}\n"
        );
        for release in [false, true] {
            let (dir, bin) = common::build_finch_profile("check", &source, release);
            let out = common::run_bounded(
                Command::new(&bin).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            if release && debug_only {
                assert!(
                    out.status.success() && error.is_empty(),
                    "{statement}: {out:?}"
                );
                continue;
            }
            let file = dir.path().join("check.finch");
            let native = native.replace("{}", &file.display().to_string());
            assert_eq!(
                error,
                format!("finch runtime trap: {native}"),
                "{statement} release={release}"
            );
            assert!(
                !out.status.success() && out.stdout.is_empty(),
                "{statement}"
            );
        }
        let path = tempfile::tempdir().expect("temporary program directory");
        let path = path.path().join("check.finch");
        std::fs::write(&path, &source).expect("write test program");
        let out = common::run_bounded(
            Command::new(finchc)
                .current_dir(common::workspace_root())
                .env("NO_COLOR", "1")
                .arg("interpret")
                .arg(&path),
            Duration::from_secs(120),
        );
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && error.contains(interpreted) && error.contains("check.finch:4"),
            "{statement} interpreted: {error}"
        );
    }
}
