#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;

use finch_lsp::position::{path_to_file_uri, utf16_pos_to_byte_offset_str};
use finch_lsp::protocol::{
    CompletionList, Diagnostic, Location, Position, PublishDiagnosticsParams,
};
use finch_lsp::transport::write_frame;
use finch_lsp::{ExitStatus, Server};
use serde_json::{Value, json};
use tempfile::TempDir;

fn parse_output_frames(bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let sep = rest
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let header = std::str::from_utf8(&rest[..sep]).unwrap();
        let len: usize = header
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .expect("content-length");
        let body_start = pos + sep + 4;
        let body_end = body_start + len;
        let val: Value = serde_json::from_slice(&bytes[body_start..body_end]).unwrap();
        out.push(val);
        pos = body_end;
    }
    out
}

fn drive_lsp(messages: &[Value]) -> (ExitStatus, Vec<Value>) {
    let mut input = Vec::new();
    for msg in messages {
        write_frame(&mut input, msg).unwrap();
    }
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let mut server = Server::new();
    let status = server.run(&mut reader, &mut output);
    (status, parse_output_frames(&output))
}

fn find_response(frames: &[Value], id: i64) -> &Value {
    frames
        .iter()
        .find(|f| f.get("id").and_then(Value::as_i64) == Some(id))
        .unwrap_or_else(|| panic!("missing response for id={id}"))
}

fn all_diagnostics_for_uri(frames: &[Value], uri: &str) -> Vec<Vec<Diagnostic>> {
    frames
        .iter()
        .filter(|f| {
            f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .filter_map(|f| {
            serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
        })
        .filter(|p| p.uri == uri)
        .map(|p| p.diagnostics)
        .collect()
}

fn latest_diagnostics_by_uri(frames: &[Value]) -> BTreeMap<String, Vec<Diagnostic>> {
    let mut map = BTreeMap::new();
    for frame in frames {
        if frame.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && let Ok(params) =
                serde_json::from_value::<PublishDiagnosticsParams>(frame["params"].clone())
        {
            map.insert(params.uri, params.diagnostics);
        }
    }
    map
}

fn byte_to_pos(source: &str, byte_off: usize) -> Position {
    let prefix = &source[..byte_off];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = source[line_start..byte_off].encode_utf16().count() as u32;
    let pos = Position::new(line, col);
    assert_eq!(utf16_pos_to_byte_offset_str(source, pos), byte_off);
    pos
}

fn find_position(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"));
    byte_to_pos(source, byte_off)
}

fn find_position_after(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"))
        + needle.len();
    byte_to_pos(source, byte_off)
}

fn init_msg(root: &std::path::Path) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "workspaceFolders": [{ "uri": path_to_file_uri(root), "name": "root" }]
        }
    })
}

fn did_open_msg(uri: &str, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": uri,
                "languageId": "finch",
                "version": 1,
                "text": text
            }
        }
    })
}

fn did_change_msg(uri: &str, version: i32, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }]
        }
    })
}

fn did_close_msg(uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": uri } }
    })
}

// ---------------------------------------------------------------------------
// 1. Standalone scripts in a manifestless folder: completely isolated
// ---------------------------------------------------------------------------
#[test]
fn matrix_01_two_standalone_scripts_isolated_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let a_path = tmp.path().join("a.finch");
    let b_path = tmp.path().join("b.finch");

    let a_good = "func helper() -> Int { return 1 }\nfunc main() { print(helper()) }\n";
    let b_good = "func helper() -> Int { return 2 }\nfunc main() { print(helper()) }\n";
    let a_bad = "func helper() -> Int { return \"oops\" }\nfunc main() { print(helper()) }\n";

    fs::write(&a_path, a_good).unwrap();
    fs::write(&b_path, b_good).unwrap();

    let a_uri = path_to_file_uri(&a_path);
    let b_uri = path_to_file_uri(&b_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&a_uri, a_good),
        did_open_msg(&b_uri, b_good),
        // Introduce type error ONLY in a.finch
        did_change_msg(&a_uri, 2, a_bad),
        // Fix a.finch back
        did_change_msg(&a_uri, 3, a_good),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let a_seq = all_diagnostics_for_uri(&frames, &a_uri);
    let b_seq = all_diagnostics_for_uri(&frames, &b_uri);

    assert_eq!(a_seq.len(), 3, "expected 3 diagnostic updates for a.finch");
    assert!(
        a_seq[0].is_empty(),
        "a.finch initial open should be clean: {:#?}",
        a_seq[0]
    );
    assert!(
        !a_seq[1].is_empty(),
        "a.finch broken edit should emit type error"
    );
    assert!(
        a_seq[2].is_empty(),
        "a.finch fixed edit should clear diagnostics: {:#?}",
        a_seq[2]
    );

    assert_eq!(
        b_seq.len(),
        1,
        "b.finch should ONLY receive diagnostics for its own open"
    );
    assert!(
        b_seq[0].is_empty(),
        "b.finch must stay clean: {:#?}",
        b_seq[0]
    );
}

// ---------------------------------------------------------------------------
// 2. Standalone script with sibling broken script on disk stays clean
// ---------------------------------------------------------------------------
#[test]
fn matrix_02_standalone_script_unaffected_by_broken_sibling_on_disk() {
    let tmp = TempDir::new().unwrap();
    let good_path = tmp.path().join("good.finch");
    let broken_path = tmp.path().join("broken_sibling.finch");

    let good_src = "func compute() -> Int { return 42 }\nfunc main() { print(compute()) }\n";
    let broken_src =
        "func compute() -> Int { return true }\nfunc main() { let x: Int = \"bad\" }\n";

    fs::write(&good_path, good_src).unwrap();
    fs::write(&broken_path, broken_src).unwrap();

    let good_uri = path_to_file_uri(&good_path);
    let broken_uri = path_to_file_uri(&broken_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&good_uri, good_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&good_uri).is_some_and(Vec::is_empty),
        "good.finch must have 0 diagnostics: {latest:#?}"
    );
    assert!(
        !latest.contains_key(&broken_uri),
        "unopened sibling standalone script must NOT have diagnostics published: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Manifestless multi-file directory (`main.finch` + `helpers.finch` + `sub/sub.finch`)
//    with cross-file goto-definition and live unsaved `didChange` propagation
// ---------------------------------------------------------------------------
#[test]
fn matrix_03_manifestless_multifile_directory_and_live_overlay_propagation() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("sub")).unwrap();

    let main_path = tmp.path().join("main.finch");
    let helpers_path = tmp.path().join("helpers.finch");
    let sub_path = tmp.path().join("sub/sub.finch");

    let main_src = "import sub\n\nfunc main() {\n    let a: Int = helperVal()\n    let b: Int = sub.subVal()\n    print(a + b)\n}\n";
    let helpers_src = "func helperVal() -> Int { return 10 }\n";
    let helpers_broken_ret = "func helperVal() -> String { return \"ten\" }\n";
    let sub_src = "pub func subVal() -> Int { return 32 }\n";

    fs::write(&main_path, main_src).unwrap();
    fs::write(&helpers_path, helpers_src).unwrap();
    fs::write(&sub_path, sub_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let helpers_uri = path_to_file_uri(&helpers_path);
    let sub_uri = path_to_file_uri(&sub_path);

    let pos_helper_call = find_position(main_src, "helperVal()");
    let pos_sub_call = find_position(main_src, "subVal()");

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&main_uri, main_src),
        did_open_msg(&helpers_uri, helpers_src),
        // Cross-file go-to-definition from main.finch -> helpers.finch
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_helper_call }
        }),
        // Cross-file go-to-definition from main.finch -> sub/sub.finch
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_sub_call }
        }),
        // Unsaved live edit in helpers.finch changing return type Int -> String
        did_change_msg(&helpers_uri, 2, helpers_broken_ret),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    // Go-to-definition targets
    let def_helper: Location =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert_eq!(def_helper.uri, helpers_uri);

    let def_sub: Location =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    assert!(
        def_sub.uri == sub_uri || def_sub.uri.ends_with("/sub/sub.finch"),
        "expected goto-def to sub/sub.finch, got {}",
        def_sub.uri
    );

    // Check diagnostics history for main.finch: initially clean, then type error after helpers.finch edit!
    let main_seq = all_diagnostics_for_uri(&frames, &main_uri);
    assert!(
        main_seq.first().is_some_and(Vec::is_empty),
        "main.finch should start with 0 diagnostics: {main_seq:#?}"
    );
    assert!(
        main_seq.last().is_some_and(|d| !d.is_empty()),
        "changing helperVal() return type in helpers.finch MUST surface type error in main.finch: {main_seq:#?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Opening a file inside an imported subdirectory climbs to parent directory
// ---------------------------------------------------------------------------
#[test]
fn matrix_04_imported_subdir_climbs_to_parent_directory() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("util")).unwrap();

    let main_path = tmp.path().join("main.finch");
    let util_path = tmp.path().join("util/math.finch");

    let main_src = "import util\nfunc main() { print(util.double(21)) }\n";
    let util_src = "pub func double(_ x: Int) -> Int { return x * 2 }\n";

    fs::write(&main_path, main_src).unwrap();
    fs::write(&util_path, util_src).unwrap();

    let util_uri = path_to_file_uri(&util_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&util_uri, util_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&util_uri).is_some_and(Vec::is_empty),
        "expected 0 diagnostics on util/math.finch: {latest:#?}"
    );
    // Parent main.finch should be part of the same climbed Directory package!
    assert!(
        latest.keys().any(|u| u.ends_with("/main.finch")),
        "opening imported subdir util/math.finch should climb to parent containing main.finch: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 5. Unimported subdirectory does NOT climb into unrelated parent `.finch` files
// ---------------------------------------------------------------------------
#[test]
fn matrix_05_unimported_subdir_does_not_climb_to_parent() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("child")).unwrap();

    // Parent has a `.finch` file that does NOT import `child` (and has a deliberate error).
    let parent_path = tmp.path().join("unrelated.finch");
    let child_path = tmp.path().join("child/mod.finch");

    fs::write(
        &parent_path,
        "func brokenParent() -> Int { return \"err\" }\n",
    )
    .unwrap();
    let child_src = "pub func ok() -> Int { return 7 }\n";
    fs::write(&child_path, child_src).unwrap();

    let child_uri = path_to_file_uri(&child_path);
    let parent_uri = path_to_file_uri(&parent_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&child_uri, child_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&child_uri).is_some_and(Vec::is_empty),
        "child/mod.finch must be clean: {latest:#?}"
    );
    assert!(
        !latest.contains_key(&parent_uri),
        "child/mod.finch must NOT climb into unrelated parent directory: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 6. Manifestless parent directory does NOT swallow nested `finch.toml` or `Cargo.toml` subdirs
// ---------------------------------------------------------------------------
#[test]
fn matrix_06_manifestless_parent_skips_nested_finch_toml_and_cargo_toml() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("nested_pkg/src")).unwrap();
    fs::create_dir_all(tmp.path().join("nested_rust/src")).unwrap();

    let demo_path = tmp.path().join("demo.finch");
    let demo_src = "func main() { print(1) }\n";
    fs::write(&demo_path, demo_src).unwrap();

    // Nested Finch package with its own finch.toml AND a broken file inside
    fs::write(
        tmp.path().join("nested_pkg/finch.toml"),
        "[package]\nname = \"nested_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let nested_main = tmp.path().join("nested_pkg/src/main.finch");
    fs::write(&nested_main, "func main() { let x: Int = \"broken\" }\n").unwrap();

    // Nested Rust crate with Cargo.toml and a stray .finch file inside
    fs::write(
        tmp.path().join("nested_rust/Cargo.toml"),
        "[package]\nname = \"nested_rust\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let nested_rust_finch = tmp.path().join("nested_rust/stray.finch");
    fs::write(&nested_rust_finch, "this is not valid finch {{{{\n").unwrap();

    let demo_uri = path_to_file_uri(&demo_path);
    let nested_main_uri = path_to_file_uri(&nested_main);
    let nested_rust_uri = path_to_file_uri(&nested_rust_finch);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&demo_uri, demo_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&demo_uri).is_some_and(Vec::is_empty),
        "demo.finch must have 0 diagnostics: {latest:#?}"
    );
    assert!(
        !latest.contains_key(&nested_main_uri),
        "demo.finch must NOT swallow nested_pkg/src/main.finch: {latest:#?}"
    );
    assert!(
        !latest.contains_key(&nested_rust_uri),
        "demo.finch must NOT swallow nested_rust/stray.finch: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 7. `[package]` `finch.toml` with `src/lib.finch` + `examples/run_greet.finch`
//    and `tests/extra_test.finch` OUTSIDE `src/`
// ---------------------------------------------------------------------------
#[test]
fn matrix_07_manifest_files_outside_src_import_pkg_lib_and_goto_def() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join("examples")).unwrap();
    fs::create_dir_all(tmp.path().join("tests")).unwrap();

    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"my_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let lib_path = tmp.path().join("src/lib.finch");
    let lib_src = "/// Greets a caller.\npub func greet() -> String {\n    return \"hello\"\n}\n";
    fs::write(&lib_path, lib_src).unwrap();

    let example_path = tmp.path().join("examples/run_greet.finch");
    let example_src = "import my_pkg\n\nfunc main() {\n    print(my_pkg.greet())\n}\n";
    fs::write(&example_path, example_src).unwrap();

    let test_path = tmp.path().join("tests/extra_test.finch");
    let test_src =
        "import my_pkg\n\n@Test\nfunc testGreet() {\n    #expect(my_pkg.greet() == \"hello\")\n}\n";
    fs::write(&test_path, test_src).unwrap();

    let lib_uri = path_to_file_uri(&lib_path);
    let example_uri = path_to_file_uri(&example_path);
    let test_uri = path_to_file_uri(&test_path);

    let pos_greet_call = find_position(example_src, "greet()");
    let pos_test_greet = find_position(test_src, "greet()");

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&example_uri, example_src),
        did_open_msg(&test_uri, test_src),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": example_uri }, "position": pos_greet_call }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": test_uri }, "position": pos_test_greet }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&example_uri).is_some_and(Vec::is_empty),
        "examples/run_greet.finch must have 0 diagnostics: {latest:#?}"
    );
    assert!(
        latest.get(&test_uri).is_some_and(Vec::is_empty),
        "tests/extra_test.finch must have 0 diagnostics: {latest:#?}"
    );

    let def_ex: Location =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(
        def_ex.uri == lib_uri || def_ex.uri.ends_with("/src/lib.finch"),
        "example goto-def must jump to src/lib.finch, got {}",
        def_ex.uri
    );
    assert_eq!(
        def_ex.range.start.line,
        find_position(lib_src, "pub func greet").line
    );

    let def_test: Location =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    assert!(
        def_test.uri == lib_uri || def_test.uri.ends_with("/src/lib.finch"),
        "test goto-def must jump to src/lib.finch, got {}",
        def_test.uri
    );
}

// ---------------------------------------------------------------------------
// 8. Multiple files in `examples/` of a `[package]` `finch.toml` stay isolated from each other
// ---------------------------------------------------------------------------
#[test]
fn matrix_08_manifest_multiple_examples_isolated_from_each_other() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join("examples")).unwrap();

    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"toolkit\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("src/lib.finch"),
        "pub func version() -> Int { return 1 }\n",
    )
    .unwrap();

    let ex1_path = tmp.path().join("examples/one.finch");
    let ex2_path = tmp.path().join("examples/two.finch");
    let ex1_src = "import toolkit\nfunc helper() -> Int { return toolkit.version() }\nfunc main() { print(helper()) }\n";
    let ex2_src = "import toolkit\nfunc helper() -> Int { return toolkit.version() + 1 }\nfunc main() { print(helper()) }\n";
    fs::write(&ex1_path, ex1_src).unwrap();
    fs::write(&ex2_path, ex2_src).unwrap();

    let ex1_uri = path_to_file_uri(&ex1_path);
    let ex2_uri = path_to_file_uri(&ex2_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&ex1_uri, ex1_src),
        did_open_msg(&ex2_uri, ex2_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&ex1_uri).is_some_and(Vec::is_empty),
        "ex1 clean: {latest:#?}"
    );
    assert!(
        latest.get(&ex2_uri).is_some_and(Vec::is_empty),
        "ex2 clean: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 9. Multiple binaries in `src/bin/*.finch` inside a `[package]` `finch.toml` stay isolated
// ---------------------------------------------------------------------------
#[test]
fn matrix_09_manifest_multiple_src_bin_targets_isolated() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/bin")).unwrap();

    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"multi_bin\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let lib_path = tmp.path().join("src/lib.finch");
    let lib_src = "pub func base() -> Int { return 100 }\n";
    fs::write(&lib_path, lib_src).unwrap();

    let bin_a_path = tmp.path().join("src/bin/alpha.finch");
    let bin_b_path = tmp.path().join("src/bin/beta.finch");
    let bin_a_src = "import multi_bin\nfunc run() -> Int { return multi_bin.base() + 1 }\nfunc main() { print(run()) }\n";
    let bin_b_src = "import multi_bin\nfunc run() -> Int { return multi_bin.base() + 2 }\nfunc main() { print(run()) }\n";
    fs::write(&bin_a_path, bin_a_src).unwrap();
    fs::write(&bin_b_path, bin_b_src).unwrap();

    let lib_uri = path_to_file_uri(&lib_path);
    let bin_a_uri = path_to_file_uri(&bin_a_path);
    let bin_b_uri = path_to_file_uri(&bin_b_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&lib_uri, lib_src),
        did_open_msg(&bin_a_uri, bin_a_src),
        did_open_msg(&bin_b_uri, bin_b_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&lib_uri).is_some_and(Vec::is_empty),
        "lib clean: {latest:#?}"
    );
    assert!(
        latest.get(&bin_a_uri).is_some_and(Vec::is_empty),
        "alpha clean: {latest:#?}"
    );
    assert!(
        latest.get(&bin_b_uri).is_some_and(Vec::is_empty),
        "beta clean: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 10. Dynamic transition: Directory -> SingleFile -> Directory without stale diagnostics
// ---------------------------------------------------------------------------
#[test]
fn matrix_10_dynamic_transition_directory_to_single_file_and_back() {
    let tmp = TempDir::new().unwrap();
    let a_path = tmp.path().join("a.finch");
    let b_path = tmp.path().join("b.finch");

    let a_no_main = "func sharedName() -> Int { return 1 }\n";
    let b_with_main =
        "func sharedName() -> Int { return 2 }\nfunc main() { print(sharedName()) }\n";
    let a_with_main =
        "func sharedName() -> Int { return 1 }\nfunc main() { print(sharedName()) }\n";

    fs::write(&a_path, a_no_main).unwrap();

    let a_uri = path_to_file_uri(&a_path);
    let b_uri = path_to_file_uri(&b_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        // Step 1: Open a.finch alone (no main) -> Directory, 0 diagnostics.
        did_open_msg(&a_uri, a_no_main),
        // Step 2: Open b.finch (with main, duplicate sharedName) -> still 1 main -> Directory -> duplicate error!
        did_open_msg(&b_uri, b_with_main),
        // Step 3: Edit a.finch to ALSO define func main() -> now 2 mains -> transitions to isolated SingleFile -> BOTH clean!
        did_change_msg(&a_uri, 2, a_with_main),
        // Step 4: Edit a.finch to remove func main() -> back to 1 main -> Directory -> duplicate error returns!
        did_change_msg(&a_uri, 3, a_no_main),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let a_seq = all_diagnostics_for_uri(&frames, &a_uri);
    let b_seq = all_diagnostics_for_uri(&frames, &b_uri);
    assert!(
        a_seq.len() >= 4,
        "expected >= 4 diagnostic notifications for a.finch, got {}",
        a_seq.len()
    );
    assert!(
        b_seq.len() >= 3,
        "expected >= 3 diagnostic notifications for b.finch (step 2 error, step 3 clear, step 4 error), got {}",
        b_seq.len()
    );
    assert!(a_seq[0].is_empty(), "step 1: a.finch alone must be clean");
    assert!(
        !b_seq[0].is_empty(),
        "step 2: a+b with 1 main must report duplicate sharedName on b.finch"
    );
    assert!(
        a_seq[2].is_empty(),
        "step 3: adding second main must isolate a.finch cleanly: {:#?}",
        a_seq[2]
    );
    assert!(
        b_seq[1].is_empty(),
        "step 3: transitioning Directory -> SingleFile MUST clear stale error on b.finch: {:#?}",
        b_seq[1]
    );
    assert!(
        !b_seq[2].is_empty(),
        "step 4: removing second main must re-merge Directory and report duplicate on b.finch"
    );
}

// ---------------------------------------------------------------------------
// 11. Closing a standalone SingleFile clears its diagnostics cleanly
// ---------------------------------------------------------------------------
#[test]
fn matrix_11_did_close_standalone_single_file_clears_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let a_path = tmp.path().join("a.finch");
    let b_path = tmp.path().join("b.finch");

    let a_bad = "func main() { let x: Int = \"bad\" }\n";
    let b_ok = "func main() { print(1) }\n";
    fs::write(&a_path, a_bad).unwrap();
    fs::write(&b_path, b_ok).unwrap();

    let a_uri = path_to_file_uri(&a_path);
    let b_uri = path_to_file_uri(&b_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&a_uri, a_bad),
        did_open_msg(&b_uri, b_ok),
        did_close_msg(&a_uri),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let a_seq = all_diagnostics_for_uri(&frames, &a_uri);
    assert_eq!(
        a_seq.len(),
        2,
        "expected open error + close clear for a.finch"
    );
    assert!(!a_seq[0].is_empty());
    assert!(
        a_seq[1].is_empty(),
        "didClose must clear diagnostics for SingleFile"
    );
}

// ---------------------------------------------------------------------------
// 12. Flat `[package]` `finch.toml` without `src/` skips nested `Cargo.toml`
// ---------------------------------------------------------------------------
#[test]
fn matrix_12_flat_manifest_without_src_skips_nested_cargo_toml() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("helper_rs/src")).unwrap();

    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"flat_app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let main_path = tmp.path().join("main.finch");
    let main_src = "func main() { print(99) }\n";
    fs::write(&main_path, main_src).unwrap();

    fs::write(
        tmp.path().join("helper_rs/Cargo.toml"),
        "[package]\nname = \"helper_rs\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("helper_rs/bad.finch"),
        "invalid {{{ syntax\n",
    )
    .unwrap();

    let main_uri = path_to_file_uri(&main_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&main_uri, main_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&main_uri).is_some_and(Vec::is_empty),
        "flat manifest app must skip nested Cargo.toml dir: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 13. Virtual `[workspace]`-only `finch.toml` is skipped; member scripts stay isolated
// ---------------------------------------------------------------------------
#[test]
fn matrix_13_virtual_workspace_manifest_skipped_for_scripts_dir() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("scripts")).unwrap();

    fs::write(tmp.path().join("finch.toml"), "[workspace]\nmembers = []\n").unwrap();

    let s1_path = tmp.path().join("scripts/s1.finch");
    let s2_path = tmp.path().join("scripts/s2.finch");
    let s1_src = "func util() -> Int { return 1 }\nfunc main() { print(util()) }\n";
    let s2_src = "func util() -> Int { return 2 }\nfunc main() { print(util()) }\n";
    fs::write(&s1_path, s1_src).unwrap();
    fs::write(&s2_path, s2_src).unwrap();

    let s1_uri = path_to_file_uri(&s1_path);
    let s2_uri = path_to_file_uri(&s2_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&s1_uri, s1_src),
        did_open_msg(&s2_uri, s2_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(latest.get(&s1_uri).is_some_and(Vec::is_empty));
    assert!(latest.get(&s2_uri).is_some_and(Vec::is_empty));
}

// ---------------------------------------------------------------------------
// 14. Commented-out `// func main()` does NOT trigger false multi-main split
// ---------------------------------------------------------------------------
#[test]
fn matrix_14_commented_out_func_main_does_not_split_multifile_dir() {
    let tmp = TempDir::new().unwrap();
    let main_path = tmp.path().join("main.finch");
    let helper_path = tmp.path().join("helper.finch");

    let main_src = "func main() { print(magic()) }\n";
    // Contains `func main()` only in comments and a string literal!
    let helper_src = "// func main() {}\nfunc magic() -> Int {\n    let s = \"func main()\"\n    return s.count\n}\n";
    fs::write(&main_path, main_src).unwrap();
    fs::write(&helper_path, helper_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let helper_uri = path_to_file_uri(&helper_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&main_uri, main_src),
        did_open_msg(&helper_uri, helper_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&main_uri).is_some_and(Vec::is_empty),
        "commented-out func main() must NOT split main.finch from helper.finch: {latest:#?}"
    );
    assert!(
        latest.get(&helper_uri).is_some_and(Vec::is_empty),
        "helper.finch must be clean: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 15. `examples/demo.finch` outside `src/` picks up live unsaved edits in `src/lib.finch`
// ---------------------------------------------------------------------------
#[test]
fn matrix_15_outside_src_example_sees_live_unsaved_lib_overlay() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::create_dir_all(tmp.path().join("examples")).unwrap();

    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"live_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let lib_path = tmp.path().join("src/lib.finch");
    let lib_v1 = "pub func answer() -> Int { return 42 }\n";
    let lib_v2 = "pub func answer() -> Int { return 42 }\npub func bonus() -> Int { return 7 }\n";
    fs::write(&lib_path, lib_v1).unwrap();

    let ex_path = tmp.path().join("examples/use_bonus.finch");
    let ex_src = "import live_pkg\nfunc main() { print(live_pkg.bonus()) }\n";
    fs::write(&ex_path, ex_src).unwrap();

    let lib_uri = path_to_file_uri(&lib_path);
    let ex_uri = path_to_file_uri(&ex_path);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        // Open lib.finch and add `bonus()` in memory (unsaved!)
        did_open_msg(&lib_uri, lib_v1),
        did_change_msg(&lib_uri, 2, lib_v2),
        // Open examples/use_bonus.finch which calls unsaved `live_pkg.bonus()`
        did_open_msg(&ex_uri, ex_src),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&ex_uri).is_some_and(Vec::is_empty),
        "examples/use_bonus.finch must see unsaved src/lib.finch overlay: {latest:#?}"
    );
}

// ---------------------------------------------------------------------------
// 16. `import ` module-name completion suggests all 11 stdlib modules + package modules
// ---------------------------------------------------------------------------
#[test]
fn matrix_16_import_module_name_completion() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/pricing")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("src/pricing/rates.finch"),
        "pub func price() -> Int { return 10 }\n",
    )
    .unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let src_all = "import \nfunc main() {}\n";
    let src_prefix = "import st\nfunc main() {}\n";
    fs::write(&main_path, src_all).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let pos_all = find_position_after(src_all, "import ");
    let pos_prefix = find_position_after(src_prefix, "import st");

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&main_uri, src_all),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_all }
        }),
        did_change_msg(&main_uri, 2, src_prefix),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_prefix }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let comp_all: CompletionList =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    let all_labels: Vec<&str> = comp_all.items.iter().map(|i| i.label.as_str()).collect();
    for expected in [
        "io",
        "sync",
        "tasks",
        "streams",
        "time",
        "math",
        "strings",
        "collections",
        "codec",
        "json",
        "toml",
        "asn1",
        "encoding",
        "bytes",
        "mem",
        "iter",
        "bignum",
        "datetime",
        "log",
        "trace",
        "fs",
        "tempfile",
        "connections",
        "watch",
        "hash",
        "crypto",
        "compress",
        "regex",
        "sqlite",
        "http",
        "redis",
        "postgres",
        "pubsub",
        "shop.pricing",
    ] {
        assert!(
            all_labels.contains(&expected),
            "import completion missing `{expected}`; got {all_labels:?}"
        );
    }

    let comp_st: CompletionList =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    let st_labels: Vec<&str> = comp_st.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        st_labels.contains(&"streams") && st_labels.contains(&"strings"),
        "`import st` completion should suggest streams and strings, got {st_labels:?}"
    );
    assert!(
        !st_labels.contains(&"io"),
        "`import st` should filter out non-matching modules like `io`, got {st_labels:?}"
    );
}

// ---------------------------------------------------------------------------
// 17. Untitled / non-filesystem document still works cleanly as SingleDocument
// ---------------------------------------------------------------------------
#[test]
fn matrix_17_untitled_document_works_cleanly() {
    let uri = "untitled:scratch-1.finch";
    let src = "func add(_ a: Int, _ b: Int) -> Int { return a + b }\nfunc main() { print(add(20, 22)) }\n";

    let (status, frames) = drive_lsp(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(uri, src),
        did_close_msg(uri),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let seq = all_diagnostics_for_uri(&frames, uri);
    assert_eq!(seq.len(), 2);
    assert!(seq[0].is_empty());
    assert!(seq[1].is_empty());
}

// ---------------------------------------------------------------------------
// 18. Standalone script outside `src/` imports own package + `[dependencies]` + `[dev-dependencies]`
// ---------------------------------------------------------------------------
#[test]
fn matrix_18_outside_src_script_imports_pkg_and_dev_dependencies() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("dep_helper/src")).unwrap();
    fs::create_dir_all(tmp.path().join("app/src")).unwrap();
    fs::create_dir_all(tmp.path().join("app/examples")).unwrap();

    fs::write(
        tmp.path().join("dep_helper/finch.toml"),
        "[package]\nname = \"dep_helper\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("dep_helper/src/lib.finch"),
        "pub func factor() -> Int { return 3 }\n",
    )
    .unwrap();

    fs::write(
        tmp.path().join("app/finch.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dev-dependencies]\ndep_helper = { path = \"../dep_helper\" }\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("app/src/lib.finch"),
        "pub func base() -> Int { return 14 }\n",
    )
    .unwrap();
    // Dual bin/lib package: src/main.finch also exists and MUST NOT collide with examples/demo.finch!
    fs::write(
        tmp.path().join("app/src/main.finch"),
        "import app\nfunc main() { print(app.base()) }\n",
    )
    .unwrap();

    let demo_path = tmp.path().join("app/examples/demo.finch");
    let demo_src = "import app\nimport dep_helper\n\nfunc main() {\n    print(app.base() * dep_helper.factor())\n}\n";
    fs::write(&demo_path, demo_src).unwrap();

    let demo_uri = path_to_file_uri(&demo_path);
    let pos_factor = find_position(demo_src, "factor()");

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&demo_uri, demo_src),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": demo_uri }, "position": pos_factor }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_diagnostics_by_uri(&frames);
    assert!(
        latest.get(&demo_uri).is_some_and(Vec::is_empty),
        "examples/demo.finch importing app + dev-dependency must have 0 diagnostics: {latest:#?}"
    );

    let def_loc: Location =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(
        def_loc.uri.ends_with("/dep_helper/src/lib.finch"),
        "goto-def on dep_helper.factor() must jump to dep_helper/src/lib.finch, got {}",
        def_loc.uri
    );
}
#[path = "project_discovery_matrix/lint_actions.rs"]
mod lint_actions;
#[path = "project_discovery_matrix/test_support.rs"]
mod test_support;
