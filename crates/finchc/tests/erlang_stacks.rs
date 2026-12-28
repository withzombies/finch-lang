//! OTP-14847 and OTP-17712. A fatal call after resuming a deep child
//! must preserve its own source location, including the UTF-8 file name.
#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

pub mod common;

#[test]
fn separate_trap_sites_keep_their_lines_across_a_segment_return() {
    let program = r#"import process
import tasks

func descend(_ n: Int, target: Int) -> Int {
    if n == 0 {
        tasks.yieldNow()
        return 0
    }
    let below = descend(n - 1, target: target)
    if n % 2 == 0 {
        precondition(n != target)
    } else {
        precondition(n != target)
    }
    return below + n
}

func main() {
    let args = process.args()
    // The odd trap is next to the leaf. The even trap follows all segment returns.
    let target = if args.contains("--even") { 4096 } else if args.contains("--odd") { 1 } else { 0 }
    par let sum = descend(4096, target: target)
    print(sum)
}
"#;
    // Put identical checks near the last line that a file can have, so that
    // their numbers need more than one byte.
    let first = program
        .lines()
        .position(|line| line.contains("precondition"))
        .expect("first trap");
    let source = "\n".repeat(1_459 - first) + program;
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile("雪", &source, release);
        let run = |arg: &str| {
            common::run_bounded(
                Command::new(&binary).arg(arg).current_dir(dir.path()),
                Duration::from_secs(15),
            )
        };
        let normal = run("--ok");
        assert!(normal.status.success(), "{normal:?}");
        assert_eq!(normal.stdout, b"8390656\n");
        for (arg, line) in [("--even", 1_460), ("--odd", 1_462)] {
            let out = run(arg);
            let error = String::from_utf8(out.stderr).expect("UTF-8 trap");
            assert_eq!(out.status.signal(), Some(nix::libc::SIGABRT), "{error}");
            assert!(out.stdout.is_empty());
            assert!(error.contains("precondition failed at "), "{error}");
            assert!(error.contains(&format!("雪.finch:{line}\n")), "{error}");
        }
    }
}

// OTP-15871 and OTP-15184. Keep the tuple live over a call, then use
// its innermost string as the key in a lookup on a literal dictionary.
#[test]
fn nested_tuple_fields_and_a_saved_key_survive_recursive_calls() {
    use std::fmt::Write;

    let mut value = String::from("key");
    let mut pattern = String::from("name");
    let mut checks = String::new();
    for i in 0..48 {
        value = format!("(n + {i}, {value})");
        pattern = format!("(field{i}, {pattern})");
        writeln!(checks, "    precondition(field{i} == n + {i})").expect("write check");
    }
    let source = format!(
        r#"import tasks

func descend(_ n: Int) -> Int {{
    let key = if n % 2 == 0 {{ "even" }} else {{ "odd" }}
    let saved = {value}
    if n == 0 {{ tasks.yieldNow() }}
    let subtotal = if n == 0 {{ 0 }} else {{ descend(n - 1) }}
    let {pattern} = saved
{checks}
    let found = ["even": 1, "odd": 3][name]
    precondition(found == .some(1 + 2 * (n % 2)))
    return subtotal + (found ?? 0)
}}

func main() {{
    par let result = descend(1023)
    print(result)
}}
"#
    );
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("saved_key", &source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"2048\n");
    }
}
