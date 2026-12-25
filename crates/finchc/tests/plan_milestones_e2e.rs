//! Wave 4 End-to-End Native Milestone Acceptance Suite (`guide/src/SUMMARY.md`; historical milestone plan in `book/plan.md`).
//!
//! Compiles real single-file and multi-module Finch programs through `finchc build`,
//! links them against `libfinch_rt.a`, and executes the resulting standalone native
//! binaries (including subprocess trap tests and incremental `.meta` rebuilds) across:
//! 1. Integer arithmetic overflow policies (`+`/`-`/`*` traps in debug & `--release`,
//!    wrapping `&+`/`&-`/`&*`, `checked*`, `saturating*`, single operand evaluation).
//! 2. `assert` vs `precondition` evaluation count & trapping semantics in debug & `--release`.
//! 3. Multi-module separate compilation & `.meta` incremental rebuilds:
//!    `Point` (`geometry` + client + field rename), `Interval` validation toggle,
//!    `Ticket` private field preservation across `copy`, `RetrySettings` immutable
//!    field defaults, and `Scored.label` default trait method edit.
//! 4. `scoped(acquire:_:onExit:)`, `Drop`, and `Screen`/`Token` replacement-order
//!    native execution (verifying `Drop` sees version `2` and weak ref is `nil`).
//! 5. Runtime startup flag validation (`--finch-par-map-default=4`, `=2048`, invalid
//!    `=0`/`=-5`/`=abc`, and `--` application argument passthrough).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use finchc::cache::InvalidationStatus;
use finchc::cli::CheckArgs;
use finchc::driver::check;
use tempfile::TempDir;

pub mod common;
use common::runtime_lib;

fn build_finch(input: &Path, output_bin: &Path, release: bool, use_cache: bool) -> Output {
    let mut args = vec![
        "build".to_string(),
        input.to_str().unwrap().to_string(),
        "-o".to_string(),
        output_bin.to_str().unwrap().to_string(),
        "--runtime-lib".to_string(),
        runtime_lib().to_str().unwrap().to_string(),
    ];
    if release {
        args.push("--release".to_string());
    }
    if !use_cache {
        args.push("--no-cache".to_string());
    }
    Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(&args)
        .output()
        .expect("run finchc build")
}

fn build_and_run_single(name: &str, src: &str, release: bool) -> Output {
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join(format!("{name}.finch"));
    let bin_path = tmp.path().join(name);
    fs::write(&src_path, src).expect("write finch source");

    let build_out = build_finch(&src_path, &bin_path, release, false);
    assert!(
        build_out.status.success(),
        "[{name}] finchc build (release={release}) failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        bin_path.is_file(),
        "[{name}] expected compiled binary at {}",
        bin_path.display()
    );

    Command::new(&bin_path)
        .output()
        .expect("execute compiled finch binary")
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&full, content).expect("write project file");
    }
}

fn build_and_run_project(
    name: &str,
    project_dir: &Path,
    bin_path: &Path,
    release: bool,
    use_cache: bool,
) -> Output {
    let build_out = build_finch(project_dir, bin_path, release, use_cache);
    assert!(
        build_out.status.success(),
        "[{name}] project finchc build (release={release}) failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(bin_path.is_file(), "[{name}] expected compiled binary");

    Command::new(bin_path)
        .output()
        .expect("execute compiled project binary")
}

// ============================================================================
// 1. Integer Arithmetic Overflow Policies (debug & --release)
// ============================================================================

#[test]
fn integer_overflow_traps_in_subprocesses_in_debug_and_release() {
    let cases = [
        (
            "int_max_plus_one",
            r#"
func runtimeVal(_ x: Int) -> Int { x }
func main() {
    let maxVal = runtimeVal(9_223_372_036_854_775_807)
    let one = runtimeVal(1)
    let _ = maxVal + one
    print("unreachable")
}
"#,
        ),
        (
            "int_min_minus_one",
            r#"
func runtimeVal(_ x: Int) -> Int { x }
func main() {
    let minVal = runtimeVal(-9_223_372_036_854_775_807) - runtimeVal(1)
    let one = runtimeVal(1)
    let _ = minVal - one
    print("unreachable")
}
"#,
        ),
        (
            "int_min_times_neg_one",
            r#"
func runtimeVal(_ x: Int) -> Int { x }
func main() {
    let minVal = runtimeVal(-9_223_372_036_854_775_807) - runtimeVal(1)
    let negOne = runtimeVal(-1)
    let _ = minVal * negOne
    print("unreachable")
}
"#,
        ),
        (
            "int_min_times_two",
            r#"
func runtimeVal(_ x: Int) -> Int { x }
func main() {
    let minVal = runtimeVal(-9_223_372_036_854_775_807) - runtimeVal(1)
    let two = runtimeVal(2)
    let _ = minVal * two
    print("unreachable")
}
"#,
        ),
    ];

    for release in [false, true] {
        for (name, src) in &cases {
            let run = build_and_run_single(name, src, release);
            assert!(
                !run.status.success(),
                "[{name}] (release={release}) MUST trap on integer overflow, but exited with {:?}\nstdout: {}",
                run.status,
                String::from_utf8_lossy(&run.stdout)
            );
            assert!(
                !String::from_utf8_lossy(&run.stdout).contains("unreachable"),
                "[{name}] (release={release}) must not continue after overflow trap"
            );
        }
    }
}

#[test]
fn integer_wrapping_checked_and_saturating_policies_in_debug_and_release() {
    let src = r#"
class Counter {
    var calls: Int
}

impl Counter {
    func next(_ v: Int) -> Int {
        self.calls += 1
        return v
    }
}

func runtimeVal(_ x: Int) -> Int { x }

func main() {
    let intMax = runtimeVal(9_223_372_036_854_775_807)
    let intMin = runtimeVal(-9_223_372_036_854_775_807) - runtimeVal(1)
    let zero = runtimeVal(0)
    let one = runtimeVal(1)
    let two = runtimeVal(2)
    let negOne = runtimeVal(-1)

    // 1. Wrapping operators preserve low bits at endpoints
    precondition((intMax &+ one) == intMin)
    precondition((intMin &- one) == intMax)
    precondition((intMin &* negOne) == intMin)
    precondition((intMin &* two) == 0)

    let maxByte: UInt8 = 255
    precondition((maxByte &+ 1) == 0)
    precondition((maxByte &* 2) == 254)

    // 2. Checked methods return `nil` on overflow and `.some(v)` in-range (including `.some(0)`)
    precondition(intMax.checkedAdd(one).isNone)
    precondition(intMin.checkedSubtract(one).isNone)
    precondition(intMin.checkedMultiply(negOne).isNone)
    precondition(intMin.checkedMultiply(two).isNone)
    precondition(zero.checkedAdd(zero).unwrapOr(-1) == 0)
    precondition(zero.checkedMultiply(intMax).unwrapOr(-1) == 0)
    precondition(runtimeVal(19).checkedAdd(runtimeVal(23)).unwrapOr(0) == 42)

    // 3. Saturating methods clamp to endpoints (`Int.min.saturatingMultiply(-1) == Int.max`)
    precondition(intMax.saturatingAdd(one) == intMax)
    precondition(intMin.saturatingSubtract(one) == intMin)
    precondition(intMin.saturatingMultiply(negOne) == intMax)
    precondition(intMin.saturatingMultiply(two) == intMin)
    precondition(intMax.saturatingMultiply(two) == intMax)
    precondition(zero.saturatingAdd(zero) == 0)

    let brightness: UInt8 = 240
    precondition(brightness.saturatingAdd(30) == 255)
    precondition(brightness.saturatingSubtract(250) == 0)
    precondition(brightness.saturatingMultiply(2) == 255)

    // 4. Each operand runs exactly once
    let ctr = Counter(calls: 0)
    let sat = ctr.next(10).saturatingAdd(ctr.next(32))
    precondition(sat == 42)
    precondition(ctr.calls == 2)

    let chk = ctr.next(20).checkedAdd(ctr.next(22)).unwrapOr(0)
    precondition(chk == 42)
    precondition(ctr.calls == 4)

    print("ok-arith")
}
"#;

    for release in [false, true] {
        let run = build_and_run_single("int_policies", src, release);
        assert!(
            run.status.success(),
            "[int_policies] (release={release}) failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            run.status,
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "ok-arith");
    }
}

// ============================================================================
// 2. `assert` vs `precondition` Evaluation Count & Mode Semantics
// ============================================================================

#[test]
fn assert_and_precondition_evaluate_once_and_respect_debug_vs_release() {
    // Part A: True side-effectful conditions evaluate ONCE in both debug and `--release`.
    let eval_once_src = r#"
class Tracker {
    var assertEvals: Int
    var precondEvals: Int
}

impl Tracker {
    func checkAssert() -> Bool {
        self.assertEvals += 1
        return true
    }

    func checkPrecond() -> Bool {
        self.precondEvals += 1
        return true
    }
}

func main() {
    let t = Tracker(assertEvals: 0, precondEvals: 0)
    assert(t.checkAssert())
    precondition(t.checkPrecond())
    print(t.assertEvals)
    print(t.precondEvals)
}
"#;

    for release in [false, true] {
        let run = build_and_run_single("assert_precond_once", eval_once_src, release);
        assert!(
            run.status.success(),
            "[assert_precond_once] (release={release}) failed:\nstderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let lines: Vec<&str> = std::str::from_utf8(&run.stdout)
            .unwrap()
            .lines()
            .map(str::trim)
            .collect();
        assert_eq!(
            lines,
            vec!["1", "1"],
            "expected exactly one evaluation each (release={release})"
        );
    }

    // Part B: `assert(false)` with side effect traps in debug, succeeds in `--release`
    // while STILL evaluating its condition argument exactly once!
    let assert_false_src = r#"
class Tracker {
    var evals: Int
}

impl Tracker {
    func failCheck() -> Bool {
        self.evals += 1
        return false
    }
}

func main() {
    let t = Tracker(evals: 0)
    assert(t.failCheck())
    print(t.evals)
}
"#;

    let debug_assert_run = build_and_run_single("assert_false_debug", assert_false_src, false);
    assert!(
        !debug_assert_run.status.success(),
        "`assert(false)` MUST trap in debug mode"
    );

    let release_assert_run = build_and_run_single("assert_false_release", assert_false_src, true);
    assert!(
        release_assert_run.status.success(),
        "`assert(false)` MUST succeed in `--release` mode:\nstderr: {}",
        String::from_utf8_lossy(&release_assert_run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&release_assert_run.stdout).trim(),
        "1",
        "side-effectful `assert(false)` condition must still execute once in `--release`"
    );

    // Part C: `precondition(false)` traps in BOTH debug AND `--release`!
    let precond_false_src = r#"
func main() {
    precondition(false)
    print("unreachable")
}
"#;

    for release in [false, true] {
        let run = build_and_run_single("precond_false", precond_false_src, release);
        assert!(
            !run.status.success(),
            "`precondition(false)` MUST trap in release={release}"
        );
        assert!(
            !String::from_utf8_lossy(&run.stdout).contains("unreachable"),
            "must not continue past failing `precondition(false)`"
        );
    }
}

// ============================================================================
// 3. Multi-Module Separate Compilation & `.meta` Incremental Rebuilds
// ============================================================================

#[test]
fn multi_module_point_separate_compilation_and_field_rename_invalidation() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg_dir = tmp.path().join("point_app");
    let bin_path = tmp.path().join("point_bin");

    write_files(
        &pkg_dir,
        &[
            (
                "finch.toml",
                "[package]\nname = \"point_app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/geometry/point.finch",
                r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}
"#,
            ),
            (
                "src/main.finch",
                r#"
import point_app.geometry

func main() {
    let start = geometry.Point(x: 3, y: 4)
    let end = start.copy(y: 8)
    print(start.y)
    print(end.y)
}
"#,
            ),
        ],
    );

    // 1. Clean build with `.meta` cache enabled -> expect `4` then `8`.
    let run1 = build_and_run_project("point_v1", &pkg_dir, &bin_path, false, true);
    assert!(run1.status.success());
    let lines1: Vec<&str> = std::str::from_utf8(&run1.stdout).unwrap().lines().collect();
    assert_eq!(lines1, vec!["4", "8"]);
    assert!(
        pkg_dir.join(".finch-cache/meta").is_dir(),
        "expected .finch-cache/meta directory after cached build"
    );

    // 2. Rename `x` -> `column` at its single declaration in `geometry/point.finch`.
    //    Old client using `x:` MUST fail compilation!
    fs::write(
        pkg_dir.join("src/geometry/point.finch"),
        "pub struct Point {\n    pub let column: Int\n    pub let y: Int\n}\n",
    )
    .unwrap();
    let bad_bin = tmp.path().join("point_bad_bin");
    let bad_build = build_finch(&pkg_dir, &bad_bin, false, true);
    assert!(
        !bad_build.status.success(),
        "client still using old `x:` label must fail after rename to `column`"
    );
    assert!(!bad_bin.exists());

    // 3. Update client to use `column:` in both construction and `copy`.
    fs::write(
        pkg_dir.join("src/main.finch"),
        r#"
import point_app.geometry

func main() {
    let start = geometry.Point(column: 3, y: 4)
    let shifted = start.copy(column: 5)
    let end = shifted.copy(y: 8)
    print(start.y)
    print(end.y)
    print(end.column)
}
"#,
    )
    .unwrap();

    // Verify `.meta` cache records invalidation for `geometry` on the host target!
    let checked = check(&CheckArgs {
        path: Some(pkg_dir.clone()),
        target: None,
        no_cache: false,
    })
    .expect("recheck updated client");
    let report = checked.cache_report.expect("cache report");
    assert!(
        report
            .modules
            .iter()
            .any(|m| matches!(m.status, InvalidationStatus::Invalidated { .. })),
        "renaming public field `x` -> `column` must invalidate `.meta` cache: {:?}",
        report.modules
    );

    let run2 = build_and_run_project("point_v2", &pkg_dir, &bin_path, false, true);
    assert!(run2.status.success());
    let lines2: Vec<&str> = std::str::from_utf8(&run2.stdout).unwrap().lines().collect();
    assert_eq!(lines2, vec!["4", "8", "5"]);
}

#[test]
fn multi_module_interval_validation_and_private_init_toggle() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg_dir = tmp.path().join("interval_app");
    let bin_path = tmp.path().join("interval_bin");

    let interval_with_private_init = r#"
pub enum RangeError {
    case invalidRange
}

pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
"#;

    let interval_without_init = r#"
pub enum RangeError {
    case invalidRange
}

pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
"#;

    write_files(
        &pkg_dir,
        &[
            (
                "finch.toml",
                "[package]\nname = \"interval_app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/geometry/interval.finch", interval_with_private_init),
            (
                "src/main.finch",
                r#"
import interval_app.geometry

func main() {
    let good = geometry.Interval.create(low: 2, high: 9)
    match good {
        case let .ok(iv) => {
            print(iv.low)
            print(iv.high)
        }
        case .err(_) => print("unexpected-err")
    }
    let bad = geometry.Interval.create(low: 9, high: 2)
    match bad {
        case .ok(_) => print("unexpected-ok")
        case .err(.invalidRange) => print("invalidRange")
    }
}
"#,
            ),
        ],
    );

    // 1. Valid factory call succeeds and reversed bounds return `.err(.invalidRange)`.
    let run1 = build_and_run_project("interval_v1", &pkg_dir, &bin_path, false, true);
    assert!(run1.status.success());
    let lines1: Vec<&str> = std::str::from_utf8(&run1.stdout).unwrap().lines().collect();
    assert_eq!(lines1, vec!["2", "9", "invalidRange"]);

    // 2. Remove private `init` leaving factory in place -> unchecked `Interval(...)` & `copy` compile!
    fs::write(
        pkg_dir.join("src/geometry/interval.finch"),
        interval_without_init,
    )
    .unwrap();
    fs::write(
        pkg_dir.join("src/main.finch"),
        r#"
import interval_app.geometry

func main() {
    let raw = geometry.Interval(low: 9, high: 2)
    let updated = raw.copy(low: 1)
    print(raw.low)
    print(updated.low)
    print(updated.high)
}
"#,
    )
    .unwrap();
    let run2 = build_and_run_project("interval_unchecked", &pkg_dir, &bin_path, false, true);
    assert!(run2.status.success());
    let lines2: Vec<&str> = std::str::from_utf8(&run2.stdout).unwrap().lines().collect();
    assert_eq!(lines2, vec!["9", "1", "2"]);

    // 3. Restore private `init` -> both incremental & clean builds reject unchecked calls again!
    fs::write(
        pkg_dir.join("src/geometry/interval.finch"),
        interval_with_private_init,
    )
    .unwrap();
    let rej_bin = tmp.path().join("interval_rej_bin");
    let inc_fail = build_finch(&pkg_dir, &rej_bin, false, true);
    assert!(
        !inc_fail.status.success(),
        "restored private init must reject unchecked construction (incremental)"
    );
    assert!(!rej_bin.exists());

    let clean_fail = build_finch(&pkg_dir, &rej_bin, false, false);
    assert!(
        !clean_fail.status.success(),
        "restored private init must reject unchecked construction (clean)"
    );
    assert!(!rej_bin.exists());
}

#[test]
fn multi_module_ticket_preserves_private_revision_across_copy() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg_dir = tmp.path().join("ticket_app");
    let bin_path = tmp.path().join("ticket_bin");

    write_files(
        &pkg_dir,
        &[
            (
                "finch.toml",
                "[package]\nname = \"ticket_app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/issues/ticket.finch",
                r#"
pub struct Ticket {
    pub let title: String
    let formatVersion: Int = 1
    var revision: Int = 0
}

pub func makeRev7(_ title: String) -> Ticket {
    var t = Ticket(title: title)
    precondition(t.formatVersion == 1)
    precondition(t.revision == 0)
    t.revision = 7
    return t
}

pub func inspectMeta(_ t: Ticket) -> (Int, Int) {
    return (t.formatVersion, t.revision)
}
"#,
            ),
            (
                "src/main.finch",
                r#"
import ticket_app.issues

func main() {
    let fresh = issues.Ticket(title: "Fresh")
    let (fv0, rev0) = issues.inspectMeta(fresh)
    print(fv0)
    print(rev0)

    let ticket = issues.makeRev7("Fix login")
    let renamed = ticket.copy(title: "Fix sign-in")
    let (fv1, rev1) = issues.inspectMeta(ticket)
    let (fv2, rev2) = issues.inspectMeta(renamed)
    print(renamed.title)
    print(fv1)
    print(rev1)
    print(fv2)
    print(rev2)
}
"#,
            ),
        ],
    );

    let run = build_and_run_project("ticket_copy", &pkg_dir, &bin_path, false, true);
    assert!(
        run.status.success(),
        "ticket_copy failed:\nstderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let lines: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
    assert_eq!(lines, vec!["1", "0", "Fix sign-in", "1", "7", "1", "7"]);
}

#[test]
fn multi_module_retry_settings_immutable_field_defaults() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg_dir = tmp.path().join("retry_app");
    let bin_path = tmp.path().join("retry_bin");

    write_files(
        &pkg_dir,
        &[
            (
                "finch.toml",
                "[package]\nname = \"retry_app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/config/retry.finch",
                r#"
pub struct RetrySettings {
    pub let retries: Int = 3
}
"#,
            ),
            (
                "src/main.finch",
                r#"
import retry_app.config

func main() {
    let standard = config.RetrySettings()
    var custom = config.RetrySettings(retries: 5)
    let saved = custom.copy()
    let changed = custom.copy(retries: 7)
    print(standard.retries)
    print(custom.retries)
    print(saved.retries)
    print(changed.retries)
    custom = changed
    print(custom.retries)
}
"#,
            ),
        ],
    );

    let run = build_and_run_project("retry_settings", &pkg_dir, &bin_path, false, true);
    assert!(
        run.status.success(),
        "retry_settings failed:\nstderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let lines: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
    assert_eq!(lines, vec!["3", "5", "5", "7", "7"]);
}

#[test]
fn multi_module_default_trait_method_edit_rebuilds_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg_dir = tmp.path().join("scored_app");
    let bin_path = tmp.path().join("scored_bin");

    write_files(
        &pkg_dir,
        &[
            (
                "finch.toml",
                "[package]\nname = \"scored_app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/scoring/scored.finch",
                r#"
pub trait Scored {
    func points() -> Int
    func label() -> String {
        f"{self.points()} points"
    }
}
"#,
            ),
            (
                "src/main.finch",
                r#"
import scored_app.scoring

struct Bonus {
    let amount: Int
}

impl scoring.Scored for Bonus {
    func points() -> Int { self.amount }
}

struct Medal {
    let name: String
    let value: Int
}

impl scoring.Scored for Medal {
    func points() -> Int { self.value }
    func label() -> String { self.name }
}

func caption<T: scoring.Scored>(_ item: T) -> String {
    item.label()
}

func main() {
    let b = Bonus(amount: 21)
    let m = Medal(name: "Gold", value: 50)
    print(b.label())
    print(caption(b))
    print(m.label())
    print(caption(m))
}
"#,
            ),
        ],
    );

    // 1. Build v1 with `.meta` cache: Bonus -> "21 points", Medal -> "Gold"
    let run1 = build_and_run_project("scored_v1", &pkg_dir, &bin_path, false, true);
    assert!(
        run1.status.success(),
        "scored_v1 failed:\nstderr: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    let lines1: Vec<&str> = std::str::from_utf8(&run1.stdout).unwrap().lines().collect();
    assert_eq!(lines1, vec!["21 points", "21 points", "Gold", "Gold"]);

    // 2. Edit default `Scored.label()` body in `scoring` module and rebuild incrementally!
    fs::write(
        pkg_dir.join("src/scoring/scored.finch"),
        r#"
pub trait Scored {
    func points() -> Int
    func label() -> String {
        f"{self.points()} pts"
    }
}
"#,
    )
    .unwrap();

    let run2 = build_and_run_project("scored_v2", &pkg_dir, &bin_path, false, true);
    assert!(
        run2.status.success(),
        "scored_v2 failed:\nstderr: {}",
        String::from_utf8_lossy(&run2.stderr)
    );
    let lines2: Vec<&str> = std::str::from_utf8(&run2.stdout).unwrap().lines().collect();
    assert_eq!(
        lines2,
        vec!["21 pts", "21 pts", "Gold", "Gold"],
        "editing default `Scored.label()` should update only Bonus, leaving Medal unchanged"
    );
}

// ============================================================================
// 4. `scoped(acquire:_:onExit:)`, `Drop`, & Replacement Order (`Screen`/`Token`)
// ============================================================================

#[test]
fn scoped_callbacks_drain_the_enclosing_stream_on_every_exit() {
    // A callback's MIR error edge used to unlock and propagate without
    // closing the cursor or draining the traversal (MIR009). A Finch
    // Result.err is still a value, so it reaches the explicit break.
    let src = r#"
import streams
import sync

enum Stop {
    case done
}

func sentinel() -> Int { 17 }

func main() {
    par let finished = sentinel()
    let left = Mutex(0)
    let right = Mutex(0)
    let permits = Semaphore(1)
    let exits = Atomic(0)
    var sum = 0
    for n in [1, 2, 3, 4].stream().buffer(capacity: 1) {
        let item: Result<Int, Stop> = scoped {
            if n == 3 { return .err(.done) }
            return .ok(n)
        } onExit: {
            _ = exits.add(1)
        }
        if item.isErr { break }
        _ = left.update { old in old + n }
        let x = left.withLock { value in (value, value) }
        let y = sync.withLocks(left, right) { a, b in ((a, b + 1), a + b) }
        let z = permits.withPermit { x + y }
        let reply = permits.tryWithPermit { z }
        sum += reply ?? 0
    }
    print(sum)
    print(exits.read())
    print(left.read() + right.read())
    print(finished)
}
"#;
    for release in [false, true] {
        let run = build_and_run_single("scoped_traversal", src, release);
        assert!(
            run.status.success(),
            "release={release} {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, b"9\n3\n5\n17\n");
    }
}

#[test]
fn scoped_acquire_on_exit_and_nested_inside_out_cleanup_native() {
    let src = r#"
class Log {
    var entries: [String]
}

impl Log {
    func push(_ s: String) {
        self.entries = self.entries.appending(s)
    }
}

enum WorkError {
    case boom
}

func runFallible(_ log: Log, _ tokenVal: Int, _ shouldFail: Bool) -> Result<Int, WorkError> {
    return scoped(acquire: {
        log.push("acq")
        return tokenVal
    }) { token in
        log.push(f"body-{token}")
        if shouldFail {
            return .err(.boom)
        }
        return .ok(token * 6)
    } onExit: { token in
        log.push(f"exit-{token}")
    }
}

func main() {
    let log = Log(entries: [])

    // 1. Nested `scoped` runs `onExit` inside-out!
    scoped {
        log.push("outer-body")
        scoped {
            log.push("inner-body")
        } onExit: {
            log.push("inner-exit")
        }
    } onExit: {
        log.push("outer-exit")
    }

    // 2. `scoped(acquire:_:onExit:)` through a helper capturing `log` on `.ok` and `.err` paths
    let r1 = runFallible(log, 7, false)
    let r2 = runFallible(log, 9, true)
    precondition(r1.unwrapOr(0) == 42)
    precondition(r2.isErr)

    for entry in log.entries {
        print(entry)
    }
}
"#;

    let run = build_and_run_single("scoped_native", src, false);
    assert!(
        run.status.success(),
        "scoped_native failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let lines: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
    assert_eq!(
        lines,
        vec![
            "outer-body",
            "inner-body",
            "inner-exit",
            "outer-exit",
            "acq",
            "body-7",
            "exit-7",
            "acq",
            "body-9",
            "exit-9",
        ]
    );
}

#[test]
fn drop_hook_and_screen_token_replacement_order_native_in_debug_and_release() {
    let src = r#"
class Slot {
    var active: Bool
    var drops: Int
}

class Subscription {
    let slot: Slot
}

impl Drop for Subscription {
    func drop() {
        self.slot.active = false
        self.slot.drops += 1
    }
}

struct ScreenState {
    let version: Int
    let token: Token?
}

class Screen {
    var state: ScreenState
    weak var weakToken: Token?
    var observedVersion: Int
    var tokenWasNil: Bool
    var weakTokenWasNil: Bool
    var dropCount: Int
}

class Token {
    weak var screen: Screen?
}

impl Drop for Token {
    func drop() {
        guard let screen = self.screen else { return }
        screen.dropCount += 1
        screen.observedVersion = screen.state.version
        screen.tokenWasNil = screen.state.token.isNone
        screen.weakTokenWasNil = screen.weakToken.isNone
    }
}

func useSubscription(_ slot: Slot) {
    let sub = Subscription(slot: slot)
    precondition(sub.slot.active)
}

func installToken(_ screen: Screen) {
    let tok = Token(screen: .some(screen))
    screen.weakToken = .some(tok)
    screen.state = ScreenState(version: 1, token: .some(tok))
}

func hasWeakToken(_ screen: Screen) -> Bool {
    return screen.weakToken.isSome
}

func main() {
    // 1. User-defined `Drop` on acyclic `Subscription`
    let slot = Slot(active: true, drops: 0)
    useSubscription(slot)
    precondition(!slot.active)
    precondition(slot.drops == 1)

    // 2. Replacement order (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`):
    //    `Drop` on displaced `Token` MUST see version 2, an empty `state.token`,
    //    and a nil weak reference (`screen.weakToken`) already invalidated before `Drop`!
    let screen = Screen(
        state: ScreenState(version: 0, token: nil),
        weakToken: nil,
        observedVersion: 0,
        tokenWasNil: false,
        weakTokenWasNil: false,
        dropCount: 0
    )
    installToken(screen)
    precondition(screen.dropCount == 0)
    precondition(hasWeakToken(screen))
    screen.state = ScreenState(version: 2, token: nil)
    print(screen.observedVersion)
    print(screen.tokenWasNil)
    print(screen.weakTokenWasNil)
    print(screen.dropCount)
}
"#;

    for release in [false, true] {
        let run = build_and_run_single("screen_token_replacement", src, release);
        assert!(
            run.status.success(),
            "[screen_token_replacement] (release={release}) failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            run.status,
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let lines: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
        assert_eq!(
            lines,
            vec!["2", "true", "true", "1"],
            "expected Drop to see version 2, empty token field, nil weakToken, and 1 drop (release={release})"
        );
    }
}

// ============================================================================
// 5. Runtime Startup Flags (`--finch-par-map-default=N`) & `--` Passthrough
// ============================================================================

#[test]
fn runtime_par_map_default_flag_validation_and_double_dash_passthrough() {
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("flags_app.finch");
    let bin_path = tmp.path().join("flags_app");

    fs::write(
        &src_path,
        r#"
func main() {
    let nums = [1, 2, 3, 4, 5, 6]
    let doubled = nums.parMap { n in n * 2 }
    var total = 0
    for v in doubled {
        total += v
    }
    print(total)
}
"#,
    )
    .expect("write flags_app.finch");

    let build_out = build_finch(&src_path, &bin_path, false, false);
    assert!(
        build_out.status.success(),
        "flags_app build failed:\nstderr: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    // 1. Valid `--finch-par-map-default=4` runs cleanly and computes `2*(1+..+6) = 42`.
    let ok_4 = Command::new(&bin_path)
        .arg("--finch-par-map-default=4")
        .output()
        .expect("run with --finch-par-map-default=4");
    assert!(
        ok_4.status.success(),
        "--finch-par-map-default=4 should succeed:\nstderr: {}",
        String::from_utf8_lossy(&ok_4.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_4.stdout).trim(), "42");

    // 2. Valid runtime default above 1,024 (`--finch-par-map-default=2048`) succeeds.
    let ok_2048 = Command::new(&bin_path)
        .arg("--finch-par-map-default=2048")
        .output()
        .expect("run with --finch-par-map-default=2048");
    assert!(
        ok_2048.status.success(),
        "--finch-par-map-default=2048 should succeed:\nstderr: {}",
        String::from_utf8_lossy(&ok_2048.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_2048.stdout).trim(), "42");

    // 3. Invalid runtime flags fail BEFORE `main` executes (empty stdout, non-zero exit).
    for bad_flag in [
        "--finch-par-map-default=0",
        "--finch-par-map-default=-5",
        "--finch-par-map-default=abc",
        "--finch-par-map-default",
        "--finch-unknown=1",
    ] {
        let bad = Command::new(&bin_path)
            .arg(bad_flag)
            .output()
            .expect("run with invalid runtime flag");
        assert!(
            !bad.status.success(),
            "flag `{bad_flag}` must fail before main"
        );
        assert!(
            String::from_utf8_lossy(&bad.stdout).trim().is_empty(),
            "main must NOT run when `{bad_flag}` is rejected, got stdout: {}",
            String::from_utf8_lossy(&bad.stdout)
        );
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            stderr.contains("finch runtime error") && stderr.contains(bad_flag),
            "expected clear runtime flag error naming `{bad_flag}`, got:\n{stderr}"
        );
    }

    // 4. `--` application argument passthrough leaves subsequent args untouched even if
    //    they look like invalid `--finch-*` flags!
    let passthrough = Command::new(&bin_path)
        .args([
            "--finch-par-map-default=4",
            "--",
            "--finch-par-map-default=0",
            "--finch-unknown=1",
            "user-arg",
        ])
        .output()
        .expect("run with -- passthrough");
    assert!(
        passthrough.status.success(),
        "args after `--` must be ignored by runtime flag parser:\nstderr: {}",
        String::from_utf8_lossy(&passthrough.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&passthrough.stdout).trim(), "42");
}

#[test]
fn idle_room_member_actor_cycle_releases_resource_once_in_debug_and_release() {
    let source = r#"
import tasks
import time

class Tracker {
    let drops: Atomic<Int> = Atomic(0)
}

class Probe {
    let tracker: Tracker
}

impl Drop for Probe {
    func drop() {
        _ = self.tracker.drops.add(1)
    }
}

actor Room {
    let probe: Probe
    var members: [Member] = []
}

actor Member {
    let room: Room
}

impl Room {
    func add(_ member: Member) {
        self.members = self.members.appending(member)
    }

    func count() -> Int { self.members.count }
}

func makeRoom(_ tracker: Tracker) {
    let probe = Probe(tracker: tracker)
    let room = Room(probe: probe)
    let member = Member(room: room)
    room.add(member)
    tasks.yieldNow()
    precondition(room.count() == 1)
    precondition(tracker.drops.read() == 0)
}

func main() {
    let tracker = Tracker()
    makeRoom(tracker)
    // The search for dead groups may use one hundredth of the running time. If
    // the system pauses it for long, it goes on later.
    for _ in 0..<2_000 {
        if tracker.drops.read() > 0 { break }
        tasks.sleep(Duration.milliseconds(5))
        tasks.yieldNow()
    }
    print(tracker.drops.read())
    precondition(tracker.drops.read() == 1)
}
"#;
    for release in [false, true] {
        let out = build_and_run_single("room_member_cycle", source, release);
        assert!(
            out.status.success(),
            "actor cleanup failed (release={release}): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
    }
}

#[test]
fn private_native_calls_and_portable_bit_counts_in_both_profiles() {
    let source = r#"
import bignum
import bits

func countOnes(_ x: UInt) -> Int {
    return 44
}

func rt_bignum_parse_radix(_ text: String, radix: Int) -> [UInt8]? {
    return .some([UInt8(42)])
}

func __rt_example(_ a: Int, _ ignored: Int) -> Int {
    return a
}

class Calls {
    var sequence: Int = 0
}

impl Calls {
    func mark(_ n: Int) -> Int {
        self.sequence = self.sequence * 10 + n
        return n
    }
}

func main() -> Result<Void, BigNumError> {
    let calls = Calls()
    let first = __rt_example(calls.mark(1), __rt_example(calls.mark(2), calls.mark(3)))
    precondition(first == 1)
    precondition(calls.sequence == 123)
    guard let local = rt_bignum_parse_radix("ff", radix: 16) else {
        return .err(.invalidSyntax("local"))
    }
    precondition(local[0] == UInt8(42))
    precondition(countOnes(UInt(13)) == 44)
    var mask = UInt(0)
    var n = 0
    while n <= 64 {
        precondition(bits.countOnes(mask) == n)
        precondition(bits.countOnes(mask ^ (UInt(0) &- UInt(1))) == 64 - n)
        mask = (mask << UInt(1)) | UInt(1)
        n += 1
    }
    let word = BigUInt.parseRadix("ff", radix: 16)?
    let text = word.toRadixString(36)?
    print(text)
    let large = BigUInt.parse("1208925819614629174706177123456789")?
    var base = 2
    while base <= 36 {
        let rendered = large.toRadixString(base)?
        let parsed = BigUInt.parseRadix(rendered, radix: base)?
        let zero = BigUInt.zero().toRadixString(base)?
        precondition(large == parsed)
        precondition(zero == "0")
        base += 1
    }
    precondition(BigUInt.zero().toRadixString(1) == .err(.invalidRadix(1)))
    precondition(large.toRadixString(37) == .err(.invalidRadix(37)))
    precondition(BigUInt.parseRadix("?", radix: 16) == .err(.invalidSyntax("?")))
    let five = BigUInt.fromInt(5)?
    let six = BigUInt.fromInt(6)?
    precondition(five.checkedSubtract(five) == .some(BigUInt.zero()))
    precondition(five.checkedSubtract(six) == nil)
    precondition(five.subtractingClamped(six).isZero())
    let neg = BigInt.fromInt(-7)
    let divisor = BigInt.fromInt(-3)
    let euclid = neg.euclideanDivRem(divisor)?
    let trunc = neg.truncatingDivRem(divisor)?
    precondition(euclid.0.toInt() == .some(3) && euclid.1.toInt() == .some(2))
    precondition(trunc.0.toInt() == .some(2) && trunc.1.toInt() == .some(-1))
    return .ok(())
}
"#;
    for release in [false, true] {
        let output = build_and_run_single("public_builtins", source, release);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "73");
    }
}

#[test]
fn composite_collection_keys_and_payload_equality_in_both_profiles() {
    let source = r#"
struct Padding: Equatable, Hashable {
    let flag: Bool
    let second: Int
    let word: String?
}

struct Entry<T: Hashable> {
    let name: String
    let key: T
}

impl<T: Hashable> Equatable for Entry<T> {
    func equals(_ other: Entry<T>) -> Bool { self.key == other.key }
}

impl<T: Hashable> Hashable for Entry<T> {
    func hash(into hasher: Hasher) { hasher.combine(self.key) }
}

enum Lookup: Hashable, Equatable {
    case unknown
    case known(String)
}

class Counter {
    let total: Atomic<Int> = Atomic(0)
}

class Counted {
    let counter: Counter
}

impl Drop for Counted {
    func drop() { _ = self.counter.total.add(1) }
}

func readIndexed(_ counter: Counter) {
    let values = [Counted(counter: counter)]
    let one = values[0]
    let two = values[0]
    precondition(one.counter.total.read() == 0)
    precondition(two.counter.total.read() == 0)
}

struct Row {
    let key: Int
    let value: Counted
}
func writeIndexed(_ counter: Counter) {
    var values = [Row(key: 0, value: Counted(counter: counter))]
    let snapshot = values
    values[0] = Row(key: 1, value: Counted(counter: counter))
    values[0] = values[0]
    let next = values.replacing(at: 0, with: Row(key: 2, value: Counted(counter: counter)))
    precondition(snapshot[0].key == 0)
    precondition(values[0].key == 1)
    precondition(next[0].key == 2)
    let sorted = [next[0], values[0], snapshot[0]].sorted(by: { a, b in a.key < b.key })
    precondition(sorted[0].key == 0 && sorted[1].key == 1 && sorted[2].key == 2)
    precondition(counter.total.read() == 0)
}

func main() {
    let counter = Counter()
    readIndexed(counter)
    precondition(counter.total.read() == 1)
    let writes = Counter()
    writeIndexed(writes)
    precondition(writes.total.read() == 3)
    var label = "before"
    var names = [""]
    names[0] = label
    label = "after"
    precondition(names[0] == "before" && label == "after")
    let a = Padding(flag: false, second: 12, word: nil)
    let b = Padding(flag: false, second: 13, word: nil)
    let c = Padding(flag: false, second: 13, word: .some("x"))
    let d = Padding(flag: false, second: 13, word: .some("y"))
    let same = Padding(flag: false, second: 13, word: .some("y" + ""))
    precondition(Set.from([a, b, c, d, same]).count == 4)
    let map = [a: "a", b: "b", c: "c", d: "d"]
    precondition(map.count == 4 && map[same] == .some("d"))
    let u = Entry(name: "first", key: "id-" + "1")
    let v = Entry(name: "second", key: "id-1")
    let w = Entry(name: "third", key: "id-2")
    precondition(Set.from([u, v, w]).count == 2)
    let entries = [u: "first", w: "third"]
    precondition(entries[v] == .some("first"))
    let lookups: [Lookup] = [.unknown, .known("a"), .known("b"), .known("a")]
    precondition(Set.from(lookups).count == 3)
    precondition(Set.from([UInt16(0), UInt16(256), UInt16(0)]).count == 2)
    let result: Result<[String], String> = .ok(["left", "right"])
    precondition(result != .ok(["left", "wrong"]))
    precondition(result != .err("wrong"))
    precondition(result == .ok(["left", "right"]))
    let streamValues: [Result<Int, String>] = [.ok(2), .err("bad")]
    precondition(streamValues == [.ok(2), .err("bad")])
    precondition(streamValues != [.ok(2), .err("good")])
    precondition(streamValues != [.ok(2), .ok(2)])
    precondition((1, ["one"]) != (1, ["two"]))
    precondition(Set.from([u, w]) == Set.from([w, v]))
    precondition(Set.from([u]) != Set.from([w]))
    precondition([1: "a", 2: "b"] == [2: "b", 1: "a"])
    precondition([1: "a", 2: "b"] != [2: "a", 1: "b"])
    print("ok")
}
"#;
    for release in [false, true] {
        let output = build_and_run_single("composite_keys", source, release);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}

#[test]
fn dns_local_udp_tcp_fallback_records_errors_and_cancellation_in_both_profiles() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::time::{Duration, Instant};

    fn response(query: &[u8], flags: u16, answer: &[u8]) -> Vec<u8> {
        let mut result = query.to_vec();
        result[2..4].copy_from_slice(&flags.to_be_bytes());
        result[7] = u8::from(!answer.is_empty());
        result.extend(answer);
        result
    }

    fn record(kind: u16, ttl: u32, data: &[u8]) -> Vec<u8> {
        let mut result = vec![0xc0, 0x0c];
        result.extend(kind.to_be_bytes());
        result.extend(1u16.to_be_bytes());
        result.extend(ttl.to_be_bytes());
        result.extend((data.len() as u16).to_be_bytes());
        result.extend(data);
        result
    }

    for release in [false, true] {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = tcp.local_addr().unwrap();
        let udp = UdpSocket::bind(endpoint).unwrap();
        let source = r#"
import dns
import ip
import tasks
import time

func main() {
    guard case let .ok(server) = SocketAddress.parse("ENDPOINT") else {
        precondition(false)
        return
    }
    let client = DnsClient.at(server)
    // With 7 seconds the client asks again after 1 second and not earlier.
    let v4 = client.query("birds.test.", type: .a, timeout: time.Duration.seconds(7))
    guard case let .ok(answer) = v4 else {
        precondition(false)
        return
    }
    precondition(answer.records.count == 1)
    let record = answer.records[0]
    precondition(record.name == "birds.test." && record.ttl == UInt32(0))
    guard case let .a(ip) = record.data else {
        precondition(false)
        return
    }
    precondition(ip.description() == "192.0.2.7")
    // The fixture accepts two more TCP connections without reading a
    // UDP probe. The second TCP answer itself claims to be truncated.
    let stream = DnsClient.tcp(server)
    precondition(stream.query("birds.test", type: .a, timeout: time.Duration.seconds(2)) == v4)
    precondition(stream.query("birds.test", type: .a, timeout: time.Duration.seconds(2)) == .err(.protocolError))
    guard case let .ok(ipv6) = client.query("birds.test", type: .aaaa, timeout: time.Duration.seconds(7)) else {
        precondition(false)
        return
    }
    precondition(ipv6.records[0].ttl == UInt32(900))
    guard case let .aaaa(ip6) = ipv6.records[0].data else {
        precondition(false)
        return
    }
    precondition(ip6.description() == "2001:db8::7")
    precondition(client.query("birds.test", type: .mx, timeout: time.Duration.seconds(7)) == .ok(DnsAnswer(records: [])))
    precondition(client.query("birds.test", type: .ptr, timeout: time.Duration.seconds(7)) == .err(.nxDomain("birds.test")))
    precondition(client.query("birds.test", type: .srv, timeout: time.Duration.seconds(7)) == .err(.refused(5)))
    precondition(client.query("birds.test", type: .cname, timeout: time.Duration.seconds(7)) == .err(.temporaryFailure(2)))
    precondition(client.query("birds.test", type: .txt, timeout: time.Duration.seconds(7)) == .err(.protocolError))
    // Two packets that belong to other questions come before these replies.
    precondition(client.query("birds.test", type: .a, timeout: time.Duration.seconds(7)) == .ok(DnsAnswer(records: [])))
    precondition(client.query("birds.test", type: .a, timeout: time.Duration.seconds(7)) == .ok(DnsAnswer(records: [])))
    precondition(client.query("birds.test", type: .a, timeout: time.Duration.milliseconds(40)) == .err(.timedOut))
    let cancelled = tasks.withTimeout(time.Duration.milliseconds(50)) { () -> Result<DnsAnswer, ResolveError> in
        return client.query("birds.test", type: .a, timeout: time.Duration.seconds(2))
    }
    guard case .err(.expired) = cancelled else {
        precondition(false)
        return
    }
    print("ok")
}
"#.replace("ENDPOINT",&endpoint.to_string());
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("dns.finch");
        let bin = dir.path().join("dns");
        fs::write(&src, &source).unwrap();
        let built = build_finch(&src, &bin, release, false);
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let fixture = std::thread::spawn(move || {
            udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut packet = [0; 512];
            for n in 0..11 {
                let (size, peer) = udp.recv_from(&mut packet).unwrap();
                let request = &packet[..size];
                assert_eq!(&request[12..size - 4], b"\x05birds\x04test\0");
                let reply = match n {
                    0 => response(request, 0x8380, &[]),
                    1 => response(
                        request,
                        0x8180,
                        &record(
                            28,
                            900,
                            &"2001:db8::7"
                                .parse::<std::net::Ipv6Addr>()
                                .unwrap()
                                .octets(),
                        ),
                    ),
                    2 => response(request, 0x8180, &[]),
                    3 => response(request, 0x8183, &[]),
                    4 => response(request, 0x8185, &[]),
                    5 => response(request, 0x8182, &[]),
                    6 => response(request, 0x8180, &record(16, 1, &[5, 0])),
                    7 => {
                        let mut bad = response(request, 0x8180, &[]);
                        bad[0] ^= 1;
                        udp.send_to(&bad, peer).unwrap();
                        response(request, 0x8180, &[])
                    }
                    8 => {
                        let mut bad = response(request, 0x8180, &[]);
                        bad[13] = b'x';
                        udp.send_to(&bad, peer).unwrap();
                        response(request, 0x8180, &[])
                    }
                    _ => continue,
                };
                udp.send_to(&reply, peer).unwrap();
                if n == 0 {
                    tcp.set_nonblocking(true).unwrap();
                    for attempt in 0..3 {
                        let start = Instant::now();
                        let mut stream = loop {
                            match tcp.accept() {
                                Ok((s, _)) => break s,
                                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                    assert!(start.elapsed() < Duration::from_secs(3));
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                                Err(error) => panic!("{error}"),
                            }
                        };
                        // macOS accepts a nonblocking socket from this listener.
                        // The prefix and query may arrive separately. Put the
                        // fixture back into bounded blocking mode for read_exact.
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut length = [0; 2];
                        stream.read_exact(&mut length).unwrap();
                        let mut bytes = vec![0; usize::from(u16::from_be_bytes(length))];
                        stream.read_exact(&mut bytes).unwrap();
                        if attempt == 0 {
                            // UDP fallback must preserve the original transaction ID.
                            assert_eq!(bytes, request);
                        } else {
                            assert_eq!(&bytes[2..], &request[2..]);
                        }
                        let answer = if attempt == 2 {
                            response(&bytes, 0x8380, &[])
                        } else {
                            response(&bytes, 0x8180, &record(1, 0, &[192, 0, 2, 7]))
                        };
                        let prefix = (answer.len() as u16).to_be_bytes();
                        stream.write_all(&prefix[..1]).unwrap();
                        stream.write_all(&prefix[1..]).unwrap();
                        stream.write_all(&answer).unwrap();
                    }
                }
            }
            // The last questions are repeated, so the port has to stay open.
            udp
        });
        let output = Command::new(bin).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture.join().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}

#[test]
fn http_server_bounds_parsing_and_drains_before_returning_in_both_profiles() {
    let source = r#"import http
import io
import sync
import tasks
import time

class Requests {
    let active: Atomic<Int> = Atomic(0)
    let entered: Atomic<Int> = Atomic(0)
}

func probe(_ port: Int, _ request: String, _ status: Int) -> Result<Void, HttpError> {
    let sock = Socket.connect(f"127.0.0.1:{port}").mapError { _ in HttpError.transport("connect") }?
    return scoped {
        sock.writeBytes(request.utf8.toArray()).mapError { _ in HttpError.transport("write") }?
        let bytes = sock.read(maxBytes: 100).mapError { _ in HttpError.transport("read") }?
        precondition((String.fromUtf8(bytes) ?? "").hasPrefix(f"HTTP/1.1 {status} "))
        return .ok(())
    } onExit: { sock.close() }
}

func run() -> Result<Void, HttpError> {
    precondition(Server.bind("127.0.0.1:0", maxInFlight: 0).err().isSome)
    let state = Requests()
    let router = Router.builder()
        .get("/") { _ in Response.ok("ok") }
        .get("/slow") { _ in
            scoped {
                precondition(state.active.add(1) == 1)
                _ = state.entered.add(1)
                tasks.sleep(time.Duration.seconds(10))
                return Response.ok("too late")
            } onExit: { _ = state.active.add(-1) }
        }
        .build()?
    let stop = tasks.Cancellation()
    let server = Server.bind("127.0.0.1:0", maxInFlight: 1, maxHeaderBytes: 160, maxBodyBytes: 4, grace: time.Duration.milliseconds(25))?
    let port = server.localPort()
    let client = http.clientWithTransport(GreenHttp1Transport.direct())
    par let service = server.serve(router, until: stop)
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nContent-Length: 5\r\n\r\n", 413)?
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nContent-Length: 2\r\nContent-Length: 1\r\n\r\n", 400)?
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n", 400)?
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\n", 413)?
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nTransfer-Encoding: chunked\r\n\r\nz\r\n", 400)?
    let large = "0123456789012345678901234567890123456789012345678901234567890123456789"
    probe(port, f"GET / HTTP/1.1\r\nHost: b\r\nX-Header: {large}\r\nY-Header: {large}\r\n\r\n", 431)?
    probe(port, "GET / HTTP/1.1\r\nHost: b\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n", 200)?
    let url = f"http://127.0.0.1:{port}/slow"
    par let first = client.get(url)
    while state.entered.read() == 0 { tasks.sleep(time.Duration.milliseconds(1)) }
    par let second = client.get(url)
    tasks.sleep(time.Duration.milliseconds(15))
    stop.cancel()
    stop.cancel()
    service?
    precondition(first.err().isSome)
    precondition(second.err().isSome)
    precondition(state.entered.read() == 1)
    precondition(state.active.read() == 0)
    precondition(server.serve(router, until: stop).err().isSome)
    let idle = Server.bind("127.0.0.1:0", maxInFlight: 3)?
    let idleStop = tasks.Cancellation()
    par let serving = idle.serve(router, until: idleStop)
    tasks.sleep(time.Duration.milliseconds(10))
    idleStop.cancel()
    serving?
    let broken = Server.bind("127.0.0.1:0", maxInFlight: 1)?
    broken.close()
    precondition(broken.serve(router, until: tasks.Cancellation()).err().isSome)
    print("bounded and drained")
    return .ok(())
}

func main() {
    let result = tasks.withTimeout(time.Duration.seconds(3)) { run() }
    precondition(result.err().isNone)
}
"#;
    for release in [false, true] {
        let out = build_and_run_single("http_server", source, release);
        assert!(
            out.status.success(),
            "release={release}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "bounded and drained\n"
        );
    }
}

#[test]
fn http_streaming_to_slow_files_is_bounded_and_starts_before_final_read() {
    // Generated stops after its first block until the writer confirms
    // a real write. A buffering transport would time out before that.
    let program = r#"import http
import io
import tasks
import sync
import time

class Progress {
    let offered: Atomic<Int> = Atomic(0)
    let written: Atomic<Int> = Atomic(0)
    let peak: Mutex<Int> = Mutex(0)
}

class Generated {
    let progress: Progress
    let chunk: [UInt8]
    var remaining: Int
}

impl io.ByteReader for Generated {
    func read(_ maxBytes: Int) -> Result<[UInt8], IOError> {
        guard maxBytes > 0 else { return .err(.other("bad read")) }
        if self.remaining == 0 { return .ok([]) }
        if self.progress.offered.read() > 0 {
            while self.progress.written.read() == 0 { tasks.sleep(time.Duration.milliseconds(1)) }
        }
        precondition(self.chunk.count <= maxBytes)
        self.remaining -= 1
        _ = self.progress.offered.add(self.chunk.count)
        return .ok(self.chunk)
    }
}

struct SlowFile {
    let progress: Progress
    let file: io.FileWriter
}

impl io.ByteWriter for SlowFile {
    func writeAll(_ chunk: [UInt8]) -> Result<Void, IOError> {
        precondition(chunk.count > 0 && chunk.count <= 16384)
        _ = self.progress.peak.update { old in if old > chunk.count { old } else { chunk.count } }
        tasks.sleep(time.Duration.milliseconds(1))
        self.file.writeAll(chunk)?
        _ = self.progress.written.add(chunk.count)
        return .ok(())
    }
}

func serve(_ listener: Listener, _ progress: Progress, _ blocks: Int) -> Result<Void, HttpError> {
    let socket = listener.accept().mapError { _ in HttpError.transport("accept") }?
    return scoped {
        _ = http.readHttp1Request(socket)?
        let source = Generated(progress: progress, chunk: "a".repeating(16384).utf8.toArray(), remaining: blocks)
        let head = ResponseHead(status: 200, headers: Headers.empty())
        return http.writeHttp1Body(socket, head: head, body: source)
    } onExit: { socket.close() }
}

func download(_ blocks: Int) -> Result<Void, HttpError> {
    let listener = Listener.bind("127.0.0.1:0").mapError { _ in HttpError.transport("bind") }?
    return scoped {
        let progress = Progress()
        par let service = serve(listener, progress, blocks)
        let client = http.clientWithTransport(GreenHttp1Transport.direct())
        let req = Request.get(f"http://127.0.0.1:{listener.localPort()}/file")
        let result: Result<Int, BodyError<IOError>> = client.withResponseBody(req) { head, reader in
            precondition(head.status == 200)
            let limited = io.limitReader(reader, maxBytes: blocks * 16384)
            return io.withWriter(f"OUTPUT_DIRECTORY/output-{blocks}") { file in
                io.pumpBytes(from: limited, to: SlowFile(progress: progress, file: file))
            }
        }
        precondition(result.ok() == .some(16384 * blocks))
        service?
        precondition(progress.written.read() == progress.offered.read())
        print(f"{blocks} blocks, peak {progress.peak.read()}")
        return .ok(())
    } onExit: { listener.close() }
}

func main() {
    let result: Result<Void, TimeoutError<HttpError>> = tasks.withTimeout(time.Duration.seconds(12)) {
        download(4)?
        return download(128)
    }
    precondition(result.err().isNone)
}
"#;
    for release in [false, true] {
        let files = TempDir::new().unwrap();
        let source = program.replace("OUTPUT_DIRECTORY", files.path().to_str().unwrap());
        let out = build_and_run_single("http_streaming", &source, release);
        assert!(
            out.status.success(),
            "release={release}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let mut lines = stdout.lines();
        for blocks in [4, 128] {
            let prefix = format!("{blocks} blocks, peak ");
            let peak: usize = lines
                .next()
                .unwrap()
                .strip_prefix(&prefix)
                .unwrap()
                .parse()
                .unwrap();
            assert!((1..=16384).contains(&peak), "peak write {peak}");
            let file = fs::read(files.path().join(format!("output-{blocks}"))).unwrap();
            assert_eq!(file.len(), blocks * 16384);
            assert!(file.iter().all(|&b| b == b'a'));
        }
        assert!(lines.next().is_none());
    }
}
