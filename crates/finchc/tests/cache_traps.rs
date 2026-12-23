//! How `sync.Cache` stops a program, and which line it names.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const SOURCE: &str = r#"import process
import sync

typealias Numbers = sync.Cache<String, Int, Never>

func total(_ numbers: Numbers) -> Int {
    numbers.get("total") { .ok(1) }.unwrapOr(0)
}

func main() {
    let args = process.args()
    let numbers = Numbers.new(atMost: if args.contains("small") { 1 } else { 100 }, lasting: nil)
    if args.contains("own") {
        print(numbers.get("total") { .ok(1 + total(numbers)) }.unwrapOr(0))
    }
    if args.contains("nested") {
        let sum = numbers.get("total") {
            let part = numbers.get("part") {
                numbers.get("total") { .ok(2) }
            }
            return .ok(part.unwrapOr(0) + 1)
        }
        print(sum.unwrapOr(0))
    }
    if args.contains("trap") {
        withScope { scope in
            for _ in 0..<8 {
                scope.spawn {
                    let load = { () -> Result<Int, Never> in
                        .ok(Int.max + args.count)
                    }
                    _ = numbers.get("total", load)
                }
            }
        }
    }
    print("finished")
}
"#;

#[test]
fn a_cache_names_the_line_of_the_program_that_stops_it() {
    for release in [false, true] {
        let (dir, bin) = common::build_finch_profile("cache_traps", SOURCE, release);
        for (flag, message) in [
            // The inner call would wait for the outer one, which waits for it.
            (
                "own",
                "this closure needs the key that it is working on at ",
            ),
            (
                "nested",
                "this closure needs the key that it is working on at ",
            ),
            // A trap in a load ends the program and releases nobody.
            ("trap", "integer overflow at "),
            ("small", "precondition failed at "),
        ] {
            let line = match flag {
                "own" => 7,
                "nested" => 19,
                "trap" => 30,
                _ => 0,
            };
            let out = common::run_bounded(
                Command::new(&bin).arg(flag).current_dir(dir.path()),
                Duration::from_secs(10),
            );
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.starts_with(&format!("finch runtime trap: {message}"))
                    && error.lines().count() == 1,
                "{flag} release={release}: {error}"
            );
            if line > 0 {
                assert!(
                    error.contains(&format!("cache_traps.finch:{line}:")),
                    "{flag} release={release}: {error}"
                );
            }
            assert!(!out.status.success() && out.stdout.is_empty(), "{flag}");
        }
        let out = common::run_bounded(&mut Command::new(&bin), Duration::from_secs(10));
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}
