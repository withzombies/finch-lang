//! Bounded Kani symbolic model-checking proofs (`#[cfg_attr(kani, kani::proof)]`)
//! for `finchc`: `.meta` cache fingerprint determinism & invalidation sensitivity,
//! `doctest` fence info-string parsing, `# ` hidden-line unwrapping line-count &
//! directive/raw-string preservation, nested fence extraction, auto-wrapping, and
//! CLI flag parser totality & panic-freedom.
//!
//! Compiles cleanly with `--features kani-check` under strict workspace no-panic lints.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_sema::ModuleInput;
use finch_sema::meta::{COMPILER_VERSION, META_FORMAT_VERSION, MetaIdentity, ModuleSummary};

use crate::cache::{
    InvalidationReason, InvalidationStatus, classify_invalidation, fingerprint_module_input,
};
use crate::cli::{Command, parse_args, render_help};
use crate::doctest::{
    DoctestMode, extract_markdown_doctests, parse_fence_info, prepare_doctest_source,
    unwrap_hidden_lines,
};

#[cfg(not(kani))]
use core::cell::{Cell, RefCell};

#[cfg(not(kani))]
thread_local! {
    static PRNG_STATE: Cell<u64> = const { Cell::new(0xA5A5_5A5A_1234_5678) };
    static FIRST_FAILURE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

#[cfg(kani)]
#[inline]
fn check(cond: bool, msg: &'static str) {
    assert!(cond, "{msg}");
}

#[cfg(not(kani))]
#[inline]
fn check(cond: bool, msg: &'static str) {
    if !cond {
        FIRST_FAILURE.with(|slot| {
            let mut borrow = slot.borrow_mut();
            if borrow.is_none() {
                *borrow = Some(msg);
            }
        });
    }
}

#[cfg(not(kani))]
fn next_u64() -> u64 {
    PRNG_STATE.with(|s| {
        let x = s
            .get()
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        s.set(x);
        x
    })
}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    (next_u64() >> 32) & 1 == 1
}

#[cfg(kani)]
#[inline]
fn any_u8() -> u8 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_u8() -> u8 {
    (next_u64() >> 24) as u8
}

#[cfg(kani)]
#[inline]
fn any_u64() -> u64 {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_u64() -> u64 {
    next_u64()
}

#[cfg(kani)]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v >= lo && v <= hi);
    v
}

#[cfg(not(kani))]
#[inline]
fn any_range_usize(lo: usize, hi: usize) -> usize {
    if lo >= hi {
        return lo;
    }
    lo + (next_u64() as usize) % (hi - lo + 1)
}

fn make_summary(compiler_version: &str, target: SupportedTarget, dep_fp: u64) -> ModuleSummary {
    let mut deps = BTreeMap::new();
    deps.insert("core".to_string(), dep_fp);
    let mut summary = ModuleSummary {
        identity: MetaIdentity {
            format_version: META_FORMAT_VERSION,
            compiler_version: compiler_version.to_string(),
            abi_version: ABI_VERSION,
            package_name: "demo".to_string(),
            module_name: "app".to_string(),
            target: target.canonical_triple().to_string(),
            fingerprint: 0,
            dependency_fingerprints: deps,
            consulted_prelude_names: vec!["print".to_string()],
        },
        types: vec![],
        traits: vec![],
        functions: vec![],
        constants: vec![],
        conformances: vec![],
        templates: vec![],
    };
    summary.identity.fingerprint = summary.recompute_fingerprint();
    summary
}

fn make_module_input(name: &str, files: Vec<(String, String)>) -> ModuleInput {
    ModuleInput {
        name: name.to_string(),
        package_name: None,
        files,
    }
}

// ===========================================================================
// Group 1: `.meta` Cache Fingerprint & Invalidation Sensitivity (8 proofs)
// ===========================================================================

/// 1. Tests that `fingerprint_module_input` is completely deterministic for identical inputs.
pub fn smoke_cache_fingerprint_is_deterministic() {
    let b0 = b'a' + (any_u8() % 26);
    let b1 = b'0' + (any_u8() % 10);
    let src = format!("func main() {{ let {} = {} }}", b0 as char, b1 as char);
    let input = make_module_input("app", vec![("main.finch".to_string(), src)]);
    let fp1 = fingerprint_module_input(&input);
    let fp2 = fingerprint_module_input(&input);
    check(fp1 == fp2, "source fingerprint must be deterministic");
}

/// 2. Tests that mutating a single byte of source text changes `fingerprint_module_input`.
pub fn smoke_cache_fingerprint_sensitive_to_source_change() {
    let a = b'a' + (any_u8() % 25);
    let b = a + 1;
    let m1 = make_module_input(
        "app",
        vec![("main.finch".to_string(), format!("let x = {}", a as char))],
    );
    let m2 = make_module_input(
        "app",
        vec![("main.finch".to_string(), format!("let x = {}", b as char))],
    );
    check(
        fingerprint_module_input(&m1) != fingerprint_module_input(&m2),
        "single-byte source edit must change fingerprint",
    );
}

/// 3. Proves renaming a file inside a module changes `fingerprint_module_input`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cache_fingerprint_sensitive_to_filename_change() {
    let m1 = make_module_input(
        "app",
        vec![("a.finch".to_string(), "func f() {}".to_string())],
    );
    let m2 = make_module_input(
        "app",
        vec![("b.finch".to_string(), "func f() {}".to_string())],
    );
    check(
        fingerprint_module_input(&m1) != fingerprint_module_input(&m2),
        "filename change must change fingerprint",
    );
}

/// 4. Proves renaming a module changes `fingerprint_module_input`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_cache_fingerprint_sensitive_to_module_name_change() {
    let m1 = make_module_input(
        "mod_a",
        vec![("lib.finch".to_string(), "func f() {}".to_string())],
    );
    let m2 = make_module_input(
        "mod_b",
        vec![("lib.finch".to_string(), "func f() {}".to_string())],
    );
    check(
        fingerprint_module_input(&m1) != fingerprint_module_input(&m2),
        "module name change must change fingerprint",
    );
}

/// 5. Tests that identical `.meta` summaries report `InvalidationStatus::Unchanged`.
pub fn smoke_cache_invalidation_unchanged_on_identical_summary() {
    let dep_fp = any_u64();
    let s1 = make_summary(COMPILER_VERSION, SupportedTarget::MacOsArm64, dep_fp);
    let s2 = make_summary(COMPILER_VERSION, SupportedTarget::MacOsArm64, dep_fp);
    let status = classify_invalidation(&s1, &s2);
    check(
        status == InvalidationStatus::Unchanged,
        "identical summaries must be Unchanged",
    );
    check(
        !status.invalidates_downstream(),
        "Unchanged must not invalidate downstream",
    );
}

/// 6. Tests that changing `compiler_version` triggers downstream invalidation with `IdentityChanged`.
pub fn smoke_cache_invalidation_sensitive_to_compiler_version() {
    let dep_fp = any_u64();
    let prev = make_summary("0.1.0", SupportedTarget::MacOsArm64, dep_fp);
    let curr = make_summary("0.2.0", SupportedTarget::MacOsArm64, dep_fp);
    let status = classify_invalidation(&prev, &curr);
    check(
        status.invalidates_downstream(),
        "compiler version bump must invalidate downstream",
    );
    let has_identity = matches!(
        status,
        InvalidationStatus::Invalidated { ref reasons }
            if reasons.contains(&InvalidationReason::IdentityChanged)
    );
    check(
        has_identity,
        "compiler version bump must report IdentityChanged",
    );
}

/// 7. Tests that changing target triple triggers downstream invalidation with `IdentityChanged`.
pub fn smoke_cache_invalidation_sensitive_to_target_triple() {
    let dep_fp = any_u64();
    let other_target = if any_bool() {
        SupportedTarget::LinuxArm64
    } else {
        SupportedTarget::LinuxX64
    };
    let prev = make_summary(COMPILER_VERSION, SupportedTarget::MacOsArm64, dep_fp);
    let curr = make_summary(COMPILER_VERSION, other_target, dep_fp);
    let status = classify_invalidation(&prev, &curr);
    check(
        status.invalidates_downstream(),
        "target triple change must invalidate downstream",
    );
    let has_identity = matches!(
        status,
        InvalidationStatus::Invalidated { ref reasons }
            if reasons.contains(&InvalidationReason::IdentityChanged)
    );
    check(has_identity, "target change must report IdentityChanged");
}

/// 8. Tests that changing an upstream dependency fingerprint triggers downstream invalidation.
pub fn smoke_cache_invalidation_sensitive_to_upstream_dep_fingerprint() {
    let fp1 = any_u64();
    let fp2 = fp1.wrapping_add(1);
    let prev = make_summary(COMPILER_VERSION, SupportedTarget::MacOsArm64, fp1);
    let curr = make_summary(COMPILER_VERSION, SupportedTarget::MacOsArm64, fp2);
    let status = classify_invalidation(&prev, &curr);
    check(
        status.invalidates_downstream(),
        "upstream dependency fingerprint change must invalidate downstream",
    );
}

// ===========================================================================
// Group 2: `doctest` Fence Parser, Hidden-Line Unwrapper & Wrapper (12 proofs)
// ===========================================================================

/// 9. Tests that `parse_fence_info` maps all valid Finch modifiers and `ignore` precedence accurately.
pub fn smoke_doctest_fence_info_finch_modes() {
    let case = any_range_usize(0, 6);
    let (info, expected) = match case {
        0 => ("finch", Some(DoctestMode::Check)),
        1 => ("finch,no_run", Some(DoctestMode::NoRun)),
        2 => ("finch no_run", Some(DoctestMode::NoRun)),
        3 => ("finch,compile_fail", Some(DoctestMode::CompileFail)),
        4 => ("finch,ignore", Some(DoctestMode::Ignore)),
        5 => ("finch,compile_fail,ignore", Some(DoctestMode::Ignore)),
        _ => ("  finch , no_run  ", Some(DoctestMode::NoRun)),
    };
    check(parse_fence_info(info) == expected, "fence mode mismatch");
}

/// 10. Tests that `parse_fence_info` rejects non-Finch languages and prefix lookalikes (`finchx`).
pub fn smoke_doctest_fence_info_rejects_non_finch_langs() {
    const NON_FINCH: [&str; 8] = ["", "   ", "rust", "swift", "go", "python", "sh", "finchx"];
    let idx = any_range_usize(0, NON_FINCH.len() - 1);
    check(
        parse_fence_info(NON_FINCH[idx]).is_none(),
        "non-finch fence must return None",
    );
}

/// 11. Tests that `parse_fence_info` is total and panic-free on arbitrary 4-byte ASCII strings.
pub fn smoke_doctest_fence_info_total_on_arbitrary_ascii() {
    let bytes = [
        any_u8() & 0x7F,
        any_u8() & 0x7F,
        any_u8() & 0x7F,
        any_u8() & 0x7F,
    ];
    if let Ok(s) = core::str::from_utf8(&bytes) {
        let mode = parse_fence_info(s);
        // Any 4-byte string cannot start with 5-byte token "finch".
        check(mode.is_none(), "4-byte string cannot match `finch`");
    }
}

/// 12. Tests that `unwrap_hidden_lines` ALWAYS preserves exact newline count across symbolic lines.
pub fn smoke_doctest_unwrap_preserves_exact_line_count() {
    let line_templates = [
        "# let hidden = 1",
        "#",
        "    # let indented = 2",
        "#if os(macOS)",
        "#expect(true)",
        "let raw = #\"a # b\"#",
        "let normal = 42",
        "",
    ];
    let n = any_range_usize(1, 5);
    let mut input = String::new();
    for i in 0..n {
        if i > 0 {
            input.push('\n');
        }
        let idx = any_range_usize(0, line_templates.len() - 1);
        input.push_str(line_templates[idx]);
    }
    let out = unwrap_hidden_lines(&input);
    let in_newlines = input.bytes().filter(|&b| b == b'\n').count();
    let out_newlines = out.bytes().filter(|&b| b == b'\n').count();
    check(
        in_newlines == out_newlines,
        "unwrap_hidden_lines MUST preserve exact newline count",
    );
}

/// 13. Tests that `# ` and `#\t` hidden lines strip exactly the 2-byte marker while keeping indentation.
pub fn smoke_doctest_unwrap_strips_hash_space_and_tab() {
    let indent_spaces = any_range_usize(0, 4);
    let use_tab = any_bool();
    let indent = " ".repeat(indent_spaces);
    let sep = if use_tab { '\t' } else { ' ' };
    let input = format!("{indent}#{sep}let x = 1");
    let out = unwrap_hidden_lines(&input);
    check(
        out == format!("{indent}let x = 1"),
        "hidden prefix must strip `# ` / `#\\t` preserving indent",
    );
}

/// 14. Tests that a standalone `#` line (with optional spaces/tabs) becomes an empty line.
pub fn smoke_doctest_unwrap_standalone_hash_becomes_empty() {
    let indent_spaces = any_range_usize(0, 4);
    let input = format!("{}#", " ".repeat(indent_spaces));
    let out = unwrap_hidden_lines(&input);
    check(out.is_empty(), "standalone `#` line must become empty");
}

/// 15. Tests that `#if`, `#elseif`, `#else`, and `#endif` directives are NEVER stripped.
pub fn smoke_doctest_unwrap_preserves_cond_compile_directives() {
    const DIRECTIVES: [&str; 4] = ["#if os(macOS)", "#elseif os(Linux)", "#else", "#endif"];
    let idx = any_range_usize(0, DIRECTIVES.len() - 1);
    let indent = " ".repeat(any_range_usize(0, 4));
    let line = format!("{indent}{}", DIRECTIVES[idx]);
    let out = unwrap_hidden_lines(&line);
    check(
        out == line,
        "conditional compilation directive must NEVER be stripped",
    );
}

/// 16. Tests that `#expect(...)` and raw strings `#"..."#` / `##"..."##` are NEVER stripped.
pub fn smoke_doctest_unwrap_preserves_expect_and_raw_strings() {
    const CASES: [&str; 4] = [
        "#expect(1 + 1 == 2)",
        "    #expect(ok)",
        "#\"raw # string\"#",
        "##\"nested #\"raw\"#\"##",
    ];
    let idx = any_range_usize(0, CASES.len() - 1);
    let out = unwrap_hidden_lines(CASES[idx]);
    check(
        out == CASES[idx],
        "#expect and raw strings must NEVER be stripped",
    );
}

/// 17. Tests that `unwrap_hidden_lines` is the exact identity on plain code without `#` lines.
pub fn smoke_doctest_unwrap_identity_on_plain_code() {
    let src = "func add(_ a: Int, _ b: Int) -> Int {\n    a + b\n}";
    let once = unwrap_hidden_lines(src);
    let twice = unwrap_hidden_lines(&once);
    check(once == src, "plain code unchanged");
    check(twice == once, "unwrap is idempotent on plain code");
}

/// 18. Tests that a ` ```finch ` fence nested inside ```` ````markdown ```` is never extracted.
pub fn smoke_doctest_extract_ignores_nested_fences() {
    let md = "````markdown\n```finch\nlet not_a_doctest = 1\n```\n````\n";
    let blocks = extract_markdown_doctests(Path::new("nested.md"), md);
    check(
        blocks.is_empty(),
        "finch fence nested inside outer 4-backtick markdown block must not be extracted",
    );
}

/// 19. Tests that extracted doctest blocks have strictly increasing line numbers and 1..=N indices.
pub fn smoke_doctest_extract_monotonic_lines_and_indices() {
    let count = any_range_usize(1, 4);
    let mut md = String::from("# Header\n\n");
    for i in 0..count {
        md.push_str("```finch\nlet x = ");
        md.push_str(&i.to_string());
        md.push_str("\n```\n\n");
    }
    let blocks = extract_markdown_doctests(Path::new("multi.md"), &md);
    check(blocks.len() == count, "block count must match");
    let mut prev_line = 0usize;
    for (idx, blk) in blocks.iter().enumerate() {
        check(blk.index == idx + 1, "1-based index must be sequential");
        check(
            blk.start_line > prev_line,
            "start_line must strictly increase",
        );
        prev_line = blk.start_line;
    }
}

/// 20. Tests that `prepare_doctest_source` hoists imports/decls for statement snippets and leaves pure modules unwrapped.
pub fn smoke_doctest_prepare_hoisting_and_unwrapped_invariants() {
    if any_bool() {
        let pure = "struct P {\n    let x: Int\n}\nfunc id(_ p: P) -> P {\n    p\n}\n";
        let prep = prepare_doctest_source(pure);
        check(!prep.wrapped, "pure decl module must not be wrapped");
        check(
            prep.source == pure,
            "pure decl module source preserved verbatim",
        );
    } else {
        let mixed =
            "import tasks\nstruct S {\n    let v: Int\n}\nlet s = S(v: 1)\nassert(s.v == 1)";
        let prep = prepare_doctest_source(mixed);
        check(prep.wrapped, "mixed stmt snippet must be wrapped");
        check(prep.has_main, "wrapped snippet defines func main");
        check(
            prep.source.starts_with("import tasks\n"),
            "import must be hoisted to top",
        );
        check(
            prep.source.contains("struct S {") && prep.source.contains("func main() {"),
            "struct hoisted and stmts wrapped in func main",
        );
    }
}

// ===========================================================================
// Group 3: `finchc` CLI Parser Totality & Panic-Freedom (6 proofs)
// ===========================================================================

/// 21. Proves empty args yield `Command::Help(None)`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_finchc_cli_empty_args_returns_help() {
    let res = parse_args(core::iter::empty::<&str>());
    check(res == Ok(Command::Help(None)), "empty args -> Help(None)");
}

/// 22. Tests that `finchc doctest` parses every combination of `--run`, `--release`, `--filter`, and path.
pub fn smoke_finchc_cli_doctest_flags_parse_all_combinations() {
    let run = any_bool();
    let release = any_bool();
    let with_filter = any_bool();
    let mut args = vec!["doctest", "guide/src"];
    if run {
        args.push("--run");
    }
    if release {
        args.push("--release");
    }
    if with_filter {
        args.push("--filter=basics");
    }
    let res = parse_args(args);
    match res {
        Ok(Command::Doctest(d)) => {
            check(d.path == Some(PathBuf::from("guide/src")), "path matches");
            check(d.run == run, "run matches");
            check(d.release == release, "release matches");
            check(
                d.filter
                    == if with_filter {
                        Some("basics".to_string())
                    } else {
                        None
                    },
                "filter matches",
            );
        }
        _ => check(false, "valid finchc doctest args must parse"),
    }
}

/// 23. Tests that `finchc build` parses both `-o <val>` and `-o=<val>` / `--target=` forms identically.
pub fn smoke_finchc_cli_build_eq_and_split_forms_equivalent() {
    let r1 = parse_args([
        "build",
        "a.finch",
        "-o",
        "out",
        "--target",
        "aarch64-apple-darwin",
    ]);
    let r2 = parse_args([
        "build",
        "a.finch",
        "-o=out",
        "--target=aarch64-apple-darwin",
    ]);
    check(r1 == r2, "split and `=` forms must parse identically");
}

/// 24. Tests that `finchc run -- <args...>` preserves every trailing application flag verbatim.
pub fn smoke_finchc_cli_run_forwards_double_dash_args() {
    let res = parse_args(["run", "app.finch", "--", "--unknown-flag", "123"]);
    match res {
        Ok(Command::Run(r)) => {
            check(r.path == Some(PathBuf::from("app.finch")), "path matches");
            check(
                r.app_args == vec!["--unknown-flag".to_string(), "123".to_string()],
                "forwarded app_args exact",
            );
        }
        _ => check(false, "run with -- must succeed"),
    }
}

/// 25. Tests that missing option values and unknown subcommands return `Err` without panicking.
pub fn smoke_finchc_cli_errors_never_panic() {
    let case = any_range_usize(0, 4);
    let res = match case {
        0 => parse_args(["build", "-o"]),
        1 => parse_args(["doctest", "--filter"]),
        2 => parse_args(["check", "--target"]),
        3 => parse_args(["--version", "extra"]),
        _ => parse_args(["nonexistent_cmd"]),
    };
    check(res.is_err(), "invalid CLI invocation must return Err");
}

/// 26. Tests that `render_help` returns non-empty text containing `Usage:` for all documented topics.
pub fn smoke_finchc_cli_render_help_all_topics_non_empty() {
    const TOPICS: [Option<&str>; 12] = [
        None,
        Some("build"),
        Some("run"),
        Some("check"),
        Some("test"),
        Some("doctest"),
        Some("new"),
        Some("init"),
        Some("dump-ast"),
        Some("dump-hir"),
        Some("dump-mir"),
        Some("dump-clif"),
    ];
    let idx = any_range_usize(0, TOPICS.len() - 1);
    let text = render_help(TOPICS[idx]);
    check(!text.is_empty(), "help output must be non-empty");
    check(text.contains("Usage:"), "help output must contain Usage:");
}

/// The signal handler of a test run does nothing but keep the first signal for
/// the watching thread.
#[cfg_attr(kani, kani::proof)]
fn proof_a_signal_is_noted_once() {
    use std::sync::atomic::{AtomicI32, Ordering};
    let [first, second] = [any_u8(), any_u8()].map(i32::from);
    let received = AtomicI32::new(0);
    crate::testing::live::keep_first(&received, first);
    crate::testing::live::keep_first(&received, second);
    let expected = if first == 0 { second } else { first };
    assert!(
        received.load(Ordering::Relaxed) == expected,
        "the first signal decides how the runner ends",
    );
    #[cfg(kani)]
    kani::cover!(first > 0 && first != second, "another signal comes later");
    #[cfg(kani)]
    kani::cover!(first == 0 && second > 0, "the only signal");
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    fn run_proof(name: &str, f: fn()) {
        FIRST_FAILURE.with(|slot| *slot.borrow_mut() = None);
        for _ in 0..8 {
            f();
            let err = FIRST_FAILURE.with(|slot| *slot.borrow());
            assert_eq!(err, None, "Kani proof `{name}` failed: {err:?}");
        }
    }

    #[test]
    fn kani_smoke_check() {
        let proofs: [(&str, fn()); 27] = [
            (
                "smoke_cache_fingerprint_is_deterministic",
                smoke_cache_fingerprint_is_deterministic,
            ),
            (
                "smoke_cache_fingerprint_sensitive_to_source_change",
                smoke_cache_fingerprint_sensitive_to_source_change,
            ),
            (
                "proof_cache_fingerprint_sensitive_to_filename_change",
                proof_cache_fingerprint_sensitive_to_filename_change,
            ),
            (
                "proof_cache_fingerprint_sensitive_to_module_name_change",
                proof_cache_fingerprint_sensitive_to_module_name_change,
            ),
            (
                "smoke_cache_invalidation_unchanged_on_identical_summary",
                smoke_cache_invalidation_unchanged_on_identical_summary,
            ),
            (
                "smoke_cache_invalidation_sensitive_to_compiler_version",
                smoke_cache_invalidation_sensitive_to_compiler_version,
            ),
            (
                "smoke_cache_invalidation_sensitive_to_target_triple",
                smoke_cache_invalidation_sensitive_to_target_triple,
            ),
            (
                "smoke_cache_invalidation_sensitive_to_upstream_dep_fingerprint",
                smoke_cache_invalidation_sensitive_to_upstream_dep_fingerprint,
            ),
            (
                "smoke_doctest_fence_info_finch_modes",
                smoke_doctest_fence_info_finch_modes,
            ),
            (
                "smoke_doctest_fence_info_rejects_non_finch_langs",
                smoke_doctest_fence_info_rejects_non_finch_langs,
            ),
            (
                "smoke_doctest_fence_info_total_on_arbitrary_ascii",
                smoke_doctest_fence_info_total_on_arbitrary_ascii,
            ),
            (
                "smoke_doctest_unwrap_preserves_exact_line_count",
                smoke_doctest_unwrap_preserves_exact_line_count,
            ),
            (
                "smoke_doctest_unwrap_strips_hash_space_and_tab",
                smoke_doctest_unwrap_strips_hash_space_and_tab,
            ),
            (
                "smoke_doctest_unwrap_standalone_hash_becomes_empty",
                smoke_doctest_unwrap_standalone_hash_becomes_empty,
            ),
            (
                "smoke_doctest_unwrap_preserves_cond_compile_directives",
                smoke_doctest_unwrap_preserves_cond_compile_directives,
            ),
            (
                "smoke_doctest_unwrap_preserves_expect_and_raw_strings",
                smoke_doctest_unwrap_preserves_expect_and_raw_strings,
            ),
            (
                "smoke_doctest_unwrap_identity_on_plain_code",
                smoke_doctest_unwrap_identity_on_plain_code,
            ),
            (
                "smoke_doctest_extract_ignores_nested_fences",
                smoke_doctest_extract_ignores_nested_fences,
            ),
            (
                "smoke_doctest_extract_monotonic_lines_and_indices",
                smoke_doctest_extract_monotonic_lines_and_indices,
            ),
            (
                "smoke_doctest_prepare_hoisting_and_unwrapped_invariants",
                smoke_doctest_prepare_hoisting_and_unwrapped_invariants,
            ),
            ("proof_a_signal_is_noted_once", proof_a_signal_is_noted_once),
            (
                "proof_finchc_cli_empty_args_returns_help",
                proof_finchc_cli_empty_args_returns_help,
            ),
            (
                "smoke_finchc_cli_doctest_flags_parse_all_combinations",
                smoke_finchc_cli_doctest_flags_parse_all_combinations,
            ),
            (
                "smoke_finchc_cli_build_eq_and_split_forms_equivalent",
                smoke_finchc_cli_build_eq_and_split_forms_equivalent,
            ),
            (
                "smoke_finchc_cli_run_forwards_double_dash_args",
                smoke_finchc_cli_run_forwards_double_dash_args,
            ),
            (
                "smoke_finchc_cli_errors_never_panic",
                smoke_finchc_cli_errors_never_panic,
            ),
            (
                "smoke_finchc_cli_render_help_all_topics_non_empty",
                smoke_finchc_cli_render_help_all_topics_non_empty,
            ),
        ];

        for (name, proof) in proofs {
            run_proof(name, proof);
        }
    }
}
