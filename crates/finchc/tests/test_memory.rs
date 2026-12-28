//! `@Test(memory: .mib(64))` in the native test program.

#![allow(clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

/// What `finchc test` prints for `source`, and its status.
fn run(source: &str, options: &[&str]) -> (String, Option<i32>) {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a_tests.finch"), source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
    command
        .args(["test", "a_tests.finch", "--runtime-lib"])
        .arg(common::runtime_lib())
        .args(options)
        .current_dir(dir.path());
    let output = common::run_bounded(&mut command, Duration::from_secs(400));
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    (out, output.status.code())
}

/// The report of the test `name`, from the end of its name.
fn report<'a>(out: &'a str, name: &str) -> &'a str {
    let (_, summary) = out.split_once("\nfailures:\n").unwrap();
    let (_, rest) = summary.split_once(&format!("\ntest {name}")).unwrap();
    rest.split("\n\n").next().unwrap()
}

/// A text takes its bytes twice while it is made.
const HELPERS: &str = r#"
import tasks
import testing
import time

func take(mib: Int) {
    let text = "x".repeating(mib * 1_048_576)
    precondition(mib == 0 || !text.isEmpty)
}
"#;

#[test]
fn a_test_above_its_memory_fails_and_says_where_it_was() {
    let source = format!(
        "{HELPERS}
func grow() -> Int {{
    var all: [[Int]] = []
    while true {{
        all = all.appending([all.count, 1, 2, 3, 4, 5, 6, 7])
    }}
    return all.count
}}
@Test(memory: .mib(64))
func staysBelow() {{ take(mib: 1) }}
@Test
func hasNoLimit() {{ take(mib: 100) }}
@Test(memory: .mib(32))
func isQuick() {{ take(mib: 40) }}
@Test(memory: .mib(32))
func grows() {{
    testing.afterwards {{ print(\"cleaned\") }}
    #expect(grow() > 0)
}}
@Test(memory: .mib(32), limit: .seconds(50))
func sleeps() {{
    take(mib: 40)
    tasks.sleep(time.Duration.seconds(40))
}}
@Test(memory: .gib(1), arguments: [1, 2])
func hasRows(_ n: Int) {{ take(mib: n) }}
"
    );
    for mode in [&[][..], &["--release"]] {
        let (out, code) = run(&source, mode);
        assert_eq!(code, Some(1), "{out}");
        for name in ["staysBelow", "hasNoLimit", "hasRows[0] 1", "hasRows[1] 2"] {
            assert!(out.contains(&format!("test {name} ... ok\n")), "{out}");
        }
        let limit = " MiB, more than its limit of 32 MiB";
        for name in ["isQuick", "sleeps"] {
            let text = report(&out, name);
            assert!(text.starts_with("\n  the test used "), "{text}");
            assert!(text.ends_with(limit), "{text}");
        }
        let text = report(&out, "grows");
        assert!(
            text.starts_with("\n  a_tests.finch:13: the test used "),
            "{text}"
        );
        assert!(
            text.contains(&format!("{limit}\n    called at a_tests.finch:")),
            "{text}"
        );
        assert!(text.ends_with(" in grows"), "{text}");
    }
}

#[test]
fn a_try_above_its_memory_is_made_smaller() {
    let source = format!(
        "{HELPERS}
@Test(memory: .mib(64), tries: 100)
func isLarge(_ draw: testing.Draw) {{
    let name = draw.text(upTo: 9)
    let mib = draw.int(in: 0...200)
    take(mib: mib)
    #expect(name.count < 20)
}}
"
    );
    let reports = ["1", "7"].map(|jobs| {
        let (out, code) = run(&source, &["--jobs", jobs]);
        assert_eq!(code, Some(1), "{out}");
        report(&out, "isLarge").to_owned()
    });
    let [text, _] = &reports;
    assert!(text.contains(" of 100, made smaller in "), "{text}");
    assert!(text.contains("\n  one try used "), "{text}");
    assert!(
        text.contains(", more than its limit of 64 MiB\n  drawn:\n"),
        "{text}"
    );
    // The allocator decides whether 32 MiB twice is enough.
    let mib = text.rsplit_once(": ").unwrap().1.parse::<u32>().unwrap();
    assert!((25..=33).contains(&mib), "{text}");
    assert!(text.contains(": \"\"\n"), "{text}");
    let how = |text: &str| text.split_once(',').unwrap().0.to_owned();
    assert_eq!(how(&reports[0]), how(&reports[1]));
}

/// What earlier tries freed leaves gaps, so that one process has more than any
/// of its tries needs.
#[test]
fn the_memory_of_earlier_tries_does_not_count() {
    let source = r#"
import testing
func fill(_ count: Int) -> Int {
    var all = [0]
    for i in 0..<count { all = all.appending(i) }
    return all.count
}
@Test(memory: .mib(MOST))
func isFreedAgain(_ draw: testing.Draw) {
    let count = draw.int(in: 1000...1_900_000)
    #expect(fill(count) == count + 1)
}
"#;
    // The largest try alone needs about 16 MiB, and on Linux a little more.
    let limit = if cfg!(target_os = "macos") {
        "20"
    } else {
        "24"
    };
    let source = source.replace("MOST", limit);
    let (out, code) = run(&source, &["--release", "--tries", "300"]);
    assert_eq!(code, Some(0), "{out}");
}
