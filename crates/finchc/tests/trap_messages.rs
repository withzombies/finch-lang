//! A program that stops at a trap instruction says why and where.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

const SOURCE: &str = r#"import process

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
    print("finished")
}
"#;

#[test]
fn a_trap_names_its_cause_and_source_line_in_both_profiles() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("trap_messages", SOURCE, release);
        for (flag, cause, line) in [
            ("nil", "force unwrap of nil", 13),
            ("zero", "division by zero", 16),
            ("convert", "number does not fit the integer type", 19),
            // Many workers can trap at once with little task stack left.
            // Exactly one of them reports.
            ("tasks", "integer overflow", 4),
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
        let out = common::run_bounded(&mut Command::new(&bin), Duration::from_secs(10));
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}
