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
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use finchc::cache::InvalidationStatus;
use finchc::cli::CheckArgs;
use finchc::driver::check;
use tempfile::TempDir;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn runtime_lib_path() -> &'static Path {
    static RT_LIB: OnceLock<PathBuf> = OnceLock::new();
    RT_LIB
        .get_or_init(|| {
            let bin = PathBuf::from(env!("CARGO_BIN_EXE_finchc"));
            if let Some(target_profile_dir) = bin.parent() {
                let candidate = target_profile_dir.join("libfinch_rt.a");
                if candidate.is_file() {
                    return candidate;
                }
            }
            let root = workspace_root();
            let debug_lib = root.join("target/debug/libfinch_rt.a");
            if debug_lib.is_file() {
                return debug_lib;
            }
            let status = Command::new("cargo")
                .args(["build", "-p", "finch-rt"])
                .current_dir(&root)
                .status()
                .expect("build finch-rt staticlib");
            assert!(status.success(), "cargo build -p finch-rt failed");
            assert!(
                debug_lib.is_file(),
                "expected libfinch_rt.a at {}",
                debug_lib.display()
            );
            debug_lib
        })
        .as_path()
}

fn build_finch(input: &Path, output_bin: &Path, release: bool, use_cache: bool) -> Output {
    let mut args = vec![
        "build".to_string(),
        input.to_str().unwrap().to_string(),
        "-o".to_string(),
        output_bin.to_str().unwrap().to_string(),
        "--runtime-lib".to_string(),
        runtime_lib_path().to_str().unwrap().to_string(),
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

    // Verify `.meta` cache records invalidation for `geometry`!
    let checked = check(&CheckArgs {
        path: Some(pkg_dir.clone()),
        target: Some("aarch64-apple-darwin".to_string()),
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
        "\(self.points()) points"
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
        "\(self.points()) pts"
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
        log.push("body-\(token)")
        if shouldFail {
            return .err(.boom)
        }
        return .ok(token * 6)
    } onExit: { token in
        log.push("exit-\(token)")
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
