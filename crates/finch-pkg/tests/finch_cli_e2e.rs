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
        "[package]\nname = \"test_kit\"\nversion = \"0.1.0\"\n",
    )
    .expect("helper toml");
    fs::write(
        helper.join("src/lib.finch"),
        "pub func expectedAnswer() -> Int {\n    return 42\n}\n\n@Test\nfunc testHelperPrivate() {\n    #expect(expectedAnswer() == 42)\n}\n",
    )
    .expect("helper lib");

    // Consumer library using `test_kit` ONLY in `[dev-dependencies]` and `tests/api.finch`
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
        "pub func compute() -> Int {\n    return 40 + 2\n}\n",
    )
    .expect("app lib");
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
}

#[test]
fn failing_test_exits_nonzero_and_preserves_source_offsets_when_filtering() {
    // 1. Unit verification of token-accurate `@Test` blanking preserving exact byte length & strings
    let src = "let s = \"@Test\"\n@Test\nfunc alpha() {}\n\n@Test\npub func beta() {}\n";
    let filtered = finch_pkg::filter_test_attributes(src, finch_pkg::TestStripMode::Filter("beta"));
    assert_eq!(
        filtered.source.len(),
        src.len(),
        "byte length must be preserved"
    );
    assert_eq!(filtered.kept_tests, vec!["beta".to_string()]);
    assert!(
        filtered.source.contains("\"@Test\""),
        "string literal must not be touched"
    );
    assert!(filtered.source.contains("     \nfunc alpha()"));
    assert!(filtered.source.contains("@Test\npub func beta()"));

    // 2. Failing `@Test` returns non-zero exit code from `finch test`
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

#[test]
fn shared_finch_library_with_rust_bindgen_links_into_downstream_app() {
    let tmp = TempDir::new().expect("tempdir");

    // Local Rust crate `scale_rs`
    let rust_dir = tmp.path().join("scale_rs");
    fs::create_dir_all(rust_dir.join("src")).expect("mkdir rust");
    fs::write(
        rust_dir.join("Cargo.toml"),
        "[package]\nname = \"scale_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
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
        "import scaled_math\n\nfunc main() {\n    print(\"scaled=\\(scaled_math.doubledSum(10, 11))\")\n}\n",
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
}

#[test]
fn cli_help_version_and_archive_meta_verification() {
    let tmp = TempDir::new().expect("tempdir");

    let ver = run_finch(tmp.path(), &["--version"]);
    assert_ok(&ver, "finch --version");
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("finch "));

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
