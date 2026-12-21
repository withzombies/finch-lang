//! End-to-end TDD tests for `finch-bindgen`, including real `cargo check`
//! (`RUSTFLAGS="-D warnings"`) compilation and runtime invocation of generated
//! Rust C-ABI `staticlib` wrapper crates.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_bindgen::{
    ApiSnapshot, BindgenError, ExecutionMode, ExportPolicy, ExtractContext, FinchManifest,
    FinchType, ShimGenOptions, generate_manifest_bindings, generate_package_binding_from_dir,
    parse_rust_source, resolve_exports,
};
use tempfile::TempDir;

fn workspace_finch_abi_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/ dir")
        .join("finch-abi")
}

fn write_rust_crate(dir: &Path, name: &str, lib_rs: &str, extra_files: &[(&str, &str)]) {
    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).expect("create src dir");
    let cargo_toml = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
    );
    fs::write(dir.join("Cargo.toml"), cargo_toml).expect("write Cargo.toml");
    fs::write(src_dir.join("lib.rs"), lib_rs).expect("write lib.rs");
    for (rel, contents) in extra_files {
        let p = src_dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(p, contents).expect("write extra file");
    }
}

fn run_cargo_check_deny_warnings(shim_dir: &Path) -> std::process::Output {
    Command::new("cargo")
        .arg("check")
        .arg("--manifest-path")
        .arg(shim_dir.join("Cargo.toml"))
        .env("RUSTFLAGS", "-D warnings")
        .output()
        .expect("failed to invoke cargo check")
}

#[test]
fn two_function_crate_selected_vs_whole_crate_and_generic_rejection() {
    let tmp = TempDir::new().expect("tempdir");
    let math_dir = tmp.path().join("math_rs");

    // Step 1: Two-function scalar crate (`guide/src/json-and-rust-interop.md#selected-exports-exports--`, historical design archive: `book/plan.md` §1).
    let two_fn_src = r#"
pub fn add_ints(a: i64, b: i64) -> i64 {
    a + b
}

pub fn multiply_ints(a: i64, b: i64) -> i64 {
    a * b
}
"#;
    write_rust_crate(&math_dir, "math_rs", two_fn_src, &[]);

    // Selected export: only `add_ints` is exposed.
    let selected_toml_path = tmp.path().join("finch_selected.toml");
    fs::write(
        &selected_toml_path,
        format!(
            r#"
[package]
name = "app"
version = "0.1.0"

[rust.math]
crate = "math_rs"
path = "{}"
exports = ["add_ints"]
"#,
            math_dir.display()
        ),
    )
    .unwrap();

    let selected_bindings = generate_manifest_bindings(
        &selected_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect("selected export should succeed");
    let selected = &selected_bindings["math"];

    assert_eq!(selected.summary.functions.len(), 1);
    assert!(
        selected
            .summary
            .lookup_function(None, "addInts", &[None, None])
            .is_some()
    );
    // Calling the unselected function must fail type-checking before linking and
    // expose a lookup hint pointing to `finch.toml`.
    assert!(
        selected
            .summary
            .lookup_function(None, "multiplyInts", &[None, None])
            .is_none()
    );
    let hint = selected
        .summary
        .lookup_unselected_hint(None, "multiplyInts")
        .expect("unselected hint should exist for multiplyInts");
    assert_eq!(hint.rust_path, "multiply_ints");
    assert_eq!(
        hint.suggestion,
        "add 'multiply_ints' to [rust.math].exports in finch.toml"
    );

    // Whole-crate export (`exports = "*"`): exposes both functions.
    let whole_toml_path = tmp.path().join("finch_whole.toml");
    fs::write(
        &whole_toml_path,
        format!(
            r#"
[package]
name = "app"
version = "0.1.0"

[rust.math]
crate = "math_rs"
path = "{}"
exports = "*"
"#,
            math_dir.display()
        ),
    )
    .unwrap();

    let whole_bindings = generate_manifest_bindings(
        &whole_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect("whole-crate export should succeed for two concrete functions");
    let whole = &whole_bindings["math"];
    assert_eq!(whole.summary.functions.len(), 2);
    assert!(whole.summary.unselected_hints.is_empty());

    // Compile the generated whole-crate shim with `cargo check` and `-D warnings`!
    let shim_dir = tmp.path().join("shim_math");
    whole.shim_crate.write_to_dir(&shim_dir).unwrap();
    let check_out = run_cargo_check_deny_warnings(&shim_dir);
    assert!(
        check_out.status.success(),
        "generated two-function shim failed `cargo check -D warnings`:\nstdout: {}\nstderr: {}\nlib.rs:\n{}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr),
        whole.shim_crate.lib_rs
    );

    // Step 2: Add an unsupported generic export (historical design archive: `book/plan.md` §6 line 1112).
    let with_generic_src = format!(
        "{two_fn_src}\npub fn parse<T>(input: &str) -> Option<T> {{ let _ = input; None }}\n"
    );
    write_rust_crate(&math_dir, "math_rs", &with_generic_src, &[]);

    // Whole-crate `exports = "*"` MUST reject and explicitly name `parse`!
    let whole_err = generate_manifest_bindings(
        &whole_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect_err("whole-crate export must reject unsupported generic `parse<T>`");
    match &whole_err {
        BindgenError::UnsupportedWholeCrateItems { package, items } => {
            assert_eq!(package, "math");
            assert!(
                items.iter().any(|i| i.rust_path == "parse"),
                "must name `parse`: {items:?}"
            );
        }
        other => panic!("expected UnsupportedWholeCrateItems, got {other:?}"),
    }
    let diag = whole_err.to_diagnostic();
    assert!(diag.is_error());
    assert!(diag.notes.iter().any(|n| n.contains("parse")));

    // Selected `exports = ["add_ints"]` MUST remain completely unchanged (same fingerprint)!
    let selected_after = generate_manifest_bindings(
        &selected_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect("selected export must ignore unreferenced generic `parse<T>`");
    assert_eq!(
        selected.summary.fingerprint, selected_after["math"].summary.fingerprint,
        "selected interface fingerprint must remain invariant when an unrelated generic item is added"
    );
}

#[test]
fn full_featured_shim_compiles_with_zero_warnings_and_executes_correctly() {
    let tmp = TempDir::new().expect("tempdir");
    let crate_dir = tmp.path().join("text_kit");

    let inner_rs = r#"
use std::sync::atomic::{AtomicUsize, Ordering};

pub static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

pub struct Matcher {
    needle: String,
}

pub enum MatchError {
    EmptyNeedle,
}

impl Drop for Matcher {
    fn drop(&mut self) {
        DROP_COUNT.fetch_add(1, Ordering::SeqCst);
    }
}

impl Matcher {
    pub fn new(pattern: &str) -> Result<Self, MatchError> {
        if pattern.is_empty() {
            Err(MatchError::EmptyNeedle)
        } else {
            Ok(Self {
                needle: pattern.to_owned(),
            })
        }
    }

    pub fn is_match(&self, text: &str) -> bool {
        text.contains(&self.needle)
    }

    pub fn replace_needle(&mut self, next_pattern: &str) -> usize {
        self.needle = next_pattern.to_owned();
        self.needle.len()
    }

    pub fn unselected_debug_len(&self) -> usize {
        self.needle.len()
    }
}
"#;

    let lib_rs = r#"
use std::cell::Cell;
use std::rc::Rc;

mod inner;
pub use inner::{MatchError, Matcher};

pub struct LocalCounter {
    inner: Rc<Cell<i64>>,
}

impl LocalCounter {
    pub fn create(start: i64) -> Self {
        Self {
            inner: Rc::new(Cell::new(start)),
        }
    }

    pub fn bump(&self, delta: Option<i64>) -> i64 {
        let next = self.inner.get() + delta.unwrap_or(1);
        self.inner.set(next);
        next
    }
}

pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}

pub fn count_zero_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == 0).count() as u64
}

pub fn echo_bytes(bytes: Vec<u8>) -> Vec<u8> {
    bytes
}

pub fn slow_lookup(key: &str) -> Result<Option<String>, MatchError> {
    if key.is_empty() {
        Err(MatchError::EmptyNeedle)
    } else if key == "missing" {
        Ok(None)
    } else {
        Ok(Some(format!("val:{key}")))
    }
}

pub fn drop_count_snapshot() -> usize {
    inner::DROP_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}
"#;

    write_rust_crate(&crate_dir, "text_kit", lib_rs, &[("inner.rs", inner_rs)]);

    let finch_toml_path = tmp.path().join("finch.toml");
    fs::write(
        &finch_toml_path,
        format!(
            r#"
[package]
name = "demo"
version = "0.1.0"

[rust.textkit]
crate = "text_kit"
path = "{}"
exports = [
    "Matcher::new",
    "Matcher::is_match",
    "Matcher::replace_needle",
    "LocalCounter::create",
    "LocalCounter::bump",
    "first_word",
    "count_zero_bytes",
    "echo_bytes",
    "slow_lookup",
    "drop_count_snapshot",
]
renames = {{ "Matcher::new" = "compile" }}
blocking = ["slow_lookup"]
send_types = ["Matcher", "MatchError"]
"#,
            crate_dir.display()
        ),
    )
    .unwrap();

    let bindings = generate_manifest_bindings(
        &finch_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect("full binding generation should succeed");
    let binding = &bindings["textkit"];

    // Verify summary metadata contracts.
    assert_eq!(binding.summary.abi_version, ABI_VERSION);
    let slow = binding
        .summary
        .lookup_function(None, "slowLookup", &[None])
        .expect("slowLookup exported");
    assert_eq!(slow.execution_mode, ExecutionMode::Blocking);
    assert_eq!(
        slow.return_type,
        FinchType::Result {
            ok: Box::new(FinchType::Optional(Box::new(FinchType::String))),
            err: Box::new(FinchType::Opaque("MatchError".to_string())),
        }
    );

    // The blocking lookup may return a MatchError on a pool thread.
    // LocalCounter is local, while Matcher and MatchError have Rust proofs.
    assert!(
        binding
            .summary
            .types
            .iter()
            .any(|t| t.finch_name == "MatchError" && t.is_send)
    );
    assert!(
        binding
            .summary
            .types
            .iter()
            .find(|t| t.finch_name == "Matcher")
            .unwrap()
            .is_send
    );
    assert!(
        !binding
            .summary
            .types
            .iter()
            .find(|t| t.finch_name == "LocalCounter")
            .unwrap()
            .is_send
    );

    // Unselected method on pulled-in opaque type `Matcher` is NOT exported, and has a hint.
    assert!(
        binding
            .summary
            .lookup_function(Some("Matcher"), "unselectedDebugLen", &[])
            .is_none()
    );
    let hint = binding
        .summary
        .lookup_unselected_hint(Some("Matcher"), "unselectedDebugLen")
        .expect("hint for unselected method on Matcher");
    assert_eq!(
        hint.suggestion,
        "add 'Matcher::unselected_debug_len' to [rust.textkit].exports in finch.toml"
    );

    // 1. Verify unmodified generated shim passes `cargo check` with `-D warnings`!
    let shim_dir = tmp.path().join("shim_textkit");
    binding.shim_crate.write_to_dir(&shim_dir).unwrap();
    let check_out = run_cargo_check_deny_warnings(&shim_dir);
    assert!(
        check_out.status.success(),
        "generated shim failed `cargo check -D warnings`:\nstdout: {}\nstderr: {}\nlib.rs:\n{}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr),
        binding.shim_crate.lib_rs
    );

    // 2. Append runtime FFI behavior tests to the temp copy and run `cargo test --lib`
    //    to prove empty null spans, UTF-8, Option, Result, owned buffers, TypeDesc,
    //    and single-drop opaque handle lifecycles execute safely!
    let runtime_tests = r#"
#[cfg(test)]
mod generated_shim_runtime_tests {
    use super::*;
    use core::mem::MaybeUninit;
    use core::ptr;

    #[test]
    fn generated_guards_classify_numeric_boundaries_without_raw_allocations() {
        use __finch_slice_guard::{FfiSliceDecision as Slice, classify_ffi_slice_parts as span};
        use __finch_free_guard::{FreeBufDecision as Buffer, classify_free_buf_args as buffer};

        let max = isize::MAX as usize;
        assert_eq!(span(true, 0), Slice::Empty);
        assert_eq!(span(true, 1), Slice::AbortInvalid);
        assert_eq!(span(false, max), Slice::ValidNonEmpty);
        assert_eq!(span(false, max + 1), Slice::AbortInvalid);
        assert_eq!(buffer(true, 0, 1), Buffer::NoOp);
        assert_eq!(buffer(false, 0, 0), Buffer::NoOp);
        assert_eq!(buffer(false, 0, 1), Buffer::FreeVec);
        assert_eq!(buffer(false, max, max), Buffer::FreeVec);
        assert_eq!(buffer(false, 2, 1), Buffer::AbortInvalid);
        assert_eq!(buffer(false, 0, max + 1), Buffer::AbortInvalid);
    }

    #[test]
    fn empty_null_spans_and_embedded_zeros() {
        unsafe {
            // Null pointer with len == 0 must not dereference or crash.
            let zeros = __finch_rust_textkit_count_zero_bytes(ptr::null(), 0);
            assert_eq!(zeros, 0);

            let embedded = b"a\0b\0c";
            let zeros2 = __finch_rust_textkit_count_zero_bytes(embedded.as_ptr(), embedded.len());
            assert_eq!(zeros2, 2);

            // Empty string input to `first_word` returns 0 (`None`) and leaves out_some untouched.
            let mut out = MaybeUninit::<FinchOwnedBuf>::uninit();
            let has_word = __finch_rust_textkit_first_word(ptr::null(), 0, out.as_mut_ptr());
            assert_eq!(has_word, 0);

            // Non-empty input returns 1 (`Some`), valid UTF-8, freed cleanly via free_buf.
            let text = "  hello world  ";
            let has_word2 = __finch_rust_textkit_first_word(text.as_ptr(), text.len(), out.as_mut_ptr());
            assert_eq!(has_word2, 1);
            let buf = out.assume_init();
            let slice = core::slice::from_raw_parts(buf.ptr, buf.len);
            assert_eq!(slice, b"hello");
            __finch_rust_textkit_free_buf(buf.ptr, buf.len, buf.cap);
        }
    }

    #[test]
    fn opaque_handle_lifecycle_result_and_typedesc() {
        unsafe {
            // Error path (`Result::Err`) writes `out_err`, returns 1.
            let mut ok_handle: *mut u8 = ptr::null_mut();
            let mut err_handle: *mut u8 = ptr::null_mut();
            let status_err = __finch_rust_textkit_Matcher_new(
                ptr::null(),
                0,
                &mut ok_handle,
                &mut err_handle,
            );
            assert_eq!(status_err, 1);
            assert!(ok_handle.is_null());
            assert!(!err_handle.is_null());
            __finch_rust_textkit_MatchError_drop(err_handle);

            // Success path (`Result::Ok`) writes `out_ok`, returns 0.
            let pat = "finch";
            let status_ok = __finch_rust_textkit_Matcher_new(
                pat.as_ptr(),
                pat.len(),
                &mut ok_handle,
                &mut err_handle,
            );
            assert_eq!(status_ok, 0);
            assert!(!ok_handle.is_null());

            let hay = "fast finch runtime";
            assert!(__finch_rust_textkit_Matcher_is_match(ok_handle, hay.as_ptr(), hay.len()));

            let new_pat = "rust";
            let new_len = __finch_rust_textkit_Matcher_replace_needle(
                ok_handle,
                new_pat.as_ptr(),
                new_pat.len(),
            );
            assert_eq!(new_len, 4);
            assert!(!__finch_rust_textkit_Matcher_is_match(ok_handle, hay.as_ptr(), hay.len()));

            // Drop once through `TypeDesc::drop_hook` (simulating Finch final ARC release).
            let before = __finch_rust_textkit_drop_count_snapshot();
            let desc = __finch_rust_textkit_Matcher_type_desc();
            assert!(desc.flags.is_class());
            assert!(desc.flags.has_drop());
            assert!(desc.flags.is_shareable());
            let mut payload_slot: *mut u8 = ok_handle;
            let hook = desc.drop_hook.expect("drop hook populated");
            hook((&mut payload_slot as *mut *mut u8).cast::<u8>());
            let after = __finch_rust_textkit_drop_count_snapshot();
            assert_eq!(after - before, 1, "handle must be dropped exactly once");

            // LocalCounter is task-local (`!SHAREABLE`) and supports `Option<i64>` param.
            let local_desc = __finch_rust_textkit_LocalCounter_type_desc();
            assert!(local_desc.flags.is_class());
            assert!(local_desc.flags.has_drop());
            assert!(!local_desc.flags.is_shareable());

            let lc = __finch_rust_textkit_LocalCounter_create(10);
            assert_eq!(__finch_rust_textkit_LocalCounter_bump(lc, 0, 999), 11);
            assert_eq!(__finch_rust_textkit_LocalCounter_bump(lc, 1, 5), 16);
            __finch_rust_textkit_LocalCounter_drop(lc);
        }
    }

    #[test]
    fn result_option_marshaling() {
        unsafe {
            let mut ok_has = 99u8;
            let mut ok_buf = MaybeUninit::<FinchOwnedBuf>::uninit();
            let mut err_ptr: *mut u8 = ptr::null_mut();

            // `Ok(None)`
            let k1 = "missing";
            let st1 = __finch_rust_textkit_slow_lookup(
                k1.as_ptr(),
                k1.len(),
                &mut ok_has,
                ok_buf.as_mut_ptr(),
                &mut err_ptr,
            );
            assert_eq!(st1, 0);
            assert_eq!(ok_has, 0);

            // `Ok(Some("val:abc"))`
            let k2 = "abc";
            let st2 = __finch_rust_textkit_slow_lookup(
                k2.as_ptr(),
                k2.len(),
                &mut ok_has,
                ok_buf.as_mut_ptr(),
                &mut err_ptr,
            );
            assert_eq!(st2, 0);
            assert_eq!(ok_has, 1);
            let buf = ok_buf.assume_init();
            assert_eq!(core::slice::from_raw_parts(buf.ptr, buf.len), b"val:abc");
            __finch_rust_textkit_free_buf(buf.ptr, buf.len, buf.cap);
        }
    }
}
"#;
    let mut lib_with_tests = binding.shim_crate.lib_rs.clone();
    lib_with_tests.push_str(runtime_tests);
    fs::write(shim_dir.join("src/lib.rs"), lib_with_tests).unwrap();

    let test_out = Command::new("cargo")
        .arg("test")
        .arg("--lib")
        .arg("--manifest-path")
        .arg(shim_dir.join("Cargo.toml"))
        .output()
        .expect("failed to invoke cargo test on generated shim");
    assert!(
        test_out.status.success(),
        "runtime shim tests failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
}

#[test]
fn send_types_static_assertion_fails_compile_for_non_send_rust_struct() {
    let tmp = TempDir::new().expect("tempdir");
    let crate_dir = tmp.path().join("not_send_rs");
    let lib_rs = r#"
use std::rc::Rc;

pub struct NotSend {
    pub rc: Rc<i64>,
}

impl NotSend {
    pub fn make(x: i64) -> Self {
        Self { rc: Rc::new(x) }
    }
}
"#;
    write_rust_crate(&crate_dir, "not_send_rs", lib_rs, &[]);

    let finch_toml = format!(
        r#"
[package]
name = "app"
version = "0.1.0"

[rust.badsend]
crate = "not_send_rs"
path = "{}"
exports = ["NotSend::make"]
send_types = ["NotSend"]
"#,
        crate_dir.display()
    );
    let (manifest, target) =
        FinchManifest::parse_str(&finch_toml, Some("aarch64-apple-darwin")).unwrap();
    let opts = ShimGenOptions {
        finch_abi_path: Some(workspace_finch_abi_path()),
        ..Default::default()
    };
    let binding = generate_package_binding_from_dir(
        "badsend",
        &manifest.rust["badsend"],
        Some(target.canonical_triple()),
        &opts,
    )
    .unwrap();

    let shim_dir = tmp.path().join("shim_badsend");
    binding.shim_crate.write_to_dir(&shim_dir).unwrap();
    let check_out = run_cargo_check_deny_warnings(&shim_dir);
    assert!(
        !check_out.status.success(),
        "declaring `!Send` struct in `send_types` must fail Rust compilation"
    );
    let stderr = String::from_utf8_lossy(&check_out.stderr);
    assert!(
        stderr.contains("Send") || stderr.contains("Sync"),
        "expected Send/Sync compiler error, got:\n{stderr}"
    );
}

#[test]
fn rejects_unsupported_target_before_touching_missing_crate_dir() {
    let toml_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.nonexistent]
path = "/definitely/does/not/exist"
exports = "*"
"#;
    let (manifest, _) = FinchManifest::parse_str(toml_src, Some("aarch64-apple-darwin")).unwrap();

    let err = generate_package_binding_from_dir(
        "nonexistent",
        &manifest.rust["nonexistent"],
        Some("x86_64-pc-windows-msvc"),
        &ShimGenOptions::default(),
    )
    .expect_err("unsupported target must be rejected before reading crate directory");
    assert!(matches!(err, BindgenError::UnsupportedTarget(_)));
}

#[test]
fn rejects_callbacks_and_borrowed_handles_with_helpful_diagnostics() {
    let src = r#"
pub fn with_cb(f: fn(i64) -> i64) -> i64 { f(1) }
pub struct Record;
pub fn borrowed_record(s: &Record) -> &Record { s }
"#;
    let toml_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.bad]
path = "../bad"
exports = "*"
"#;
    let (manifest, target) =
        FinchManifest::parse_str(toml_src, Some("aarch64-apple-darwin")).unwrap();
    let inv = parse_rust_source("bad", src, &ExtractContext::new(target, [])).unwrap();

    let err = resolve_exports("bad", &manifest.rust["bad"], &inv)
        .expect_err("callbacks and borrowed returns must be rejected");
    match err {
        BindgenError::UnsupportedWholeCrateItems { items, .. } => {
            assert_eq!(items.len(), 2);
            let cb = items.iter().find(|i| i.rust_path == "with_cb").unwrap();
            assert!(cb.reason.contains("callback"));
            let bor = items
                .iter()
                .find(|i| i.rust_path == "borrowed_record")
                .unwrap();
            assert!(bor.reason.contains("borrowed return"));
        }
        other => panic!("expected UnsupportedWholeCrateItems, got {other:?}"),
    }
}

#[test]
fn api_snapshot_tracks_additions_removals_and_signature_changes() {
    let v1 = r#"
pub struct Item;
pub fn alpha(x: i64) -> i64 { x }
pub fn beta(s: &str) -> bool { !s.is_empty() }
"#;
    let v2 = r#"
pub struct Item;
pub struct NewItem;
pub fn alpha(x: i64) -> Option<i64> { Some(x) }
pub fn gamma(b: &[u8]) -> usize { b.len() }
"#;
    let toml_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.evo]
path = "../evo"
exports = "*"
"#;
    let (m, target) = FinchManifest::parse_str(toml_src, Some("aarch64-apple-darwin")).unwrap();
    assert_eq!(m.rust["evo"].exports, ExportPolicy::All);

    let r1 = resolve_exports(
        "evo",
        &m.rust["evo"],
        &parse_rust_source("evo", v1, &ExtractContext::new(target, [])).unwrap(),
    )
    .unwrap();
    let r2 = resolve_exports(
        "evo",
        &m.rust["evo"],
        &parse_rust_source("evo", v2, &ExtractContext::new(target, [])).unwrap(),
    )
    .unwrap();

    let s1 = ApiSnapshot::from_resolved(&r1);
    let s2 = ApiSnapshot::from_resolved(&r2);
    let diff = s1.diff(&s2);

    assert_eq!(diff.added_types, vec!["NewItem".to_string()]);
    assert!(diff.removed_types.is_empty());
    assert_eq!(diff.added_functions.len(), 1);
    assert_eq!(diff.added_functions[0].0, "gamma");
    assert_eq!(diff.removed_functions.len(), 1);
    assert_eq!(diff.removed_functions[0].0, "beta");
    assert_eq!(diff.changed_functions.len(), 1);
    assert_eq!(diff.changed_functions[0].0, "alpha");
    let _ = SupportedTarget::MacOsArm64;
}

#[test]
fn private_method_on_reexported_struct_stays_private() {
    let src = r#"
mod internal {
    pub struct Widget;
    impl Widget {
        pub fn make() -> Self { Self }
        fn secret_helper(&self) -> i64 { 42 }
    }
}
pub use internal::Widget;
"#;
    let toml_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.widgets]
path = "../widgets"
exports = ["Widget::secret_helper"]
"#;
    let (m, target) = FinchManifest::parse_str(toml_src, Some("aarch64-apple-darwin")).unwrap();
    let inv = parse_rust_source("widgets", src, &ExtractContext::new(target, [])).unwrap();

    let err = resolve_exports("widgets", &m.rust["widgets"], &inv)
        .expect_err("private method on re-exported struct must be rejected");
    assert!(matches!(
        err,
        BindgenError::PrivateExport { ref rust_path, .. } if rust_path == "Widget::secret_helper"
    ));
}

#[test]
fn all_scalars_unit_results_consuming_self_and_adapter_compile_zero_warnings() {
    let tmp = TempDir::new().expect("tempdir");
    let orig_dir = tmp.path().join("orig_crate");
    let adapter_dir = tmp.path().join("orig_adapter");

    write_rust_crate(
        &orig_dir,
        "orig_crate",
        "pub fn raw_fn(x: i64) -> i64 { x }\n",
        &[],
    );

    let adapter_rs = r#"
pub struct Token {
    val: i64,
}

pub enum FailCode {
    Denied,
}

impl Token {
    pub fn new(val: i64) -> Self {
        Self { val }
    }

    pub fn consume(self) -> i64 {
        self.val
    }
}

pub fn all_scalars(
    a: i8,
    b: i16,
    c: i32,
    d: i64,
    e: u8,
    f: u16,
    g: u32,
    h: u64,
    i: isize,
    j: usize,
    k: f64,
    flag: bool,
) -> f64 {
    let sum = i64::from(a) + i64::from(b) + i64::from(c) + d
        + i64::from(e) + i64::from(f) + i64::from(g) + (h as i64)
        + (i as i64) + (j as i64);
    if flag { k + (sum as f64) } else { k }
}

pub fn noop_unit(x: i64) {
    let _ = x;
}

pub fn greet_owned(name: String) -> String {
    format!("hi {name}")
}

pub fn check_positive(n: i64) -> Result<(), FailCode> {
    if n > 0 { Ok(()) } else { Err(FailCode::Denied) }
}

pub fn maybe_unit(ok: bool) -> Option<()> {
    if ok { Some(()) } else { None }
}
"#;
    write_rust_crate(&adapter_dir, "orig_adapter", adapter_rs, &[]);

    let finch_toml_path = tmp.path().join("finch.toml");
    fs::write(
        &finch_toml_path,
        format!(
            r#"
[package]
name = "app"
version = "0.1.0"

[rust.adapted]
crate = "orig_crate"
path = "{}"
adapter = "{}"
exports = "*"
"#,
            orig_dir.display(),
            adapter_dir.display()
        ),
    )
    .unwrap();

    let bindings = generate_manifest_bindings(
        &finch_toml_path,
        Some("aarch64-apple-darwin"),
        Some(&workspace_finch_abi_path()),
    )
    .expect("adapter whole-crate binding should succeed");
    let adapted = &bindings["adapted"];

    let shim_dir = tmp.path().join("shim_adapted");
    adapted.shim_crate.write_to_dir(&shim_dir).unwrap();
    let check_out = run_cargo_check_deny_warnings(&shim_dir);
    assert!(
        check_out.status.success(),
        "adapter shim failed `cargo check -D warnings`:\nstdout: {}\nstderr: {}\nlib.rs:\n{}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr),
        adapted.shim_crate.lib_rs
    );
}
#[test]
fn async_shims_change_the_call_abi_and_only_request_drivers_when_selected() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("bridge");
    let manifest = tmp.path().join("finch.toml");
    let bind = |qualifier: &str, runtime: &str| {
        write_rust_crate(
            &dir,
            "bridge",
            &format!(
                "{qualifier}fn greet(name: &str) -> String {{ name.to_owned() }}\npub fn answer() -> i64 {{ 42 }}"
            ),
            &[],
        );
        fs::write(
            &manifest,
            format!(
                r#"
[package]
name = "app"
version = "0.1.0"

[rust.bridge]
crate = "bridge"
path = "{}"
exports = "*"
{runtime}
"#,
                dir.display()
            ),
        )
        .unwrap();
        generate_manifest_bindings(&manifest, Some("aarch64-apple-darwin"), None)
            .unwrap()
            .remove("bridge")
            .unwrap()
    };
    let direct = bind("pub ", "");
    let native = bind("pub async ", "");
    assert_ne!(direct.summary.fingerprint, native.summary.fingerprint);
    assert!(!direct.shim_crate.lib_rs.contains("__finch_future"));
    assert!(!native.shim_crate.cargo_toml.contains("tokio"));
    let shim_dir = tmp.path().join("shim");
    native.shim_crate.write_to_dir(&shim_dir).unwrap();
    let result = run_cargo_check_deny_warnings(&shim_dir);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let tokio = bind("pub async ", r#"runtime = "tokio""#);
    assert_ne!(tokio.summary.fingerprint, native.summary.fingerprint);
    assert!(tokio.shim_crate.cargo_toml.contains("tokio"));
    for (binding, expected) in [
        (&direct, ExecutionMode::Direct),
        (&native, ExecutionMode::Async),
        (&tokio, ExecutionMode::Tokio),
    ] {
        for f in &binding.summary.functions {
            let mode = if f.rust_path == "greet" {
                expected
            } else {
                ExecutionMode::Direct
            };
            assert_eq!(f.execution_mode, mode);
        }
    }
}
