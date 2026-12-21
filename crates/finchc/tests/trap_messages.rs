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

func main() {
    let args = process.args()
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
    print("finished")
}
"#;

#[test]
fn a_trap_names_its_cause_and_source_line_in_both_profiles() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("trap_messages", SOURCE, release);
        for (flag, cause, line) in [
            ("nil", "force unwrap of nil", 14),
            ("zero", "division by zero", 17),
            ("convert", "number does not fit the integer type", 20),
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
            ("index", "array index 90 out of bounds for length 2", 30),
            ("set", "array index 90 out of bounds for length 2", 34),
            (
                "semaphore",
                "Semaphore needs at least one permit. To signal another task, cancel a tasks.Cancellation",
                38,
            ),
            ("byte", "UTF-8 index 3 out of bounds for length 3", 42),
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
