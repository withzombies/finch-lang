#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn finch_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_finch"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn run_finch(cwd: &Path, args: &[&str]) -> Output {
    Command::new(finch_bin())
        .current_dir(cwd)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("spawn finch CLI")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dst dir");
    for entry in fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "target" || name_str == ".finch-cache" || name_str.starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).expect("copy file");
        }
    }
}

fn assert_ok(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed (status {:?})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn guide_library_binary_and_integration_test_run_as_one_package() {
    // The binary and test import a local package, so a standalone doctest
    // cannot catch disagreements between the two chapters.
    let tmp = TempDir::new().unwrap();
    let new = run_finch(tmp.path(), &["new", "--lib", "metrics"]);
    assert_ok(&new, "create the guide library");
    let app = tmp.path().join("metrics");
    fs::create_dir_all(app.join("tests")).unwrap();
    for (chapter, file) in [
        ("modules-and-workspaces", "src/lib.finch"),
        ("modules-and-workspaces", "src/main.finch"),
        ("testing-formatting-and-editors", "tests/metrics_api.finch"),
    ] {
        let path = repo_root().join(format!("guide/src/{chapter}.md"));
        let source = fs::read_to_string(&path).unwrap();
        let prefix = format!("// {file}\n");
        let block = finchc::extract_markdown_doctests(&path, &source)
            .into_iter()
            .find(|b| b.raw_source.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing {file} in {chapter}"));
        fs::write(app.join(file), format!("{}\n", block.raw_source)).unwrap();
    }
    let run = run_finch(&app, &["run"]);
    assert_ok(&run, "finch run");
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "latency = 0");
    let test = run_finch(&app, &["test", "--test", "metrics_api"]);
    assert_ok(&test, "finch test --test metrics_api");
    assert!(String::from_utf8_lossy(&test.stdout).contains("test clampsNegativeSamples ... ok"));
}

#[test]
fn package_target_names_work_in_the_manifest_and_command_line() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"plat\"\nversion = \"0.1.0\"\ntarget = \"linux-x64\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.finch"),
        "func main() {\n#if arch(x64)\nprint(42)\n#else\nwrongPlatform()\n#endif\n}",
    )
    .unwrap();
    assert_ok(&run_finch(root, &["check"]), "manifest target");
    for flag in ["linux-x64", "x86_64-unknown-linux-gnu"] {
        assert_ok(&run_finch(root, &["check", "--target", flag]), "CLI target");
    }
    let help = run_finch(root, &["build", "--help"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("linux-x64"));
}

#[test]
fn scaffold_new_bin_lib_and_init_work_end_to_end() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. `finch new --bin`
    let bin_dir = tmp.path().join("hello_app");
    let out = run_finch(tmp.path(), &["new", "hello_app", "--bin"]);
    assert_ok(&out, "finch new --bin");
    assert!(bin_dir.join("finch.toml").is_file());
    assert!(bin_dir.join("src/main.finch").is_file());

    let check_bin = run_finch(&bin_dir, &["check"]);
    assert_ok(&check_bin, "finch check on scaffolded bin");

    let test_bin = run_finch(&bin_dir, &["test"]);
    assert_ok(&test_bin, "finch test on scaffolded bin");
    let test_stdout = String::from_utf8_lossy(&test_bin.stdout);
    assert!(
        test_stdout.contains("test testAnswer ... ok"),
        "expected scaffolded @Test to run:\n{test_stdout}"
    );

    let run_out = run_finch(&bin_dir, &["run"]);
    assert_ok(&run_out, "finch run on scaffolded bin");
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(
        run_stdout.contains("Hello from hello_app! answer=42"),
        "unexpected run output: {run_stdout}"
    );

    // 2. `finch new --lib`
    let lib_dir = tmp.path().join("math_lib");
    let out = run_finch(tmp.path(), &["new", "math_lib", "--lib"]);
    assert_ok(&out, "finch new --lib");
    assert!(lib_dir.join("finch.toml").is_file());
    assert!(lib_dir.join("src/lib.finch").is_file());

    let test_lib = run_finch(&lib_dir, &["test"]);
    assert_ok(&test_lib, "finch test on scaffolded lib");
    assert!(String::from_utf8_lossy(&test_lib.stdout).contains("test testAdd ... ok"));

    // 3. `finch init` inside an existing directory
    let init_dir = tmp.path().join("existing_pkg");
    fs::create_dir_all(&init_dir).expect("mkdir");
    let out = run_finch(&init_dir, &["init", "--lib", "--name", "custom_lib"]);
    assert_ok(&out, "finch init --lib");
    let toml_text = fs::read_to_string(init_dir.join("finch.toml")).expect("read finch.toml");
    assert!(toml_text.contains("name = \"custom_lib\""));
    assert!(init_dir.join("src/lib.finch").is_file());
}

#[test]
fn workspace_demo_tree_check_test_build_fresh_run_and_standalone_exec() {
    let tmp = TempDir::new().expect("tempdir");
    let ws_dir = tmp.path().join("workspace_demo");
    copy_dir_recursive(&repo_root().join("examples/workspace_demo"), &ws_dir);

    // 1. `finch tree -p pulse_hub` shows diamond `(*)` on `finch_metrics`
    let tree_out = run_finch(&ws_dir, &["tree", "-p", "pulse_hub"]);
    assert_ok(&tree_out, "finch tree -p pulse_hub");
    let tree_stdout = String::from_utf8_lossy(&tree_out.stdout);
    assert!(
        tree_stdout.contains("pulse_hub v0.1.0"),
        "tree missing root:\n{tree_stdout}"
    );
    assert!(
        tree_stdout.contains("finch_wire v0.1.0"),
        "tree missing finch_wire:\n{tree_stdout}"
    );
    assert!(
        tree_stdout.contains("finch_metrics v0.1.0") && tree_stdout.contains("(*)"),
        "tree missing diamond (*) dedup marker:\n{tree_stdout}"
    );

    // 2. `finch check --workspace`
    let check_out = run_finch(&ws_dir, &["check", "--workspace"]);
    assert_ok(&check_out, "finch check --workspace");

    // 3. `finch test --workspace` — verify isolated per-package @Test execution + integration tests!
    let test_ws = run_finch(&ws_dir, &["test", "--workspace"]);
    assert_ok(&test_ws, "finch test --workspace");
    let test_ws_stdout = String::from_utf8_lossy(&test_ws.stdout);

    // Upstream `testHistogramBuckets` must execute ONCE (only in `finch_metrics`), NOT in `finch_wire` or `pulse_hub`!
    let hist_matches = test_ws_stdout
        .matches("test testHistogramBuckets ... ok")
        .count();
    assert_eq!(
        hist_matches, 1,
        "upstream @Test leaked into downstream package runs!\n{test_ws_stdout}"
    );
    // Submodule unit test, integration test, wire test, and pulse_hub test all ran once each:
    assert_eq!(
        test_ws_stdout
            .matches("test testRollingSummaryBasic ... ok")
            .count(),
        1,
        "{test_ws_stdout}"
    );
    assert_eq!(
        test_ws_stdout
            .matches("test testPublicMetricsIntegration ... ok")
            .count(),
        1,
        "{test_ws_stdout}"
    );
    assert_eq!(
        test_ws_stdout
            .matches("test testWireFrameRoundTrip ... ok")
            .count(),
        1,
        "{test_ws_stdout}"
    );
    assert_eq!(
        test_ws_stdout
            .matches("test testPulseHubConcurrentAggregation ... ok")
            .count(),
        1,
        "{test_ws_stdout}"
    );

    // 4. `finch test -p finch_metrics Histogram` — substring filter runs only matching test!
    let filtered = run_finch(&ws_dir, &["test", "-p", "finch_metrics", "Histogram"]);
    assert_ok(&filtered, "finch test filtered");
    let filtered_stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(filtered_stdout.contains("test testHistogramBuckets ... ok"));
    assert!(!filtered_stdout.contains("testTagSetDeduplication"));
    assert!(!filtered_stdout.contains("testPublicMetricsIntegration"));

    // 5. `finch build --workspace --bins` — builds shared `.a` + `.meta` archives & standalone executables!
    let build1 = run_finch(&ws_dir, &["build", "--workspace", "--bins"]);
    assert_ok(&build1, "finch build --workspace --bins");

    let deps_dir = ws_dir.join("target/debug/deps");
    assert!(
        deps_dir.join("libfinch_metrics.a").is_file(),
        "missing libfinch_metrics.a"
    );
    assert!(
        deps_dir.join("finch_metrics.meta").is_file(),
        "missing finch_metrics.meta"
    );
    assert!(
        deps_dir.join("libfinch_wire.a").is_file(),
        "missing libfinch_wire.a"
    );
    assert!(
        deps_dir.join("finch_wire.meta").is_file(),
        "missing finch_wire.meta"
    );
    assert!(
        deps_dir.join("libpulse_hub.a").is_file(),
        "missing libpulse_hub.a"
    );
    assert!(
        deps_dir.join("pulse_hub.meta").is_file(),
        "missing pulse_hub.meta"
    );

    let hub_bin = ws_dir.join("target/debug/pulse_hub");
    let probe_bin = ws_dir.join("target/debug/pulse_probe");
    assert!(hub_bin.is_file(), "missing pulse_hub binary");
    assert!(probe_bin.is_file(), "missing pulse_probe binary");

    // Verify standalone execution from `/tmp` with `env_clear()`!
    let hub_exec = Command::new(&hub_bin)
        .current_dir("/tmp")
        .env_clear()
        .output()
        .expect("run standalone pulse_hub");
    assert_ok(&hub_exec, "standalone pulse_hub from /tmp");
    let hub_stdout = String::from_utf8_lossy(&hub_exec.stdout);
    assert!(
        hub_stdout.contains("pulse_hub: ticks=5 weighted=34"),
        "unexpected pulse_hub output:\n{hub_stdout}"
    );
    assert!(
        hub_stdout.contains("\"service\":\"pulse-hub\"")
            && hub_stdout.contains("\"totalMillis\":70"),
        "unexpected pulse_hub JSON:\n{hub_stdout}"
    );

    let probe_exec = Command::new(&probe_bin)
        .current_dir("/tmp")
        .env_clear()
        .output()
        .expect("run standalone pulse_probe");
    assert_ok(&probe_exec, "standalone pulse_probe from /tmp");
    let probe_stdout = String::from_utf8_lossy(&probe_exec.stdout);
    assert!(
        probe_stdout.contains("pulse_probe: total=42 avg=14 ticks=3"),
        "unexpected pulse_probe output:\n{probe_stdout}"
    );

    // 6. Incremental second `finch build --workspace -v` reports `Fresh`!
    let build2 = run_finch(&ws_dir, &["build", "--workspace", "-v"]);
    assert_ok(&build2, "incremental finch build -v");
    let build2_stderr = String::from_utf8_lossy(&build2.stderr);
    assert!(
        build2_stderr.contains("Fresh finch_metrics")
            && build2_stderr.contains("Fresh finch_wire")
            && build2_stderr.contains("Fresh pulse_hub"),
        "expected incremental Fresh lines:\n{build2_stderr}"
    );
    assert!(
        !build2_stderr.contains("Compiling"),
        "incremental build should not recompile anything:\n{build2_stderr}"
    );

    // 7. `finch run -p pulse_hub --bin pulse_hub` and ancestor cwd discovery from inside a member!
    let run_hub = run_finch(&ws_dir, &["run", "-p", "pulse_hub", "--bin", "pulse_hub"]);
    assert_ok(&run_hub, "finch run -p pulse_hub --bin pulse_hub");
    assert!(String::from_utf8_lossy(&run_hub.stdout).contains("pulse_hub: ticks=5 weighted=34"));

    let nested_dir = ws_dir.join("apps/pulse_hub/src");
    let run_probe = run_finch(&nested_dir, &["run", "--bin", "pulse_probe"]);
    assert_ok(&run_probe, "finch run --bin pulse_probe from nested subdir");
    assert!(
        String::from_utf8_lossy(&run_probe.stdout).contains("pulse_probe: total=42 avg=14 ticks=3")
    );

    // 8. `finch clean` removes `target/` and `.finch-cache/`
    let clean_out = run_finch(&ws_dir, &["clean"]);
    assert_ok(&clean_out, "finch clean");
    assert!(!ws_dir.join("target").exists());
    assert!(!ws_dir.join(".finch-cache").exists());
}

/// The integration test runs the server and two clients in one process. The
/// two executables must also build and stay free of lint warnings.
#[test]
fn websocket_chat_server_and_clients_talk_to_each_other() {
    let tmp = TempDir::new().unwrap();
    let app = tmp.path().join("websocket_chat");
    copy_dir_recursive(&repo_root().join("examples/websocket_chat"), &app);
    assert_ok(&run_finch(&app, &["fmt", "--check"]), "format the chat");
    assert_ok(
        &run_finch(&app, &["lint", "--deny-warnings"]),
        "lint the chat",
    );
    let tests = run_finch(&app, &["test"]);
    assert_ok(&tests, "test the chat");
    assert!(
        String::from_utf8_lossy(&tests.stdout)
            .contains("everyMemberHearsTheRoomUntilTheServerStops ... ok")
    );
    assert_ok(&run_finch(&app, &["build"]), "build the chat");
    for name in ["chat_server", "chat_client"] {
        let help = Command::new(app.join("target/debug").join(name))
            .arg("--help")
            .output()
            .unwrap();
        assert_ok(&help, name);
    }
}

#[test]
fn rejects_cross_package_private_access_registry_deps_and_cycles() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Cross-package private visibility reject test
    let priv_ws = tmp.path().join("priv_ws");
    copy_dir_recursive(&repo_root().join("examples/workspace_demo"), &priv_ws);
    let bad_app = priv_ws.join("apps/pulse_hub/src/main.finch");
    fs::write(
        &bad_app,
        "import finch_metrics\n\nfunc main() {\n    print(finch_metrics.clampNonNegative(-5))\n}\n",
    )
    .expect("write bad main");

    let priv_check = run_finch(&priv_ws, &["check", "-p", "pulse_hub"]);
    assert!(
        !priv_check.status.success(),
        "expected cross-package private access to fail `finch check`"
    );
    let priv_err = String::from_utf8_lossy(&priv_check.stderr);
    assert!(
        priv_err.contains("private") || priv_err.contains("clampNonNegative"),
        "expected visibility diagnostic, got:\n{priv_err}"
    );

    // 2. Deferred third-party registry dependency diagnostic (`http = "0.2"`)
    let reg_dir = tmp.path().join("reg_pkg");
    fs::create_dir_all(reg_dir.join("src")).expect("mkdir");
    fs::write(
        reg_dir.join("finch.toml"),
        "[package]\nname = \"reg_pkg\"\nversion = \"0.1.0\"\n\n[dependencies]\nhttp = \"0.2\"\n",
    )
    .expect("write manifest");
    fs::write(reg_dir.join("src/main.finch"), "func main() {}\n").expect("write main");

    let reg_out = run_finch(&reg_dir, &["check"]);
    assert!(
        !reg_out.status.success(),
        "expected registry dependency to be rejected"
    );
    let reg_err = String::from_utf8_lossy(&reg_out.stderr);
    assert!(
        reg_err.contains("registry")
            && reg_err.contains("path =")
            && reg_err.contains("workspace = true"),
        "expected helpful registry deferred message, got:\n{reg_err}"
    );

    // 3. Cyclic dependency detection (`pkg_a -> pkg_b -> pkg_a`)
    let pkg_a = tmp.path().join("pkg_a");
    let pkg_b = tmp.path().join("pkg_b");
    fs::create_dir_all(pkg_a.join("src")).expect("mkdir a");
    fs::create_dir_all(pkg_b.join("src")).expect("mkdir b");
    fs::write(
        pkg_a.join("finch.toml"),
        "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_b = { path = \"../pkg_b\" }\n",
    )
    .expect("write a toml");
    fs::write(
        pkg_a.join("src/lib.finch"),
        "pub func a() -> Int { return 1 }\n",
    )
    .expect("a lib");
    fs::write(
        pkg_b.join("finch.toml"),
        "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_a = { path = \"../pkg_a\" }\n",
    )
    .expect("write b toml");
    fs::write(
        pkg_b.join("src/lib.finch"),
        "pub func b() -> Int { return 2 }\n",
    )
    .expect("b lib");

    let cyc_out = run_finch(&pkg_a, &["check"]);
    assert!(!cyc_out.status.success(), "expected cyclic dep failure");
    let cyc_err = String::from_utf8_lossy(&cyc_out.stderr);
    assert!(
        cyc_err.contains("cyclic"),
        "expected cyclic dependency diagnostic, got:\n{cyc_err}"
    );
}

#[test]
fn fmt_check_diff_fix_and_workspace_demo_clean() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Messy `.finch` file fails `finch fmt --check` with diff, gets fixed by `finch fmt`, then passes!
    let pkg_dir = tmp.path().join("messy_pkg");
    fs::create_dir_all(pkg_dir.join("src")).expect("mkdir");
    fs::write(
        pkg_dir.join("finch.toml"),
        "[package]\nname = \"messy_pkg\"\nversion = \"0.1.0\"\n",
    )
    .expect("write toml");
    fs::write(
        pkg_dir.join("src/main.finch"),
        "func   add(  _  a:Int, _ b:Int)->Int{\nlet   sum=a+b\nreturn   sum\n}\nfunc main(){\nprint(add(20,22))\n}\n",
    )
    .expect("write messy main");

    let check_before = run_finch(&pkg_dir, &["fmt", "--check"]);
    assert!(
        !check_before.status.success(),
        "expected `finch fmt --check` to exit non-zero on messy source"
    );
    let diff_stdout = String::from_utf8_lossy(&check_before.stdout);
    assert!(
        diff_stdout.contains("Diff in ") || diff_stdout.contains("@@"),
        "expected unified diff output on `finch fmt --check`, got:\n{diff_stdout}"
    );

    let fix = run_finch(&pkg_dir, &["fmt"]);
    assert_ok(&fix, "finch fmt in-place fix");

    let check_after = run_finch(&pkg_dir, &["fmt", "--check"]);
    assert_ok(&check_after, "finch fmt --check after formatting");

    // 2. `examples/workspace_demo` must be 100% `finch fmt --check` clean!
    let ws_demo = repo_root().join("examples/workspace_demo");
    let demo_fmt = run_finch(&ws_demo, &["fmt", "--check", "--workspace"]);
    assert_ok(&demo_fmt, "finch fmt --check on examples/workspace_demo");
}

#[test]
fn dev_dependencies_are_linked_for_tests_only() {
    let tmp = TempDir::new().expect("tempdir");

    // Local test helper library
    let helper = tmp.path().join("test_kit");
    fs::create_dir_all(helper.join("src")).expect("mkdir helper");
    fs::write(
        helper.join("finch.toml"),
        "[package]\nname = \"test_kit\"\nversion = \"0.1.0\"\n[dev-dependencies]\nprivate_kit = { path = \"../missing\" }\n",
    )
    .expect("helper toml");
    fs::write(
        helper.join("src/lib.finch"),
        "@Test import private_kit\npub func expectedAnswer() -> Int {\n    return 42\n}\n\n@Test\nfunc testHelperPrivate() {\n    #expect(expectedAnswer() == private_kit.answer())\n}\n",
    )
    .expect("helper lib");

    // Missing test dependencies of the selected package matter only for testing.
    assert_ok(
        &run_finch(&helper, &["check"]),
        "check with unavailable dev-dependency",
    );
    let unavailable = run_finch(&helper, &["test"]);
    assert!(!unavailable.status.success());
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains("missing"));

    // Consumer uses the helper from inline tests and an integration suite.
    let app = tmp.path().join("core_calc");
    fs::create_dir_all(app.join("src")).expect("mkdir src");
    fs::create_dir_all(app.join("tests")).expect("mkdir tests");
    fs::write(
        app.join("finch.toml"),
        "[package]\nname = \"core_calc\"\nversion = \"0.1.0\"\n\n[dev-dependencies]\ntest_kit = { path = \"../test_kit\" }\n",
    )
    .expect("app toml");
    fs::write(
        app.join("src/lib.finch"),
        "@Test import test_kit\npub func compute() -> Int {\n    return 40 + 2\n}\n",
    )
    .expect("app lib");
    fs::write(
        app.join("src/checks.finch"),
        "@Test func inlineCheck() { #expect(compute() == test_kit.expectedAnswer()) }\n@Test func secondCheck() { #expect(test_kit.expectedAnswer() == 42) }",
    )
    .expect("inline tests");
    fs::write(
        app.join("tests/api.finch"),
        "import core_calc\nimport test_kit\n\n@Test\nfunc testComputeMatchesHelper() {\n    #expect(core_calc.compute() == test_kit.expectedAnswer())\n}\n",
    )
    .expect("app test");

    // `finch check` succeeds without dev-dep
    let check_out = run_finch(&app, &["check"]);
    assert_ok(&check_out, "finch check with dev-dep");

    // `finch tree` displays `[dev-dependencies]`
    let tree_out = run_finch(&app, &["tree"]);
    assert_ok(&tree_out, "finch tree with dev-dep");
    let tree_stdout = String::from_utf8_lossy(&tree_out.stdout);
    assert!(
        tree_stdout.contains("[dev-dependencies]") && tree_stdout.contains("test_kit v0.1.0"),
        "expected [dev-dependencies] in tree:\n{tree_stdout}"
    );

    // `finch test` links `test_kit` for `tests/api.finch` and does NOT run `testHelperPrivate`!
    let test_out = run_finch(&app, &["test"]);
    assert_ok(&test_out, "finch test with dev-dep");
    let test_stdout = String::from_utf8_lossy(&test_out.stdout);
    assert!(
        test_stdout.contains("test testComputeMatchesHelper ... ok"),
        "expected integration test using dev-dep:\n{test_stdout}"
    );
    assert!(
        !test_stdout.contains("testHelperPrivate"),
        "dev-dep @Test must not leak into consumer test run:\n{test_stdout}"
    );
    assert!(
        test_stdout.contains("test inlineCheck ... ok"),
        "{test_stdout}"
    );
    let filtered = run_finch(&app, &["test", "inlineCheck"]);
    assert_ok(&filtered, "filter retains imports in other files");
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(
        stdout.contains("test inlineCheck ... ok") && !stdout.contains("secondCheck"),
        "{stdout}"
    );
    fs::write(
        app.join("src/helper.finch"),
        "func helper() -> Int { test_kit.expectedAnswer() }",
    )
    .expect("ordinary helper");
    for command in ["check", "test"] {
        let denied = run_finch(&app, &[command]);
        let stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && stderr.contains("E0214"),
            "{stderr}"
        );
        assert!(
            stderr.contains("helper.finch") && stderr.contains("@Test import test_kit"),
            "{stderr}"
        );
    }
}

#[test]
fn duration_round_trip_and_ordinary_consumer_in_both_profiles() {
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path();
    fs::create_dir_all(dir.join("src")).expect("mkdir");
    fs::write(
        dir.join("finch.toml"),
        "[package]\nname = \"clock_demo\"\nversion = \"0.1.0\"\n",
    )
    .expect("toml");
    fs::write(
        dir.join("src/main.finch"),
        "import time\nfunc main() { print(Duration.seconds(2).asMilliseconds()) }",
    )
    .expect("main");
    for release in [false, true] {
        let args: &[&str] = if release {
            &["run", "--release"]
        } else {
            &["run"]
        };
        let out = run_finch(dir, args);
        assert_ok(&out, "time consumer");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2000");
    }
    fs::write(
        dir.join("src/main.finch"),
        r#"@Test import json
@Test import time

@Test
func durationRoundTrip() {
    let original = Duration.milliseconds(4500)
    let text = json.encode(original).ok() ?? ""
    #expect(text == "{\"millis\":4500}")
    let decoded: Result<Duration, JsonError> = json.decode(text)
    #expect(decoded.ok() == .some(original))
}
"#,
    )
    .expect("duration test");
    for release in [false, true] {
        let args: &[&str] = if release {
            &["test", "--release"]
        } else {
            &["test"]
        };
        let out = run_finch(dir, args);
        assert_ok(&out, "duration JSON round trip");
        assert!(String::from_utf8_lossy(&out.stdout).contains("test durationRoundTrip ... ok"));
    }
}

#[test]
fn failing_test_exits_nonzero_unless_a_filter_leaves_it_out() {
    let tmp = TempDir::new().expect("tempdir");
    let pkg = tmp.path().join("failing_pkg");
    fs::create_dir_all(pkg.join("src")).expect("mkdir");
    fs::write(
        pkg.join("finch.toml"),
        "[package]\nname = \"failing_pkg\"\nversion = \"0.1.0\"\n",
    )
    .expect("toml");
    fs::write(
        pkg.join("src/lib.finch"),
        "@Test\nfunc testPasses() {\n    #expect(1 + 1 == 2)\n}\n\n@Test\nfunc testBoom() {\n    #expect(2 + 2 == 5)\n}\n",
    )
    .expect("lib");
    fs::write(
        pkg.join("src/last_tests.finch"),
        "/// Runs last in its file.\n@Test\nfunc testDocumented() {\n    #expect(true)\n}\n",
    )
    .expect("documented test");
    let chosen = run_finch(&pkg, &["test", "testPasses"]);
    assert_ok(&chosen, "a filter that leaves out a documented test");

    let out = run_finch(&pkg, &["test"]);
    assert!(
        !out.status.success(),
        "expected failing @Test to produce non-zero exit code"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("test testPasses ... ok"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("test testBoom ... FAILED"),
        "stdout:\n{stdout}"
    );
}

/// A filter selects what runs. The rest of the package must still compile.
#[test]
fn a_filtered_run_first_checks_every_test_of_the_package() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_sample_package(
        root,
        "lib.finch",
        "pub func two() -> Int { 2 }\n\n@Test\nfunc wanted() { #expect(two() == 2) }\n",
    );
    fs::create_dir_all(root.join("src/bin")).expect("bin");
    fs::create_dir_all(root.join("src/deep")).expect("deep");
    fs::create_dir_all(root.join("tests")).expect("tests");
    let main = "import sample\n\nfunc main() { print(sample.two()) }\n\n";
    let api = "import sample\n\n";
    let files = [
        ("src/more_tests.finch", ""),
        ("src/deep/deep.finch", ""),
        ("src/bin/tool.finch", main),
        ("tests/api.finch", api),
    ];
    let good = "@Test\nfunc other() { #expect(true) }\n";
    for (file, start) in files {
        fs::write(root.join(file), format!("{start}{good}")).expect("valid tests");
    }
    let out = run_finch(root, &["test", "wanted"]);
    assert_ok(&out, "every test compiles");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("test wanted ... ok"), "{stdout}");
    assert!(!stdout.contains("test other"), "{stdout}");
    assert_eq!(stdout.matches("running 0 tests").count(), 2, "{stdout}");

    let broken = "@Test\nfunc other() {\n    let n: Int = \"two\"\n    #expect(n == 2)\n}\n";
    for (file, start) in files {
        fs::write(root.join(file), format!("{start}{broken}")).expect("broken test");
        let line = start.lines().count() + 3;
        for args in [&["test", "wanted"][..], &["test"]] {
            let out = run_finch(root, args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{file} was not checked");
            assert!(stderr.contains(&format!("{file}:{line}:")), "{stderr}");
            assert!(out.stdout.is_empty(), "a test ran despite {file}");
        }
        fs::write(root.join(file), format!("{start}{good}")).expect("valid tests");
    }

    // The error may hide the only `@Test` of a program.
    fs::write(
        root.join("src/bin/tool.finch"),
        format!("{main}@Test func ("),
    )
    .expect("syntax");
    let out = run_finch(root, &["test", "wanted"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("src/bin/tool.finch:5:"), "{stderr}");
}

/// Runs `command` with a terminal as standard error and returns what the
/// terminal received.
#[cfg(unix)]
fn stderr_of_a_terminal(command: &mut Command) -> String {
    use std::io::Read;
    use std::process::Stdio;

    let terminal = nix::pty::openpty(None, None).expect("open a terminal");
    // Keep the slave open after process exit to preserve buffered output on macOS.
    let _keep_open = terminal.slave.try_clone().expect("second handle");
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::from(terminal.slave))
        .spawn()
        .expect("spawn finch CLI");
    nix::fcntl::fcntl(
        &terminal.master,
        nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
    )
    .expect("read without waiting");
    let mut master = fs::File::from(terminal.master);
    let mut data = Vec::new();
    // A terminal holds little, so read while the process runs, and once more
    // after it has ended.
    loop {
        let ended = child.try_wait().expect("child state").is_some();
        if let Err(error) = master.read_to_end(&mut data) {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        }
        if ended {
            return String::from_utf8_lossy(&data).replace("\r\n", "\n");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Decision 188 on the side of `finch`: the colour that `main` reads from
/// standard error reaches the warnings of a build through `BuildConfig`. On a
/// terminal they are coloured, with `NO_COLOR` and in a pipe they are plain.
#[cfg(unix)]
#[test]
fn a_build_on_a_terminal_colours_its_warnings() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_sample_package(
        root,
        "main.finch",
        "import process\nfunc main() {\n    let name = \"May notes\"\n    let _ = process.run(f\"echo {name}\")\n}\n",
    );
    // The warning comes before the search for the runtime, so nothing links.
    let build = || {
        let mut command = Command::new(finch_bin());
        command
            .args(["build", "--runtime-lib", "missing.a"])
            .current_dir(root)
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR");
        command
    };
    let plain_warning = "warning[W0001]: interpolation can change the command's arguments\n";

    let coloured = stderr_of_a_terminal(&mut build());
    assert!(coloured.contains("W0001"), "{coloured:?}");
    assert!(coloured.contains('\u{1b}'), "{coloured:?}");
    assert!(!coloured.contains(plain_warning), "{coloured:?}");

    let without = stderr_of_a_terminal(build().env("NO_COLOR", "1"));
    assert!(without.contains(plain_warning), "{without:?}");
    assert!(!without.contains('\u{1b}'), "{without:?}");

    let piped = build().output().expect("spawn finch CLI");
    let piped = String::from_utf8_lossy(&piped.stderr);
    assert!(piped.contains(plain_warning), "{piped}");
    assert!(!piped.contains('\u{1b}'), "{piped:?}");
}

/// The warnings of a finished suite are kept for the next run. That run shows
/// them in its own colour, whatever the run that compiled the suite printed to.
#[cfg(unix)]
#[test]
fn a_finished_test_suite_colours_its_warnings_for_each_run() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    // A suite without a test is checked and kept, and nothing links.
    write_sample_package(
        root,
        "main.finch",
        "import process\nfunc main() {\n    let name = \"May notes\"\n    let _ = process.run(f\"echo {name}\")\n}\n",
    );
    let test = || {
        let mut command = Command::new(finch_bin());
        command
            .args(["test", "--verbose"])
            .current_dir(root)
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR");
        command
    };
    let plain_warning = "warning[W0001]: interpolation can change the command's arguments\n";
    let piped = || {
        let output = test().output().expect("spawn finch CLI");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let compiled = piped();
    assert!(compiled.contains("   Compiling "), "{compiled}");
    assert!(compiled.contains(plain_warning), "{compiled}");

    let coloured = stderr_of_a_terminal(&mut test());
    assert!(coloured.contains("       Fresh "), "{coloured:?}");
    assert!(coloured.contains("W0001"), "{coloured:?}");
    assert!(coloured.contains('\u{1b}'), "{coloured:?}");
    assert!(!coloured.contains(plain_warning), "{coloured:?}");

    let again = piped();
    assert!(again.contains("       Fresh "), "{again}");
    assert!(again.contains(plain_warning), "{again}");
    assert!(!again.contains('\u{1b}'), "{again:?}");
}

fn write_sample_package(root: &Path, file: &str, contents: &str) {
    fs::create_dir(root.join("src")).expect("src");
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = 'sample'\nversion = '0.1.0'\n",
    )
    .expect("manifest");
    fs::write(root.join("src").join(file), contents).expect("source");
}

#[test]
fn interpret_accepts_the_current_package_and_forwards_only_program_arguments() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_sample_package(
        root,
        "main.finch",
        r#"
import process
func main() {
    let args = process.args()
    print(args.count)
    print(args[1])
}
@Test
func here() { #expect(1 + 1 == 2) }
"#,
    );
    let program = run_finch(root, &["interpret", "--compare", "--", "--stats"]);
    assert_ok(&program, "interpret from package root");
    assert_eq!(program.stdout, b"2\n--stats\n");
    assert!(program.stderr.is_empty(), "{program:?}");
    let tests = run_finch(root, &["interpret", "--test", "--filter=here"]);
    assert_ok(&tests, "interpret package tests");
    assert!(String::from_utf8_lossy(&tests.stdout).contains("test here ..."));
    assert!(!root.join("target/debug/sample").exists());
}

/// The interpreter resolves a package as `finch build` does. The loader of
/// `finchc` reads only `path` dependencies and refused this one.
#[test]
fn interpret_resolves_a_dependency_of_the_workspace() {
    let tmp = TempDir::new().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = tmp.path().join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("make parents");
        fs::write(path, text).expect("write file");
    };
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    write(
        "finch.toml",
        "[workspace]\nmembers = [\"app\", \"words\"]\n[workspace.dependencies]\nwords = { path = \"words\" }\n",
    );
    write("words/finch.toml", &package("words"));
    write(
        "words/src/lib.finch",
        "pub func word() -> String { \"tweet\" }\n",
    );
    write(
        "app/finch.toml",
        &format!(
            "{}[dependencies]\nwords = {{ workspace = true }}\n",
            package("app")
        ),
    );
    write(
        "app/src/main.finch",
        "import words\nfunc main() { print(words.word()) }\n@Test\nfunc says() { #expect(words.word() == \"tweet\") }\n",
    );
    let app = tmp.path().join("app");
    for args in [&["interpret"][..], &["interpret", "--compare"]] {
        let program = run_finch(&app, args);
        assert_ok(&program, "interpret with a workspace dependency");
        assert_eq!(program.stdout, b"tweet\n");
        assert!(program.stderr.is_empty(), "{program:?}");
    }
    // The manifest and its directory name the same package from elsewhere.
    for path in ["app", "app/finch.toml"] {
        let program = run_finch(tmp.path(), &["interpret", path]);
        assert_ok(&program, path);
        assert_eq!(program.stdout, b"tweet\n");
    }
    let tests = run_finch(&app, &["interpret", "--test"]);
    assert_ok(&tests, "interpret tests with a workspace dependency");
    assert!(String::from_utf8_lossy(&tests.stdout).contains("test says ..."));
    assert!(!tmp.path().join("target").exists());
}

/// A library has no `main` to run but its tests can be interpreted, and a
/// file or a directory without a manifest still goes to the plain loader.
#[test]
fn interpret_runs_the_tests_of_a_library_and_a_file_without_a_manifest() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_sample_package(
        root,
        "lib.finch",
        "pub func two() -> Int { 2 }\n@Test\nfunc counts() { #expect(two() == 2) }\n",
    );
    let tests = run_finch(root, &["interpret", "--test"]);
    assert_ok(&tests, "interpret the tests of a library");
    assert!(String::from_utf8_lossy(&tests.stdout).contains("test counts ..."));
    let program = run_finch(root, &["interpret"]);
    assert_eq!(program.status.code(), Some(1), "{program:?}");
    let stderr = String::from_utf8_lossy(&program.stderr);
    assert!(stderr.contains("error[E0379]"), "{stderr}");
    assert!(stderr.contains("src/lib.finch:1:1"), "{stderr}");

    let loose = root.join("loose");
    fs::create_dir(&loose).expect("directory");
    fs::write(loose.join("resume.finch"), "func main() { print(7) }\n").expect("source");
    for path in ["loose/resume.finch", "loose"] {
        let program = run_finch(root, &["interpret", path]);
        assert_ok(&program, path);
        assert_eq!(program.stdout, b"7\n");
    }
}

/// `finch interpret` has no `--bin` and no `-p`, so with several binaries it
/// names a path to pass. The tests of the library need no such choice.
#[test]
fn interpret_names_a_path_when_a_package_has_several_binaries() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_sample_package(
        root,
        "lib.finch",
        "pub func two() -> Int { 2 }\n@Test\nfunc counts() { #expect(two() == 2) }\n",
    );
    fs::create_dir(root.join("src/bin")).expect("bin");
    fs::write(root.join("src/bin/a.finch"), "func main() { print(1) }\n").expect("a");
    fs::write(root.join("src/bin/b.finch"), "func main() { print(2) }\n").expect("b");

    let program = run_finch(root, &["interpret"]);
    assert_eq!(program.status.code(), Some(1), "{program:?}");
    assert_eq!(
        String::from_utf8_lossy(&program.stderr),
        "error: multiple binary targets found (a, b); pass one, as in `finch interpret src/bin/a.finch` \
         (a file runs without the library and dependencies of its package)\n"
    );
    let one = run_finch(root, &["interpret", "src/bin/a.finch"]);
    assert_ok(&one, "interpret the file that the error names");
    assert_eq!(one.stdout, b"1\n");

    let tests = run_finch(root, &["interpret", "--test"]);
    assert_ok(
        &tests,
        "interpret the tests of a library beside two binaries",
    );
    assert!(String::from_utf8_lossy(&tests.stdout).contains("test counts ..."));

    // Without a library there is nothing to test but the binaries.
    fs::remove_file(root.join("src/lib.finch")).expect("remove the library");
    let tests = run_finch(root, &["interpret", "--test"]);
    assert_eq!(tests.status.code(), Some(1), "{tests:?}");
    let stderr = String::from_utf8_lossy(&tests.stderr);
    assert!(
        stderr.contains("`finch interpret src/bin/a.finch`"),
        "{stderr}"
    );
    assert!(!stderr.contains("--bin"), "{stderr}");
}

/// At the root of a workspace the path to pass is a package.
#[test]
fn interpret_names_a_package_when_a_workspace_has_several_programs() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::write(
        root.join("finch.toml"),
        "[workspace]\nmembers = [\"one\", \"two\"]\n",
    )
    .expect("workspace");
    for (name, number) in [("one", 1), ("two", 2)] {
        let member = root.join(name);
        fs::create_dir_all(member.join("src")).expect("member");
        fs::write(
            member.join("finch.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .expect("manifest");
        fs::write(
            member.join("src/main.finch"),
            format!("func main() {{ print({number}) }}\n"),
        )
        .expect("source");
    }
    let program = run_finch(root, &["interpret"]);
    assert_eq!(program.status.code(), Some(1), "{program:?}");
    assert_eq!(
        String::from_utf8_lossy(&program.stderr),
        "error: multiple binary targets found (one (one), two (two)); pass one, as in `finch interpret one`\n"
    );
    let one = run_finch(root, &["interpret", "one"]);
    assert_ok(&one, "interpret the package that the error names");
    assert_eq!(one.stdout, b"1\n");

    // A member with two binaries and no `src/main.finch` is not one of the
    // programs in the list, so the error does not name it.
    fs::write(
        root.join("finch.toml"),
        "[workspace]\nmembers = [\"zero\", \"one\", \"two\"]\n",
    )
    .expect("workspace");
    let zero = root.join("zero");
    fs::create_dir_all(zero.join("src/bin")).expect("member");
    fs::write(
        zero.join("finch.toml"),
        "[package]\nname = \"zero\"\nversion = \"0.1.0\"\n",
    )
    .expect("manifest");
    fs::write(zero.join("src/bin/a.finch"), "func main() { print(3) }\n").expect("a");
    fs::write(zero.join("src/bin/b.finch"), "func main() { print(4) }\n").expect("b");
    let program = run_finch(root, &["interpret"]);
    assert_eq!(program.status.code(), Some(1), "{program:?}");
    assert_eq!(
        String::from_utf8_lossy(&program.stderr),
        "error: multiple binary targets found (one (one), two (two)); pass one, as in `finch interpret one`\n"
    );
}

#[test]
fn checking_an_edit_preserves_metadata_for_the_built_archive() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let src = root.join("src/lib.finch");
    let meta = root.join("target/debug/deps/sample.meta");
    let original = "pub func value() -> Int { 42 }";
    write_sample_package(root, "lib.finch", original);
    assert_ok(&run_finch(root, &["build", "--lib"]), "build original");
    let built = fs::read(&meta).expect("built metadata");

    fs::write(&src, "pub func renamed() -> Int { 7 }").expect("edit");
    assert_ok(&run_finch(root, &["check"]), "check edit");
    let checked =
        fs::read(root.join("target/debug/deps/check/sample.meta")).expect("check metadata");
    let checked: finch_pkg::PackageMetaFile =
        serde_json::from_slice(&checked).expect("parse check metadata");
    assert!(
        checked
            .modules
            .iter()
            .flat_map(|module| &module.functions)
            .any(|function| function.name == "renamed")
    );
    fs::write(&src, original).expect("revert");
    let rebuild = run_finch(root, &["build", "--lib", "-v"]);
    assert_ok(&rebuild, "build after reverting edit");
    assert!(String::from_utf8_lossy(&rebuild.stderr).contains("Fresh sample"));
    assert!(
        fs::read(meta).expect("fresh metadata") == built,
        "finch check replaced the built archive's metadata"
    );
}

#[cfg(unix)]
/// The tool holds the standard library and the code generator. A new build of it
/// often has the same version, so the version alone must not keep old programs.
#[test]
fn a_new_build_of_the_tool_compiles_every_package_again() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let runtime = finchc::locate_runtime_lib(&finchc::RuntimeSearchConfig {
        allow_cargo_build: true,
        ..Default::default()
    })
    .expect("locate runtime");
    let tool = root.join("installed-finch");
    // Another test can start a process while a file is open for writing here,
    // and that process then holds it too. Linux runs no program that somebody
    // can write, so a separate process makes the copies.
    let install = |to: &Path| {
        let status = Command::new("cp").arg(finch_bin()).arg(to).status();
        assert!(status.expect("run cp").success());
    };
    install(&tool);
    write_sample_package(root, "main.finch", "func main() { print(42) }");
    let build = |expected: &str| {
        let out = Command::new(&tool)
            .current_dir(root)
            .args(["build", "-v", "--runtime-lib"])
            .arg(&runtime)
            .env("NO_COLOR", "1")
            .output()
            .expect("run the tool");
        assert_ok(&out, expected);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    };
    build("Compiling sample");
    build("Fresh sample");
    let replacement = root.join("next-finch");
    install(&replacement);
    fs::rename(replacement, &tool).expect("replace the tool");
    build("Compiling sample");
    build("Fresh sample");
}

#[test]
fn warm_build_revalidates_the_runtime_at_the_same_path() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let runtime = finchc::locate_runtime_lib(&finchc::RuntimeSearchConfig {
        allow_cargo_build: true,
        ..Default::default()
    })
    .expect("locate runtime");
    let archive = root.join("runtime.a");
    fs::copy(runtime, &archive).expect("install runtime");
    write_sample_package(root, "main.finch", "func main() { print(42) }");
    let args = ["build", "-v", "--runtime-lib", "runtime.a"];
    assert_ok(&run_finch(root, &args), "link with explicit runtime");
    let assert_fresh = || {
        let warm = run_finch(root, &args);
        assert_ok(&warm, "warm build");
        let stderr = String::from_utf8_lossy(&warm.stderr);
        assert!(stderr.contains("Fresh sample"), "{stderr}");
    };
    assert_fresh();

    // Unix runtime fingerprints include the file identity. Reinstall a
    // linkable archive with a new inode, keeping its path and size unchanged.
    let replacement = root.join("replacement.a");
    fs::copy(&archive, &replacement).expect("stage runtime");
    fs::rename(replacement, &archive).expect("replace runtime");
    let replaced = run_finch(root, &args);
    assert_ok(&replaced, "relink with replacement runtime");
    let stderr = String::from_utf8_lossy(&replaced.stderr);
    assert!(stderr.contains("Linking sample"), "{stderr}");
    assert!(!stderr.contains("Compiling sample"), "{stderr}");
    assert_fresh();
    let program = Command::new(root.join("target/debug/sample"))
        .current_dir(root)
        .output()
        .expect("run relinked program");
    assert_ok(&program, "relinked program");
    assert_eq!(program.stdout, b"42\n");

    // Validate the override before accepting a cache hit or compiling.
    fs::remove_file(&archive).expect("remove valid copy");
    fs::write(&archive, "invalid archive").expect("install malformed runtime");
    let invalid = run_finch(root, &args);
    assert!(!invalid.status.success(), "accepted malformed runtime");
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        stderr.contains("incompatible Finch runtime `runtime.a`"),
        "{stderr}"
    );
    assert!(!stderr.contains("Fresh sample"), "{stderr}");
    assert!(!stderr.contains("Compiling sample"), "{stderr}");
    assert!(!stderr.contains("Linking sample"), "{stderr}");
    fs::remove_file(&archive).expect("remove runtime");
    let missing = run_finch(root, &args);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("does not exist"));
}

#[test]
fn shared_finch_library_with_rust_bindgen_links_into_downstream_app() {
    let tmp = TempDir::new().expect("tempdir");

    // Cargo also tracks dependencies outside the selected crate's directory.
    let factor = tmp.path().join("factor");
    fs::create_dir_all(factor.join("src")).expect("mkdir factor");
    fs::write(
        factor.join("Cargo.toml"),
        "[package]\nname = \"factor\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .expect("factor manifest");
    let value = factor.join("src/lib.rs");
    fs::write(&value, "pub const EXTRA: i64 = 0;\n").expect("initial factor");

    let rust_dir = tmp.path().join("scale_rs");
    fs::create_dir_all(rust_dir.join("src")).expect("mkdir rust");
    fs::write(
        rust_dir.join("Cargo.toml"),
        "[package]\nname = \"scale_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nfactor = { path = \"../factor\" }\n\n[workspace]\n",
    )
    .expect("Cargo.toml");
    fs::write(
        rust_dir.join("src/lib.rs"),
        "pub fn scale_add(a: i64, b: i64) -> i64 { (a + b) * 2 }\n",
    )
    .expect("lib.rs");

    // Shared Finch library wrapping `scale_rs`
    let lib_dir = tmp.path().join("scaled_math");
    fs::create_dir_all(lib_dir.join("src")).expect("mkdir lib");
    fs::write(
        lib_dir.join("finch.toml"),
        "[package]\nname = \"scaled_math\"\nversion = \"0.1.0\"\n\n[rust.scale_ffi]\ncrate = \"scale_rs\"\npath = \"../scale_rs\"\nexports = [\"scale_add\"]\n",
    )
    .expect("lib toml");
    fs::write(
        lib_dir.join("src/lib.finch"),
        "import scale_ffi\n\npub func doubledSum(_ a: Int, _ b: Int) -> Int {\n    return scale_ffi.scaleAdd(a, b)\n}\n",
    )
    .expect("lib.finch");

    // Downstream Finch app depending on `scaled_math`
    let app_dir = tmp.path().join("scaled_app");
    fs::create_dir_all(app_dir.join("src")).expect("mkdir app");
    fs::write(
        app_dir.join("finch.toml"),
        "[package]\nname = \"scaled_app\"\nversion = \"0.1.0\"\n\n[dependencies]\nscaled_math = { path = \"../scaled_math\" }\n",
    )
    .expect("app toml");
    fs::write(
        app_dir.join("src/main.finch"),
        "import scaled_math\n\nfunc main() {\n    print(f\"scaled={scaled_math.doubledSum(10, 11)}\")\n}\n",
    )
    .expect("main.finch");

    // `finch tree` displays transitive `[rust: scale_rs ...]`
    let tree_out = run_finch(&app_dir, &["tree"]);
    assert_ok(&tree_out, "finch tree with rust dep");
    let tree_stdout = String::from_utf8_lossy(&tree_out.stdout);
    assert!(
        tree_stdout.contains("scale_ffi [rust: scale_rs"),
        "expected rust dep in tree:\n{tree_stdout}"
    );

    // `finch run` compiles `scaled_math` archive + `scale_rs` staticlib and executes cleanly!
    let run_out = run_finch(&app_dir, &["run"]);
    assert_ok(&run_out, "finch run with transitive rust dep");
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(
        run_stdout.contains("scaled=42"),
        "unexpected scaled_app output:\n{run_stdout}"
    );

    // The binding signature and all Finch sources stay identical.
    fs::write(
        rust_dir.join("src/lib.rs"),
        "pub fn scale_add(a: i64, b: i64) -> i64 { (a + b) * (3 + factor::EXTRA) }\n",
    )
    .expect("change Rust implementation");
    let changed = run_finch(&app_dir, &["run"]);
    assert_ok(&changed, "run after Rust body edit");
    assert_eq!(String::from_utf8_lossy(&changed.stdout).trim(), "scaled=63");
    fs::write(&value, "pub const EXTRA: i64 = 1;\n").expect("change indirect Rust input");
    let indirect = run_finch(&app_dir, &["run"]);
    assert_ok(&indirect, "run after transitive Rust dependency edit");
    assert_eq!(
        String::from_utf8_lossy(&indirect.stdout).trim(),
        "scaled=84"
    );
    let warm = run_finch(&app_dir, &["build", "-v"]);
    assert_ok(&warm, "warm build with Rust dependency");
    assert!(String::from_utf8_lossy(&warm.stderr).contains("Fresh scaled_app"));

    fs::remove_file(value).expect("delete transitive source");
    let invalid = run_finch(&app_dir, &["build"]);
    assert!(!invalid.status.success(), "used an outdated native library");
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("factor"));
}

#[test]
fn cli_help_version_and_archive_meta_verification() {
    let tmp = TempDir::new().expect("tempdir");

    let ver = run_finch(tmp.path(), &["--version"]);
    assert_ok(&ver, "finch --version");
    let banner = String::from_utf8_lossy(&ver.stdout).into_owned();
    assert!(banner.starts_with("finch ") && banner.lines().count() == 1);
    let ver = run_finch(tmp.path(), &["--version", "--verbose"]);
    let sources = format!("runtime sources: {}\n", finchc::RUNTIME_SOURCES);
    assert_eq!(String::from_utf8_lossy(&ver.stdout), banner + &sources);

    let help = run_finch(tmp.path(), &["help", "build"]);
    assert_ok(&help, "finch help build");
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: finch build"));

    // Verify `libfinch_metrics.a` is a valid `ar` archive and `finch_metrics.meta` parses cleanly
    let ws_dir = tmp.path().join("ws");
    copy_dir_recursive(&repo_root().join("examples/workspace_demo"), &ws_dir);
    let build = run_finch(&ws_dir, &["build", "-p", "finch_metrics", "--lib"]);
    assert_ok(&build, "finch build -p finch_metrics --lib");

    let archive = ws_dir.join("target/debug/deps/libfinch_metrics.a");
    let ar_out = Command::new("/usr/bin/ar")
        .arg("-t")
        .arg(&archive)
        .output()
        .expect("run ar -t");
    assert_ok(&ar_out, "ar -t libfinch_metrics.a");
    let ar_stdout = String::from_utf8_lossy(&ar_out.stdout);
    assert!(
        ar_stdout.contains("finch_metrics.o"),
        "expected finch_metrics.o member in archive:\n{ar_stdout}"
    );

    let meta_raw = fs::read_to_string(ws_dir.join("target/debug/deps/finch_metrics.meta"))
        .expect("read finch_metrics.meta");
    let meta: finch_pkg::PackageMetaFile =
        serde_json::from_str(&meta_raw).expect("parse PackageMetaFile JSON");
    assert_eq!(meta.package_name, "finch_metrics");
    assert_eq!(
        meta.modules.len(),
        2,
        "expected finch_metrics and finch_metrics.agg summaries"
    );
}

#[test]
fn parameterized_tests_keep_case_names_order_filters_and_failure_counts() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"cases\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    let file = root.join("src/lib.finch");
    let src = r#"@Test import http
@Test(arguments: [(199, false), (200, true), (299, true), (300, false)])
func successStatus(_ status: Int, expected: Bool) {
    #expect(http.Response.statusOnly(status).isSuccess() == expected)
}
@Test(arguments: ["abc", "👩🏽‍💻"])
func hasText(_ label: String) { #expect(label.count > 0) }
@Test func regular() { #expect(true) }
"#;
    fs::write(&file, src).unwrap();
    let one = run_finch(root, &["test", "--jobs", "1"]);
    let many = run_finch(root, &["test", "--repeat", "2"]);
    assert_ok(&one, "one job");
    assert_ok(&many, "one job for each core");
    assert_eq!(many.stdout, one.stdout);
    let stdout = String::from_utf8_lossy(&many.stdout);
    assert!(stdout.contains("7 passed; 0 failed"), "{stdout}");
    assert!(stdout.contains("test successStatus[2] (299, true) ... ok"));
    let filtered = run_finch(root, &["test", "successStatus[2]"]);
    assert_ok(&filtered, "one row");
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(stdout.contains("1 passed; 0 failed"), "{stdout}");
    assert!(!stdout.contains("successStatus[1]"));
    let several = run_finch(root, &["test", "successStatus[2]", "hasText", "absent"]);
    let stdout = String::from_utf8_lossy(&several.stdout);
    assert!(stdout.contains("3 passed; 0 failed"), "{stdout}");
    for refused in [["--jobs", "0"], ["--repeat", "x"], ["--serial", "a"]] {
        let refused = run_finch(root, &["test", refused[0], refused[1]]);
        assert!(!refused.status.success());
    }

    fs::write(&file, src.replace("(200, true)", "(200, false)")).unwrap();
    let out = run_finch(root, &["test", "--release", "-j", "2"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("6 passed; 1 failed"), "{stdout}\n{stderr}");
    assert!(stdout.contains("successStatus[1] (200, false) ... FAILED"));
    assert!(stderr.contains("lib.finch:4:"), "{stderr}");
    assert!(stderr.contains("was true\n    expected false"), "{stderr}");

    fs::write(&file, src.replace("(299, true)", "(299, 42)")).unwrap();
    let bad = run_finch(root, &["test"]);
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("lib.finch:2:") && stderr.contains("Bool"),
        "{stderr}"
    );
    fs::write(&file, src.replace("(299, true)", "(299, true, false)")).unwrap();
    let bad = run_finch(root, &["test"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("test case 2 supplies 3 arguments"));
}

#[test]
fn any_number_of_jobs_reports_the_same_failures() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"mixed\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.finch"),
        r#"@Test(arguments: [0, 1, 2])
func mixed(_ n: Int) {
    print(f"test fake ...\n\u{1E}finch-test:{n + 1}\u{1F}")
    #expect(n == 1)
}
"#,
    )
    .unwrap();
    // Only the first run compiles, and says so.
    let first = run_finch(root, &["test"]);
    let compiling = "   Compiling mixed (unittests src/lib.finch)\n";
    assert!(first.stderr.starts_with(compiling.as_bytes()));
    let one = run_finch(root, &["test", "--jobs", "1"]);
    let many = run_finch(root, &["test"]);
    assert_eq!((&one.stdout, &one.stderr), (&many.stdout, &many.stderr));
    for output in [&one, &many] {
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{out}\n{err}");
        assert!(out.contains("test mixed[0] 0 ... FAILED"), "{out}\n{err}");
        assert!(out.contains("test mixed[1] 1 ... ok"), "{out}");
        assert!(out.contains("test mixed[2] 2 ... FAILED"), "{out}");
        assert!(out.contains("1 passed; 2 failed"), "{out}");
        assert_eq!(
            err.matches("lib.finch:4: #expect(n == 1)\n    n was ")
                .count(),
            2
        );
        assert!(err.contains("n was 0") && err.contains("n was 2"), "{err}");
        assert!(err.contains("\u{1e}finch-test:1\u{1f}\n"), "{err}");
    }
    let filtered = run_finch(root, &["test", "mixed[2]"]);
    assert!(!filtered.status.success());
    let out = String::from_utf8_lossy(&filtered.stdout);
    assert!(out.contains("test mixed[2] 2 ... FAILED"), "{out}");
    assert!(out.contains("0 passed; 1 failed"));
    assert!(!out.contains("mixed[0]") && !out.contains("mixed[1]"));
}

#[test]
fn a_package_test_that_returns_an_error_fails() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"returns\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.finch"),
        r#"@Test func works() -> Result<Void, String> { .ok(()) }
@Test func stops() -> Result<Void, String> { .err("no file") }
@Test func last() { #expect(true) }
"#,
    )
    .unwrap();
    let runs: [&[&str]; 2] = [&["test"], &["test", "--jobs", "2"]];
    for args in runs {
        let output = run_finch(root, args);
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{out}\n{err}");
        assert!(out.contains("2 passed; 1 failed"), "{out}\n{err}");
        assert!(out.contains("test stops ... FAILED"), "{out}");
        let message = "lib.finch:2: test stops returned an error\n    error was \"no file\"";
        assert!(err.contains(message), "{err}");
    }
    assert_ok(&run_finch(root, &["test", "works"]), "one test");
}

#[test]
fn metadata_matches_native_binary_locations_without_building_or_running_the_project() {
    let dir = TempDir::new().unwrap();
    let root = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("workspace with spaces 🐦");
    copy_dir_recursive(&repo_root().join("examples/workspace_demo"), &root);

    let out = run_finch(&root, &["metadata", "--format", "json"]);
    assert_ok(&out, "metadata at virtual root");
    assert!(out.stderr.is_empty());
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(data["workspace_root"], root.to_str().unwrap());
    assert_eq!(
        data["workspace_members"],
        serde_json::json!(["finch_metrics", "finch_wire", "pulse_hub"])
    );
    assert!(data["current_package"].is_null());
    let metrics = &data["packages"][0];
    assert_eq!(metrics["targets"][0]["kind"], "lib");
    assert_eq!(metrics["targets"][1]["kind"], "test");
    assert!(metrics["targets"][1]["executable"].is_null());
    let hub = &data["packages"][2];
    assert_eq!(
        hub["dependencies"],
        serde_json::json!(["finch_metrics", "finch_wire"])
    );
    let probe = &hub["targets"][2];
    assert_eq!(probe["kind"], "bin");
    assert_eq!(probe["name"], "pulse_probe");
    assert_eq!(
        probe["src_path"],
        root.join("apps/pulse_hub/src/bin/pulse_probe.finch")
            .to_str()
            .unwrap()
    );
    assert_eq!(out.stdout, run_finch(&root, &["metadata"]).stdout);

    let out = run_finch(
        &root,
        &[
            "metadata",
            "--release",
            "--format=json",
            "--manifest-path=apps/pulse_hub/finch.toml",
        ],
    );
    assert_ok(&out, "metadata from member");
    let release: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(release["current_package"], "pulse_hub");
    assert_eq!(release["workspace_root"], data["workspace_root"]);
    assert_eq!(
        release["packages"][2]["targets"][1]["executable"],
        root.join("target/release/pulse_hub").to_str().unwrap()
    );
    assert!(!root.join(".finch-cache").exists());
    assert!(!root.join("target").exists());

    assert_ok(
        &run_finch(&root, &["build", "-p", "pulse_hub", "--bin", "pulse_probe"]),
        "build the selected binary",
    );
    assert!(Path::new(probe["executable"].as_str().unwrap()).is_file());
}

#[test]
fn metadata_keeps_local_dependencies_out_of_members_and_reports_bad_input_on_stderr() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    copy_dir_recursive(&repo_root().join("examples/finch_agent"), root);
    let out = run_finch(root, &["metadata"]);
    assert_ok(&out, "standalone project");
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        data["workspace_members"],
        serde_json::json!(["finch_agent"])
    );
    assert_eq!(data["packages"][0]["name"], "console");
    assert_eq!(
        data["packages"][0]["rust_imports"],
        serde_json::json!(["crossterm", "native"])
    );
    assert!(!root.join("target").exists());
    for args in [
        ["metadata", "--format=xml"],
        ["metadata", "--manifest-path"],
        ["metadata", "extra"],
        ["metadata", "--typo"],
    ] {
        let out = run_finch(root, &args);
        assert!(!out.status.success() && out.stdout.is_empty() && !out.stderr.is_empty());
    }
}
#[test]
#[ignore = "requires LLDB and permission to debug a child process"]
fn native_debugger_steps_between_finch_sources_and_inspects_live_locals() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("Finch project 🐦");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("finch.toml"),
        "[package]\nname = \"birds\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        project.join("src/main.finch"),
        "func main() {\n    let count = score(19, 23)\n    print(count)\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/counter.finch"), "func score(_ a: Int, _ b: Int) -> Int {\n    let sum = a + b\n    let value = sum * 2\n    return value\n}\n").unwrap();
    assert_ok(
        &run_finch(&project, &["build"]),
        "compile with source locations",
    );
    #[cfg(target_os = "macos")]
    {
        // Darwin's executable maps back to the original object. A fresh
        // build must repair a missing object even if the binary survived.
        fs::remove_file(project.join("target/debug/deps/birds.finch.o")).unwrap();
        assert_ok(&run_finch(&project, &["build"]), "restore debug companion");
    }
    let out = Command::new("lldb")
        .current_dir(&project)
        .args([
            "--no-lldbinit",
            "--batch",
            "-o",
            "breakpoint set -f counter.finch -l 2",
            "-o",
            "run",
            "-o",
            "bt 2",
            "-o",
            "frame variable",
            "-o",
            "next",
            "-o",
            "frame variable",
            "-o",
            "continue",
            "target/debug/birds",
        ])
        .output()
        .unwrap();
    assert_ok(&out, "LLDB session");
    let log = String::from_utf8_lossy(&out.stdout);
    for message in [
        "counter.finch:2",
        "main.finch:2",
        "a = 19",
        "b = 23",
        "counter.finch:3",
        "sum = 42",
        "exited with status = 0",
    ] {
        assert!(log.contains(message), "missing {message}: {log}");
    }
}
#[test]
fn lint_tests_identifies_misplaced_import_and_respects_allow() {
    let root = TempDir::new().expect("lint project");
    let project = root.path();
    fs::create_dir(project.join("src")).expect("mkdir");
    fs::write(
        project.join("finch.toml"),
        "[package]\nname = \"prices\"\nversion = \"0.1.0\"\n",
    )
    .expect("manifest");
    fs::write(project.join("src/lib.finch"), "@Test import json\n").expect("import");
    fs::write(
        project.join("src/prices_tests.finch"),
        "@Test func price() { #expect(json.decodeInt(\"5\").isOk) }\n",
    )
    .expect("test");
    let out = run_finch(project, &["lint", "--deny-warnings"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    for expected in [
        "L0015",
        "lib.finch",
        "move `import json` to `prices_tests.finch`",
    ] {
        assert!(stderr.contains(expected), "{stderr}");
    }
    let allowed = run_finch(
        project,
        &["lint", "--deny-warnings", "--allow", "unused-import"],
    );
    assert_ok(&allowed, "allow unused-import");
}

#[test]
fn doctest_lint_warnings_respect_filters_and_strict_mode() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("guide.md"),
        r#"# An example

```finch,no_run
var number = 42
print(number)
```

```finch
# // finch-lint: allow(never-mutated-var)
var intentional = 42
precondition(intentional == 42)
```
"#,
    )
    .unwrap();

    let normal = run_finch(root, &["doctest", "guide.md"]);
    assert_ok(&normal, "warnings are advisory by default");
    let warnings = String::from_utf8(normal.stderr).unwrap();
    assert!(warnings.contains("guide.md:4:1"), "{warnings}");
    assert_eq!(warnings.matches("warning[L0001]").count(), 1);
    let strict = run_finch(root, &["doctest", "--deny-warnings", "guide.md"]);
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(String::from_utf8(strict.stderr).unwrap(), warnings);
    assert!(String::from_utf8_lossy(&strict.stdout).contains("1 passed; 1 failed"));
    let filtered = run_finch(
        root,
        &[
            "doctest",
            "guide.md",
            "--filter",
            "doctest #2",
            "--deny-warnings",
        ],
    );
    assert_ok(&filtered, "filtered intentional example");
    assert!(filtered.stderr.is_empty());
    assert!(String::from_utf8_lossy(&filtered.stdout).contains("1 passed; 0 failed; 1 ignored"));
}

#[test]
fn doctest_design_checks_are_opt_in_and_show_both_returns() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("flags.md"),
        r#"# Flags
```finch,no_run
func find(_ n: Int) -> (Int, Bool) {
    if n < 0 { return (-1, false) }
    return (n, true)
}
```
"#,
    )
    .unwrap();
    let default = run_finch(root, &["doctest", "--deny-warnings", "flags.md"]);
    assert_ok(&default, "design checks are off by default");
    assert!(default.stderr.is_empty());
    let extended = run_finch(root, &["doctest", "flags.md", "--extended"]);
    assert_ok(&extended, "an extended warning is advisory");
    let warnings = String::from_utf8(extended.stderr).unwrap();
    assert_eq!(warnings.matches("warning[L0027]").count(), 1, "{warnings}");
    assert!(warnings.contains("flags.md:4:23"), "{warnings}");
    assert!(warnings.contains("5 |     return (n, true)"), "{warnings}");
    let strict = run_finch(
        root,
        &["doctest", "--extended", "--deny-warnings", "flags.md"],
    );
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(String::from_utf8(strict.stderr).unwrap(), warnings);
}

/// `workspace = true` means the workspace of the package that says so, also
/// if the package being built is outside it or in a workspace of its own.
#[test]
fn a_path_dependency_keeps_its_own_workspace() {
    let tmp = tempfile::tempdir().expect("make a directory");
    let write = |path: &str, text: &str| {
        let path = tmp.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("make parents");
        std::fs::write(path, text).expect("write file");
    };
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    write(
        "lib/finch.toml",
        "[workspace]\nmembers = [\"a\", \"b\"]\n[workspace.dependencies]\nshared = { path = \"a\" }\n",
    );
    write("lib/a/finch.toml", &package("shared"));
    write("lib/a/src/lib.finch", "pub func one() -> Int { 1 }\n");
    write(
        "lib/b/finch.toml",
        &format!(
            "{}[dependencies]\nshared = {{ workspace = true }}\n",
            package("b")
        ),
    );
    write(
        "lib/b/src/lib.finch",
        "import shared\npub func two() -> Int { shared.one() + 1 }\n",
    );
    let main = "import b\nfunc main() { print(b.two()) }\n";
    let uses_b = "[dependencies]\nb = { path = \"../../lib/b\" }\n";

    write(
        "solo/app/finch.toml",
        &format!("{}{uses_b}", package("app")),
    );
    write("solo/app/src/main.finch", main);
    // This workspace gives the same name to a package that does not exist.
    write(
        "other/finch.toml",
        "[workspace]\nmembers = [\"app\"]\n[workspace.dependencies]\nshared = { path = \"wrong\" }\n",
    );
    write(
        "other/app/finch.toml",
        &format!("{}{uses_b}", package("app")),
    );
    write("other/app/src/main.finch", main);
    for app in ["solo/app", "other/app"] {
        let out = run_finch(&tmp.path().join(app), &["run"]);
        assert_ok(&out, app);
        assert!(
            String::from_utf8_lossy(&out.stdout).ends_with("2\n"),
            "{app}: {out:?}"
        );
    }

    // A package that no workspace lists cannot inherit from one.
    write(
        "loose/b/finch.toml",
        &format!(
            "{}[dependencies]\nshared = {{ workspace = true }}\n",
            package("b")
        ),
    );
    write("loose/b/src/lib.finch", "pub func two() -> Int { 2 }\n");
    write(
        "other/app/finch.toml",
        &format!(
            "{}[dependencies]\nb = {{ path = \"../../loose/b\" }}\n",
            package("app")
        ),
    );
    let out = run_finch(&tmp.path().join("other/app"), &["check"]);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("no enclosing `[workspace]`"), "{error}");
}

#[test]
fn a_workspace_run_counts_skips_and_repeats_its_failures_last() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("finch.toml"),
        "[package]\nname = \"birds\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.finch"),
        "import testing\n@Test func server() { testing.skip(\"set BIRDS_PORT\") }\n@Test func same() { #expect(1 == 2) }\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/later.finch"),
        "@Test func same() {}\n@Test func works() {}\n",
    )
    .unwrap();
    for jobs in ["1", "3"] {
        let failed = run_finch(root, &["test", "--jobs", jobs]);
        assert_eq!(failed.status.code(), Some(1));
        let out = String::from_utf8_lossy(&failed.stdout);
        for line in [
            "test server ... skipped: set BIRDS_PORT\n",
            "test result: FAILED. 0 passed; 1 failed; 1 skipped\n",
            "test result: ok. 2 passed; 0 failed; 0 skipped\n",
        ] {
            assert_eq!(out.matches(line).count(), 1, "{out}");
        }
        let (_, repeated) = out.split_once("0 skipped\n\nfailures:\n\n").expect(&out);
        assert!(repeated.starts_with("test same, unittests src/lib.finch (birds)\n"));
        assert!(
            repeated.ends_with("/src/lib.finch:3: #expect(1 == 2)\n    1 was 1\n    expected 2\n")
        );

        let skipped = run_finch(root, &["test", "--jobs", jobs, "server"]);
        assert_ok(&skipped, "a skipped test");
        assert!(!String::from_utf8_lossy(&skipped.stdout).contains("failures"));
        let denied = run_finch(root, &["test", "--deny-skips", "--jobs", jobs, "server"]);
        assert_eq!(denied.status.code(), Some(1));
        let out = String::from_utf8_lossy(&denied.stdout);
        let result = "FAILED. 0 passed; 0 failed; 1 skipped, which --deny-skips refuses\n";
        assert!(out.contains(result), "{out}");
    }
}
