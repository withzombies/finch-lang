//! End-to-end CLI and driver tests for `finchc`.
//!
//! Exercises the compiled `finchc` binary and library API across:
//! - `new` / `init` scaffolding + `check` on generated projects
//! - single-file and `finch.toml` directory `check` (positive & **Reject** cases)
//! - 2-function Rust crate in `TempDir` with selective export rejecting the
//!   unselected function BEFORE linking (`guide/src/json-and-rust-interop.md#selected-exports-exports--`)
//! - missing explicit `--runtime-lib` clean diagnostic (historical design archive: `book/plan.md`)
//! - `check` of a package with path dependencies, which writes no cache
//! - `dump-ast`, `dump-hir`, `dump-mir`, `dump-clif`, and `--version`/`--help`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use finchc::cli::{BuildArgs, CheckArgs, CompileOptions, DumpArgs};
use finchc::driver::{DriverError, build, check, dump_ast, dump_clif, dump_hir, dump_mir};
use finchc::runtime_locator::RuntimeLocateError;
use tempfile::TempDir;

#[allow(dead_code)]
mod common;

fn run_finchc(args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_finchc"));
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("failed to execute finchc binary")
}

#[test]
fn only_the_root_module_can_supply_a_program_entry_point() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join("src/lib")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"starter\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib/test.finch"),
        "pub func main() { print(5) }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.finch"),
        "import starter.lib\nfunc start() { lib.main() }\n",
    )
    .unwrap();

    let check = run_finchc(&["check", "."], Some(root));
    assert!(check.status.success(), "{check:?}");
    for args in [&["build", ".", "-o", "starter"][..], &["interpret", "."]] {
        let result = run_finchc(args, Some(root));
        let text = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(
            text.contains("E0379") && text.contains("main.finch:1:1"),
            "{text}"
        );
        assert!(!root.join("starter").exists());
    }
}

#[test]
fn version_and_help_flags_succeed() {
    let ver = run_finchc(&["--version"], None);
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(stdout.starts_with("finchc "), "got: {stdout}");
    assert_eq!(stdout.lines().count(), 1, "scripts read this line");

    let ver = run_finchc(&["--version", "--verbose"], None);
    let sources = format!("runtime sources: {}\n", finchc::RUNTIME_SOURCES);
    assert_eq!(
        String::from_utf8_lossy(&ver.stdout),
        stdout + sources.as_str()
    );

    let help = run_finchc(&["--help"], None);
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    for sub in [
        "build",
        "run",
        "check",
        "test",
        "new",
        "init",
        "dump-ast",
        "dump-hir",
        "dump-mir",
        "dump-clif",
    ] {
        assert!(help_out.contains(sub), "help missing `{sub}`:\n{help_out}");
    }

    let build_help = run_finchc(&["build", "--help"], None);
    assert!(build_help.status.success());
    assert!(String::from_utf8_lossy(&build_help.stdout).contains("--runtime-lib"));
}

#[test]
fn finch_platform_names_select_the_same_branches_as_toolchain_triples() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("platform.finch");
    for (name, triple, condition) in [
        (
            "macos-arm64",
            "aarch64-apple-darwin",
            "os(macOS) && arch(arm64)",
        ),
        (
            "linux-arm64",
            "aarch64-unknown-linux-gnu",
            "os(Linux) && arch(arm64)",
        ),
        (
            "linux-x64",
            "x86_64-unknown-linux-gnu",
            "os(Linux) && arch(x64) && arch(x86_64)",
        ),
    ] {
        let code = format!(
            "func main() {{\n#if {condition}\nprint(42)\n#else\nwrongPlatform()\n#endif\n}}\n"
        );
        fs::write(&file, code).expect("platform fixture");
        for target in [name, triple] {
            let output = run_finchc(
                &["check", "platform.finch", "--target", target],
                Some(tmp.path()),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stderr.contains(&format!("({name})")),
                "{stderr}"
            );
        }
    }

    fs::write(
        file,
        "func main() {\n#if arch(riscv64)\nprint(42)\n#endif\n}",
    )
    .unwrap();
    let output = run_finchc(&["check", "platform.finch"], Some(tmp.path()));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    for expected in ["E0013", "arch", "riscv64", "`arm64` and `x64`"] {
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn scaffold_new_and_init_projects_pass_finchc_check() {
    let tmp = TempDir::new().expect("tempdir");
    let app_dir = tmp.path().join("demo_app");

    // `finchc new demo_app`
    let new_out = run_finchc(&["new", app_dir.to_str().unwrap()], None);
    assert!(
        new_out.status.success(),
        "finchc new failed: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    assert!(app_dir.join("finch.toml").is_file());
    assert!(app_dir.join("src/main.finch").is_file());
    assert!(app_dir.join(".gitignore").is_file());

    // `finchc check` inside the newly scaffolded directory (default cwd discovery)
    let check_out = run_finchc(&["check"], Some(&app_dir));
    assert!(
        check_out.status.success(),
        "finchc check failed on scaffolded project:\n{}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    // A check writes nothing into the package.
    assert!(!app_dir.join(".finch-cache").exists());

    // `finchc init` in an existing directory with custom main.finch
    let existing = tmp.path().join("existing_app");
    fs::create_dir_all(existing.join("src")).unwrap();
    fs::write(
        existing.join("src/main.finch"),
        "func add(_ a: Int, _ b: Int) -> Int { return a + b }\nfunc main() { print(add(19, 23)) }\n",
    )
    .unwrap();

    let init_out = run_finchc(&["init", existing.to_str().unwrap()], None);
    assert!(
        init_out.status.success(),
        "finchc init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let check_existing = run_finchc(&["check", existing.to_str().unwrap()], None);
    assert!(
        check_existing.status.success(),
        "finchc check failed on initialized project:\n{}",
        String::from_utf8_lossy(&check_existing.stderr)
    );
}

#[test]
fn check_and_build_reject_invalid_program_with_located_diagnostic_and_no_output() {
    let tmp = TempDir::new().expect("tempdir");

    // Positive single-file case (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`).
    let good_file = tmp.path().join("answer.finch");
    fs::write(
        &good_file,
        "\
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, 23)
    print(answer)
}
",
    )
    .unwrap();

    let good_check = run_finchc(&["check", good_file.to_str().unwrap()], None);
    assert!(
        good_check.status.success(),
        "valid answer.finch failed check:\n{}",
        String::from_utf8_lossy(&good_check.stderr)
    );

    // Reject case (`guide/src/functions-and-closures.md#defining-and-calling-functions`): `let answer = add(19, print(23))`
    let bad_file = tmp.path().join("bad_answer.finch");
    fs::write(
        &bad_file,
        "\
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, print(23))
    print(answer)
}
",
    )
    .unwrap();

    let out_bin = tmp.path().join("bad_answer_bin");
    let bad_build = run_finchc(
        &[
            "build",
            bad_file.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
            "--keep-obj",
        ],
        None,
    );
    assert!(!bad_build.status.success(), "bad program must fail build");
    let stderr = String::from_utf8_lossy(&bad_build.stderr);
    assert!(
        stderr.contains("bad_answer.finch:6:"),
        "expected file:line location in diagnostic:\n{stderr}"
    );
    assert!(
        stderr.contains("Int") && stderr.contains("Void"),
        "expected Int vs Void type mismatch in diagnostic:\n{stderr}"
    );
    // Crucial: NO object or executable emitted after a front-end error!
    assert!(!out_bin.exists(), "no binary may be created after error");
    assert!(
        !tmp.path().join("bad_answer_bin.o").exists(),
        "no object file may be created after error"
    );
}

#[test]
fn two_function_rust_crate_rejects_unselected_function_before_linking() {
    let tmp = TempDir::new().expect("tempdir");

    // 2-function Rust crate (`guide/src/json-and-rust-interop.md#selected-exports-exports--`).
    let math_dir = tmp.path().join("math_rs");
    fs::create_dir_all(math_dir.join("src")).unwrap();
    fs::write(
        math_dir.join("Cargo.toml"),
        "[package]\nname = \"math_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        math_dir.join("src/lib.rs"),
        r#"
pub fn add_ints(a: i64, b: i64) -> i64 {
    a + b
}

pub fn multiply_ints(a: i64, b: i64) -> i64 {
    a * b
}
"#,
    )
    .unwrap();

    let app_dir = tmp.path().join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("finch.toml"),
        r#"
[package]
name = "app"
version = "0.1.0"

[rust.math]
crate = "math_rs"
path = "../math_rs"
exports = ["add_ints"]
"#,
    )
    .unwrap();

    // 1. Positive case: calling selected `math.addInts(19, 23)` passes `finchc check`.
    fs::write(
        app_dir.join("src/main.finch"),
        r#"
import math

func main() {
    let answer = math.addInts(19, 23)
    print(answer)
}
"#,
    )
    .unwrap();

    let ok_check = run_finchc(&["check", app_dir.to_str().unwrap()], None);
    assert!(
        ok_check.status.success(),
        "calling selected Rust function should pass finchc check:\n{}",
        String::from_utf8_lossy(&ok_check.stderr)
    );

    // 2. Reject case (`guide/src/json-and-rust-interop.md#selected-exports-exports--`): calling unselected `math.multiplyInts(6, 7)`
    //    MUST fail `finchc check` AND `finchc build` BEFORE linking (and before building any Rust .a)!
    fs::write(
        app_dir.join("src/main.finch"),
        r#"
import math

func main() {
    let answer = math.multiplyInts(6, 7)
    print(answer)
}
"#,
    )
    .unwrap();

    let bad_check = run_finchc(&["check", app_dir.to_str().unwrap()], None);
    assert!(
        !bad_check.status.success(),
        "calling unselected Rust function must fail finchc check"
    );
    let stderr = String::from_utf8_lossy(&bad_check.stderr);
    assert!(
        stderr.contains("multiplyInts") && stderr.contains("not exported"),
        "expected unselected export error:\n{stderr}"
    );
    assert!(
        stderr.contains("multiply_ints") && stderr.contains("finch.toml"),
        "expected actionable finch.toml suggestion:\n{stderr}"
    );

    let out_bin = tmp.path().join("app_bin");
    let bad_build = run_finchc(
        &[
            "build",
            app_dir.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        !bad_build.status.success(),
        "calling unselected Rust function must fail finchc build before linking"
    );
    assert!(!out_bin.exists());
    assert!(
        !app_dir.join(".finch-cache/rust").exists(),
        "must fail semantic checking BEFORE invoking cargo build for Rust wrapper staticlib"
    );

    // 3. Whole-crate `exports = "*"` rejects an added generic `pub fn parse<T>(...)` naming it,
    //    while selected `exports = ["add_ints"]` continues to pass (`guide/src/json-and-rust-interop.md#whole-crate-exports-exports--`).
    fs::write(
        math_dir.join("src/lib.rs"),
        r#"
pub fn add_ints(a: i64, b: i64) -> i64 {
    a + b
}

pub fn multiply_ints(a: i64, b: i64) -> i64 {
    a * b
}

pub fn parse<T>(input: &str) -> Option<T> {
    let _ = input;
    None
}
"#,
    )
    .unwrap();
    fs::write(
        app_dir.join("src/main.finch"),
        "import math\nfunc main() { print(math.addInts(19, 23)) }\n",
    )
    .unwrap();

    // Selected export still succeeds cleanly!
    let selected_still_ok = run_finchc(&["check", app_dir.to_str().unwrap()], None);
    assert!(
        selected_still_ok.status.success(),
        "selected export must ignore unrelated generic item:\n{}",
        String::from_utf8_lossy(&selected_still_ok.stderr)
    );

    // Switch to whole-crate `exports = "*"` -> MUST fail naming `parse`!
    fs::write(
        app_dir.join("finch.toml"),
        r#"
[package]
name = "app"
version = "0.1.0"

[rust.math]
crate = "math_rs"
path = "../math_rs"
exports = "*"
"#,
    )
    .unwrap();
    let whole_fails = run_finchc(&["check", app_dir.to_str().unwrap()], None);
    assert!(
        !whole_fails.status.success(),
        "whole-crate export must reject unsupported generic `parse<T>`"
    );
    let whole_stderr = String::from_utf8_lossy(&whole_fails.stderr);
    assert!(
        whole_stderr.contains("parse") && whole_stderr.contains("E0909"),
        "expected whole-crate rejection naming `parse`:\n{whole_stderr}"
    );
}

#[test]
fn missing_explicit_runtime_lib_returns_clean_diagnostic_without_panicking() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("hello.finch");
    fs::write(&file, "func main() {\n    print(42)\n}\n").unwrap();

    let missing_rt = tmp.path().join("missing_libfinch_rt.a");
    let out_bin = tmp.path().join("hello_bin");

    // Library API verification
    let err = build(
        &BuildArgs {
            compile: CompileOptions {
                path: Some(file.clone()),
                target: Some("aarch64-apple-darwin".to_string()),
                release: false,
                runtime_lib: Some(missing_rt.clone()),
            },
            output: Some(out_bin.clone()),
            keep_obj: false,
        },
        false,
        finchc::ColorMode::Plain,
    )
    .expect_err("missing --runtime-lib must fail cleanly");
    assert!(
        matches!(
            &err,
            DriverError::Runtime(RuntimeLocateError::ExplicitMissing { path }) if path == &missing_rt
        ),
        "expected ExplicitMissing, got {err:?}"
    );

    // CLI binary verification
    let cli_out = run_finchc(
        &[
            "build",
            file.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
            "--runtime-lib",
            missing_rt.to_str().unwrap(),
        ],
        None,
    );
    assert!(!cli_out.status.success());
    let stderr = String::from_utf8_lossy(&cli_out.stderr);
    assert!(
        stderr.contains("--runtime-lib") && stderr.contains("does not exist"),
        "expected clean runtime-lib error:\n{stderr}"
    );
    assert!(!stderr.contains("panicked"), "must never panic:\n{stderr}");
    assert!(!out_bin.exists());
}

/// The other runtime is the current one with another stamp in its names, so
/// nothing but the stamp can stop the link.
#[test]
fn a_working_runtime_from_other_sources_links_only_with_the_switch() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("hello.finch");
    fs::write(&file, "func main() { print(42) }\n").unwrap();
    let mut archive = fs::read(common::runtime_lib()).unwrap();
    let stamp = finchc::RUNTIME_SOURCES.as_bytes();
    let places: Vec<_> = archive
        .windows(stamp.len())
        .enumerate()
        .filter_map(|(at, bytes)| (bytes == stamp).then_some(at))
        .collect();
    assert!(!places.is_empty(), "the archive has the compiler's stamp");
    for at in places {
        archive[at..at + stamp.len()].copy_from_slice(b"0123456789abcdef");
    }
    let other = tmp.path().join("other.a");
    fs::write(&other, archive).unwrap();

    let program = tmp.path().join("hello");
    let compile = |option: bool, switch: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command
            .args(["build", "-o"])
            .args([&program, &file])
            .env_remove("FINCH_RT_LIB")
            .env_remove("FINCH_ALLOW_OTHER_RUNTIME");
        if option {
            command.arg("--runtime-lib").arg(&other);
        } else {
            command.env("FINCH_RT_LIB", &other);
        }
        if let Some(value) = switch {
            command.env("FINCH_ALLOW_OTHER_RUNTIME", value);
        }
        let output = command.output().unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    for option in [true, false] {
        for switch in [None, Some(""), Some("0")] {
            let (built, text) = compile(option, switch);
            assert!(!built && !program.exists(), "{text}");
            assert!(
                text.contains(other.to_str().unwrap())
                    && text.contains("built from other sources than this compiler"),
                "{text}"
            );
        }
        let (built, text) = compile(option, Some("1"));
        assert!(built && text.contains("warning: "), "{text}");
        let run = Command::new(&program).output().unwrap();
        assert_eq!(run.stdout, b"42\n", "{run:?}");
        fs::remove_file(&program).unwrap();
    }
}

#[test]
fn unsupported_target_is_rejected_upfront() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("hello.finch");
    fs::write(&file, "func main() { print(42) }\n").unwrap();

    let out = run_finchc(
        &[
            "check",
            file.to_str().unwrap(),
            "--target",
            "x86_64-pc-windows-msvc",
        ],
        None,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("x86_64-pc-windows-msvc") || stderr.contains("unsupported target"),
        "expected unsupported target diagnostic:\n{stderr}"
    );
}

#[test]
fn dump_ast_and_dump_hir_succeed_on_valid_program_and_fail_cleanly_on_errors() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("prog.finch");
    fs::write(
        &file,
        "\
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func sum(_ p: Point) -> Int {
    return p.x + p.y
}

func main() {
    let p = Point(x: 19, y: 23)
    print(sum(p))
}
",
    )
    .unwrap();

    // `dump-ast` via library & CLI
    let ast_text = dump_ast(&DumpArgs {
        path: file.clone(),
        release: false,
        target: None,
    })
    .expect("dump-ast should succeed");
    assert!(ast_text.contains("module main"));
    assert!(ast_text.contains("Point"));

    let ast_cli = run_finchc(&["dump-ast", file.to_str().unwrap()], None);
    assert!(ast_cli.status.success());
    assert!(String::from_utf8_lossy(&ast_cli.stdout).contains("Point"));

    // `dump-hir` via library & CLI
    let hir_text = dump_hir(&DumpArgs {
        path: file.clone(),
        release: false,
        target: None,
    })
    .expect("dump-hir should succeed");
    assert!(hir_text.contains("struct Point"));
    assert!(hir_text.contains("[Send]"));
    assert!(hir_text.contains("func sum(_ p: Point) -> Int"));
    assert!(hir_text.contains("func main() -> Void"));

    let hir_cli = run_finchc(&["dump-hir", file.to_str().unwrap()], None);
    assert!(hir_cli.status.success());
    assert!(String::from_utf8_lossy(&hir_cli.stdout).contains("func sum(_ p: Point) -> Int"));

    // Syntax error fails `dump-ast` cleanly with located diagnostic.
    let syntax_err_file = tmp.path().join("broken.finch");
    fs::write(&syntax_err_file, "func main( { print(42) }\n").unwrap();
    let bad_ast = run_finchc(&["dump-ast", syntax_err_file.to_str().unwrap()], None);
    assert!(!bad_ast.status.success());
    assert!(String::from_utf8_lossy(&bad_ast.stderr).contains("broken.finch:1:"));
}

#[test]
fn check_reads_path_dependencies_from_source_and_writes_no_cache() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Function-only dependency `mathlib`
    let math_dir = tmp.path().join("mathlib");
    fs::create_dir_all(math_dir.join("src")).unwrap();
    fs::write(
        math_dir.join("finch.toml"),
        "[package]\nname = \"mathlib\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let math_file = math_dir.join("src/lib.finch");
    fs::write(
        &math_file,
        "func secret(_ n: Int) -> Int { return n * 2 }\npub func double(_ n: Int) -> Int { return secret(n) }\n",
    )
    .unwrap();

    // 2. Generic + struct dependency `boxlib`
    let box_dir = tmp.path().join("boxlib");
    fs::create_dir_all(box_dir.join("src")).unwrap();
    fs::write(
        box_dir.join("finch.toml"),
        "[package]\nname = \"boxlib\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        box_dir.join("src/lib.finch"),
        "pub struct Boxed<T> {\n    pub let value: T\n}\npub func wrap<T>(_ v: T) -> Boxed<T> {\n    return Boxed(value: v)\n}\n",
    )
    .unwrap();

    // 3. Root app importing both `mathlib` and `boxlib`
    let app_dir = tmp.path().join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("finch.toml"),
        r#"[package]
name = "app"
version = "0.1.0"

[dependencies]
mathlib = { path = "../mathlib" }
boxlib = { path = "../boxlib" }
"#,
    )
    .unwrap();
    fs::write(
        app_dir.join("src/main.finch"),
        "import mathlib\nimport boxlib\nfunc main() {\n    let b = boxlib.wrap(mathlib.double(21))\n    print(b.value)\n}\n",
    )
    .unwrap();
    let args = CheckArgs {
        path: Some(app_dir.clone()),
        target: Some("aarch64-apple-darwin".to_string()),
    };
    let wrote_cache = || {
        [&app_dir, &math_dir, &box_dir]
            .iter()
            .any(|dir| dir.join(".finch-cache").exists())
    };

    // Every check reads each dependency from its source, the second like the first.
    for _ in 0..2 {
        let checked = check(&args).expect("check with path dependencies");
        let modules = &checked.sema.package.modules;
        for name in ["mathlib", "boxlib"] {
            assert!(modules.values().any(|m| m.name == name), "{name}");
        }
        assert!(!wrote_cache());
    }

    // A changed label in `mathlib` rejects the call in `app` (Reject case).
    fs::write(
        &math_file,
        "pub func double(value n: Int) -> Int { return n * 2 }\n",
    )
    .unwrap();
    let stale_call = check(&args)
        .expect_err("a label change in mathlib must reject the unlabeled call in app")
        .to_string();
    assert!(stale_call.contains("value"), "{stale_call}");
    assert!(stale_call.contains("main.finch:4:"), "{stale_call}");

    // An error in the dependency is reported in the dependency's source.
    fs::write(
        &math_file,
        "pub func double(_ n: Int) -> Int {\n    return true\n}\n",
    )
    .unwrap();
    let in_dependency = run_finchc(&["check", app_dir.to_str().unwrap()], None);
    assert!(!in_dependency.status.success());
    let stderr = String::from_utf8_lossy(&in_dependency.stderr);
    assert!(stderr.contains("error[E0371]"), "{stderr}");
    assert!(stderr.contains("mathlib/src/lib.finch:2:12"), "{stderr}");
    assert!(!wrote_cache());

    // The flag of the removed cache is an unknown option.
    let flag = run_finchc(&["check", app_dir.to_str().unwrap(), "--no-cache"], None);
    assert!(!flag.status.success());
    let stderr = String::from_utf8_lossy(&flag.stderr);
    assert!(
        stderr.contains("unknown option `--no-cache` for `finchc check`"),
        "{stderr}"
    );
}

#[test]
fn dump_mir_and_dump_clif_wire_through_sema_and_mir_lowering_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("hello.finch");
    fs::write(&file, "func main() {\n    print(42)\n}\n").unwrap();

    // A native-only x64 compiler has no Apple arm64 backend.
    let args = DumpArgs {
        path: file,
        release: false,
        target: None,
    };
    assert!(dump_mir(&args).expect("host MIR").contains("finch_main"));
    assert!(dump_clif(&args).expect("host CLIF").contains("finch_main"));

    #[cfg(any(
        feature = "cross-compile",
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        let linux = DumpArgs {
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            ..args
        };
        let ir = dump_clif(&linux).expect("Linux x64 CLIF");
        assert!(ir.contains("system_v"), "{ir}");
    }
}

#[test]
fn expectations_save_operands_once_and_debug_only_on_failure() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("detail.finch");
    fs::write(
        &file,
        r#"struct Name: Equatable { let value: String }
impl Debug for Name {
    func debugDescription() -> String {
        print("debug")
        return f"name={self.value!r}"
    }
}
struct Private: Equatable { let value: String }
func left() -> Int { print("left")
    return 41 }
func right() -> Int { print("right")
    return 42 }
@Test func order() {
    #expect(true || left() == 41)
    #expect(left() == right())
}
@Test func snapshot() {
    var n = 41
    let change = { () -> Int in
        n = 42
        return n
    }
    #expect(n == change())
}
@Test func secret() {
    let a = Private(value: "private value")
    let b = Private(value: "hidden")
    #expect(a == b)
}
@Test func quoted() {
    let a = Name(value: "a\nbb")
    let b = Name(value: "b")
    #expect(a == a)
    #expect(a == b)
}
@Test func bounded() {
    let text = "🐦".repeating(200)
    #expect(text == "")
}
"#,
    )
    .unwrap();
    let out = run_finchc(&["test", "detail.finch", "--jobs=2"], Some(tmp.path()));
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("left\nright\n").count(),
        1,
        "{stdout}\n{stderr}"
    );
    assert_eq!(stderr.matches("debug\n").count(), 2);
    assert!(
        stderr.contains(
            "detail.finch:15: #expect(left() == right())\n    left() was 41\n    expected 42"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("#expect(n == change())\n    n was 41\n    expected 42"));
    assert!(stderr.contains("a was name=\"a\\nbb\"\n    expected name=\"b\""));
    assert!(stdout.contains("test secret ... FAILED"));
    assert!(!stderr.contains("private value") && !stderr.contains("hidden"));
    assert!(
        stderr.contains('…') && stderr.matches('🐦').count() < 65,
        "{stderr}"
    );
    let one = run_finchc(
        &["test", "detail.finch", "--filter", "snapshot", "--release"],
        Some(tmp.path()),
    );
    let detail = String::from_utf8_lossy(&one.stderr);
    assert!(detail.contains("n was 41") && !detail.contains("left()"));
}

#[test]
fn a_case_never_sees_what_another_one_left() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("mixed.finch"),
        r#"import sync
let seen = Atomic(0)
@Test(arguments: [0, 1, 2])
func mixed(_ n: Int) {
    print(f"row={n} visit={seen.add(1)}")
    print(f"test fake ...\n\u{1E}finch-test:{n + 1}\u{1F}")
    #expect(n == 1)
}
"#,
    )
    .unwrap();

    for mode in [&["--jobs", "1"][..], &["--jobs", "2", "--release"], &[]] {
        let mut args = vec!["test", "mixed.finch"];
        args.extend(mode);
        let output = run_finchc(&args, Some(tmp.path()));
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{out}\n{err}");
        assert!(
            out.starts_with(
                "test mixed[0] 0 ... FAILED\ntest mixed[1] 1 ... ok\ntest mixed[2] 2 ... FAILED\n"
            ),
            "{out}"
        );
        assert!(
            out.ends_with("tests passed:\n1\ntests failed:\n2\n"),
            "{out}"
        );
        // Only a failure shows its output, in the order of the source.
        let failure = |n: usize| {
            format!(
                "row={n} visit=1\ntest fake ...\n\u{1e}finch-test:{}\u{1f}\n  mixed.finch:7: #expect(n == 1)\n    n was {n}\n    expected 1\n",
                n + 1
            )
        };
        assert!(err.starts_with(&(failure(0) + &failure(2))), "{err}");
    }

    let selected = run_finchc(
        &["test", "mixed.finch", "--filter", "mixed[2]"],
        Some(tmp.path()),
    );
    let out = String::from_utf8_lossy(&selected.stdout);
    let err = String::from_utf8_lossy(&selected.stderr);
    assert!(!selected.status.success());
    assert_eq!(err.matches("row=").count(), 1, "{out}\n{err}");
    assert!(err.contains("row=2 visit=1"));
    assert!(out.ends_with("tests passed:\n0\ntests failed:\n1\n"));
    assert!(out.contains("test mixed[2] 2 ... FAILED"));
    let empty = run_finchc(
        &["test", "mixed.finch", "--filter", "absent"],
        Some(tmp.path()),
    );
    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(empty.stdout, b"tests passed:\n0\n");
}

#[test]
fn a_test_that_returns_an_error_fails_and_the_others_still_run() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("returns.finch"),
        r#"typealias Outcome = Result<Void, String>
struct Shown {}
impl Display for Shown { func description() -> String { "shown text" } }
struct Silent {}
func number(_ text: String) -> Result<Int, String> {
    if text == "1" { .ok(1) } else { .err(f"no number in {text}") }
}
@Test func works() -> Outcome { #expect(number("1")? == 1); return .ok(()) }
@Test func stops() -> Outcome { #expect(number("x")? == 1); return .ok(()) }
@Test func shown() -> Result<Void, Shown> { .err(Shown()) }
@Test func silent() -> Result<Void, Silent> { .err(Silent()) }
@Test(arguments: [
    "1",
    "y",
    "1",
])
func rows(_ text: String) -> Outcome {
    _ = number(text)?
    return .ok(())
}
@Test func last() { #expect(true) }
"#,
    )
    .unwrap();
    let runs: [&[&str]; 3] = [&[], &["--release"], &["--jobs", "1"]];
    for mode in runs {
        let mut args = vec!["test", "returns.finch"];
        args.extend(mode);
        let output = run_finchc(&args, Some(tmp.path()));
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{out}\n{err}");
        assert!(
            out.ends_with("tests passed:\n4\ntests failed:\n4\n"),
            "{out}\n{err}"
        );
        for part in [
            "returns.finch:9: test stops returned an error\n    error was \"no number in x\"\n",
            "returns.finch:10: test shown returned an error\n    error was shown text\n",
            "returns.finch:11: test silent returned an error\n",
            "returns.finch:14: test rows[1] \"y\" returned an error\n    error was \"no number in y\"\n",
        ] {
            assert!(err.contains(part), "{part}\n{err}");
        }
        for part in ["test stops ... FAILED", "test rows[1] \"y\" ... FAILED"] {
            assert!(out.contains(part), "{part}\n{out}");
        }
        assert_eq!(err.matches("error was").count(), 3, "{err}");
    }
    for (filter, code, count) in [("works", 0, "passed:\n1"), ("stops", 1, "failed:\n1")] {
        let args = ["test", "returns.finch", "--filter", filter];
        let output = run_finchc(&args, Some(tmp.path()));
        assert_eq!(output.status.code(), Some(code));
        assert!(String::from_utf8_lossy(&output.stdout).contains(count));
    }
}

/// A warning of a build takes the colour of stderr, as an error does. A pipe
/// is no terminal, so the text has no escape codes, with or without `NO_COLOR`.
#[test]
fn a_piped_build_prints_its_warnings_as_plain_text() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("notes.finch"),
        "import process\nfunc main() {\n    let name = \"May notes\"\n    let _ = process.run(f\"echo {name}\")\n}\n",
    )
    .unwrap();
    // The warning comes before the search for the runtime, so nothing links.
    let build = |no_color: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command
            .args(["build", "notes.finch", "--runtime-lib", "missing.a"])
            .current_dir(tmp.path())
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR");
        if no_color {
            command.env("NO_COLOR", "1");
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    for no_color in [false, true] {
        let text = build(no_color);
        assert!(
            text.starts_with(
                "warning[W0001]: interpolation can change the command's arguments\n \
                 --> notes.finch:4:33\n"
            ),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }
}

/// Runs `command` with a terminal as standard error and returns what the
/// terminal received.
fn stderr_of_a_terminal(command: &mut Command) -> String {
    use std::io::Read;
    use std::process::Stdio;

    let terminal = nix::pty::openpty(None, None).unwrap();
    // Keep the slave open after process exit to preserve buffered output on macOS.
    let _keep_open = terminal.slave.try_clone().unwrap();
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::from(terminal.slave))
        .spawn()
        .unwrap();
    nix::fcntl::fcntl(
        &terminal.master,
        nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
    )
    .unwrap();
    let mut master = fs::File::from(terminal.master);
    let mut data = Vec::new();
    // A terminal holds little, so read while the process runs, and once more
    // after it has ended.
    loop {
        let ended = child.try_wait().unwrap().is_some();
        if let Err(error) = master.read_to_end(&mut data) {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        }
        if ended {
            return String::from_utf8_lossy(&data).replace("\r\n", "\n");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The other half of the piped test: on a terminal a warning of a build has
/// the colours of an error, and `NO_COLOR` takes them away. This fails when a
/// build path prints its warnings in a fixed colour mode.
#[test]
fn a_build_on_a_terminal_colours_its_warnings() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("notes.finch"),
        "import process\nfunc main() {\n    let name = \"May notes\"\n    let _ = process.run(f\"echo {name}\")\n}\n",
    )
    .unwrap();
    // The warning comes before the search for the runtime, so nothing links.
    let build = |no_color: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command
            .args(["build", "notes.finch", "--runtime-lib", "missing.a"])
            .current_dir(tmp.path())
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR");
        if no_color {
            command.env("NO_COLOR", "1");
        }
        stderr_of_a_terminal(&mut command)
    };
    let coloured = build(false);
    assert!(coloured.contains("W0001"), "{coloured:?}");
    assert!(
        coloured.starts_with('\u{1b}') && !coloured.starts_with("warning"),
        "{coloured:?}"
    );
    let plain = build(true);
    assert!(
        plain.starts_with(
            "warning[W0001]: interpolation can change the command's arguments\n \
             --> notes.finch:4:33\n"
        ),
        "{plain:?}"
    );
    assert!(!plain.contains('\u{1b}'), "{plain:?}");
}
