//! `IOError` has a text and a debug form in every program. The compiler
//! supplies both, so neither depends on importing `io`.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

/// Exit status, standard output and standard error in both build profiles.
fn check(name: &str, source: &str, success: bool, stdout: &str, stderr: &str) {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        assert_eq!(out.status.success(), success, "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), stderr, "{out:?}");
    }
}

#[test]
fn every_case_prints_without_importing_io() {
    check(
        "io_error_text",
        r#"
struct Job: Debug { let error: IOError }
func show<T: Display>(_ value: T) -> String { value.description() }
func main() {
    let errors: [IOError] = [.closed, .unsupported, .notFound, .limitExceeded, .other("disk full")]
    for error in errors {
        let erased: any Display = error
        print(error)
        print(f"{error!r}, {show(error)}, {erased}, {Job(error: error)!r}")
    }
    if let missing = File.open("/nonexistent/finch/io_error").err() {
        print(f"cannot open: {missing}")
    }
}
"#,
        true,
        r#"stream closed
IOError.closed, stream closed, stream closed, Job(error: IOError.closed)
unsupported I/O operation
IOError.unsupported, unsupported I/O operation, unsupported I/O operation, Job(error: IOError.unsupported)
not found
IOError.notFound, not found, not found, Job(error: IOError.notFound)
byte limit exceeded
IOError.limitExceeded, byte limit exceeded, byte limit exceeded, Job(error: IOError.limitExceeded)
disk full
IOError.other("disk full"), disk full, disk full, Job(error: IOError.other("disk full"))
cannot open: not found
"#,
        "",
    );
}

#[test]
fn an_error_returned_from_main_shows_its_text() {
    check(
        "io_error_main",
        r#"func main() -> Result<Void, IOError> { .err(.other("disk full")) }"#,
        false,
        "",
        "disk full\n",
    );
}
