#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::thread;

use finch_lsp::position::{path_to_file_uri, utf16_pos_to_byte_offset_str};
use finch_lsp::protocol::{
    CompletionList, DocumentSymbol, Hover, Location, Position, PublishDiagnosticsParams,
};
use finch_lsp::transport::write_frame;
use finch_lsp::{ExitStatus, Server};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace repo root")
        .to_path_buf()
}

fn collect_finch_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !name.starts_with('.') && name != "target" {
                collect_finch_files(&path, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("finch") {
            out.push(path);
        }
    }
}

fn single_slash_file_uri(path: &Path) -> String {
    let triple = path_to_file_uri(path);
    let stripped = triple
        .strip_prefix("file://")
        .expect("path_to_file_uri starts with file://");
    format!("file:{stripped}")
}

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

fn latest_compiler_diagnostics_by_uri(
    frames: &[Value],
) -> BTreeMap<String, Vec<finch_lsp::protocol::Diagnostic>> {
    let mut map = BTreeMap::new();
    for frame in frames {
        if frame.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && let Ok(params) =
                serde_json::from_value::<PublishDiagnosticsParams>(frame["params"].clone())
        {
            // These tests compare the complete corpus with compiler checks.
            // Library code may have separate style suggestions in the editor.
            let diagnostics = params
                .diagnostics
                .into_iter()
                .filter(|d| {
                    if d.source.as_deref() != Some("finch-lint") {
                        return true;
                    }
                    assert_eq!(d.severity, Some(2));
                    assert!(
                        d.code
                            .as_ref()
                            .is_some_and(|code| finch_lint::LintCode::parse(code).is_some())
                    );
                    false
                })
                .collect();
            map.insert(params.uri, diagnostics);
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

/// Test 1: Open EVERY `.finch` file across `examples/**` and `stdlib/**` simultaneously
/// in a single long-lived `Server` session initialized with `workspaceFolders = [repo_root]`
/// (exact RustRover / VS Code setup when opening the Finch repo root).
/// Every single file MUST produce 0 compiler diagnostics!
#[test]
fn e2e_every_repo_finch_file_zero_compiler_diagnostics_in_one_session() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_finch_files(&root.join("examples"), &mut files);
    collect_finch_files(&root.join("stdlib"), &mut files);

    assert!(
        files.len() >= 25,
        "expected >= 25 .finch files under examples/ and stdlib/, found {}",
        files.len()
    );

    let mut msgs = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{
                    "uri": path_to_file_uri(&root),
                    "name": "finch-lang"
                }]
            }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    ];

    let mut opened_uris: Vec<(PathBuf, String)> = Vec::new();
    for path in &files {
        let uri = path_to_file_uri(path);
        let text = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        msgs.push(json!({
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
        }));
        opened_uris.push((path.clone(), uri));
    }

    msgs.push(json!({"jsonrpc": "2.0", "id": 999, "method": "shutdown", "params": null}));
    msgs.push(json!({"jsonrpc": "2.0", "method": "exit", "params": null}));

    let (status, frames) = drive_lsp(&msgs);
    assert_eq!(status, ExitStatus::Clean);

    let latest = latest_compiler_diagnostics_by_uri(&frames);

    let mut failures = Vec::new();
    for (path, uri) in &opened_uris {
        let rel = path.strip_prefix(&root).unwrap_or(path);
        match latest.get(uri) {
            None => {
                failures.push(format!(
                    "{}: missing publishDiagnostics notification",
                    rel.display()
                ));
            }
            Some(diags) if !diags.is_empty() => {
                let summary: Vec<String> = diags
                    .iter()
                    .map(|d| {
                        format!(
                            "  [{:?}] L{}:{} {}",
                            d.code.as_deref().unwrap_or(""),
                            d.range.start.line + 1,
                            d.range.start.character + 1,
                            d.message
                        )
                    })
                    .collect();
                failures.push(format!(
                    "{} ({} diagnostics):\n{}",
                    rel.display(),
                    diags.len(),
                    summary.join("\n")
                ));
            }
            Some(_) => {}
        }
    }

    assert!(
        failures.is_empty(),
        "expected 0 compiler diagnostics across all {} repo .finch files, but {} failed:\n\n{}",
        opened_uris.len(),
        failures.len(),
        failures.join("\n\n")
    );
}

/// Test 2: Exact RustRover regression test for `examples/kv_network_server.finch` across
/// `workspaceFolders = [examples]`, `workspaceFolders = []` (`rootUri: null`), and
/// JetBrains single-slash `file:/...` URI, verifying 0 compiler diagnostics, `documentSymbol`,
/// `hover`, `definition`, and dot-completion.
#[test]
fn e2e_kv_network_server_all_workspace_configs_and_rich_features() {
    let root = repo_root();
    let examples_dir = root.join("examples");
    let kv_path = examples_dir.join("kv_network_server.finch");
    let http_path = examples_dir.join("http_json_microservice.finch");
    let kv_src = fs::read_to_string(&kv_path).expect("read kv_network_server.finch");
    let http_src = fs::read_to_string(&http_path).expect("read http_json_microservice.finch");

    let cases: Vec<(&str, Value, bool)> = vec![
        (
            "examples_dir_triple_slash",
            json!({
                "workspaceFolders": [{ "uri": path_to_file_uri(&examples_dir), "name": "examples" }]
            }),
            false,
        ),
        (
            "no_workspace_null_root",
            json!({ "rootUri": null, "workspaceFolders": [] }),
            false,
        ),
        (
            "jetbrains_single_slash_repo_root",
            json!({
                "workspaceFolders": [{ "uri": single_slash_file_uri(&root), "name": "finch-lang" }]
            }),
            true,
        ),
    ];

    for (label, init_params, use_single_slash) in cases {
        let kv_uri = if use_single_slash {
            single_slash_file_uri(&kv_path)
        } else {
            path_to_file_uri(&kv_path)
        };
        let http_uri = if use_single_slash {
            single_slash_file_uri(&http_path)
        } else {
            path_to_file_uri(&http_path)
        };

        let pos_client_decl = find_position(&kv_src, "runPipelinedDuplexClient(port: Int");
        let pos_kv_store_decl = find_position(&kv_src, "KvStore {");
        let pos_reader_call = find_position(&kv_src, "readPipelinedResponses(reader, count: 6)");
        let expected_reader_line = find_position(&kv_src, "func readPipelinedResponses(").line;

        // Edited version for dot-completion on `replies.` and `self.`
        let editing_replies_src = kv_src.replace(
            "replies = replies.appending(reader.readLine()?)",
            "replies = replies.",
        );
        let pos_replies_dot = find_position_after(&editing_replies_src, "replies = replies.");

        let editing_self_src = kv_src.replace("return self.values[key]", "return self.");
        let pos_self_dot = find_position_after(&editing_self_src, "return self.");

        let (status, frames) = drive_lsp(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params}),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            // Open BOTH colliding standalone examples simultaneously!
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": kv_uri,
                        "languageId": "finch",
                        "version": 1,
                        "text": kv_src
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": http_uri,
                        "languageId": "finch",
                        "version": 1,
                        "text": http_src
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "textDocument/documentSymbol",
                "params": { "textDocument": { "uri": kv_uri } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "textDocument/hover",
                "params": { "textDocument": { "uri": kv_uri }, "position": pos_client_decl }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "textDocument/hover",
                "params": { "textDocument": { "uri": kv_uri }, "position": pos_kv_store_decl }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "textDocument/definition",
                "params": { "textDocument": { "uri": kv_uri }, "position": pos_reader_call }
            }),
            // Dot-completion on `replies.`
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": kv_uri, "version": 2 },
                    "contentChanges": [{ "text": editing_replies_src }]
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "textDocument/completion",
                "params": { "textDocument": { "uri": kv_uri }, "position": pos_replies_dot }
            }),
            // Dot-completion on `self.`
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": kv_uri, "version": 3 },
                    "contentChanges": [{ "text": editing_self_src }]
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "textDocument/completion",
                "params": { "textDocument": { "uri": kv_uri }, "position": pos_self_dot }
            }),
            json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
            json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
        ]);
        assert_eq!(status, ExitStatus::Clean);

        // Verify initial didOpen diagnostics for BOTH files were 0!
        let kv_open_diag = frames
            .iter()
            .filter(|f| {
                f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            })
            .filter_map(|f| {
                serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
            })
            .find(|p| p.uri == kv_uri)
            .unwrap_or_else(|| panic!("({label}) missing publishDiagnostics for {kv_uri}"));
        assert!(
            kv_open_diag.diagnostics.is_empty(),
            "({label}) expected 0 compiler diagnostics on kv_network_server.finch, got: {:#?}",
            kv_open_diag.diagnostics
        );

        let http_open_diag = frames
            .iter()
            .filter(|f| {
                f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            })
            .filter_map(|f| {
                serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
            })
            .find(|p| p.uri == http_uri)
            .unwrap_or_else(|| panic!("({label}) missing publishDiagnostics for {http_uri}"));
        assert!(
            http_open_diag.diagnostics.is_empty(),
            "({label}) expected 0 compiler diagnostics on http_json_microservice.finch, got: {:#?}",
            http_open_diag.diagnostics
        );

        // Check both top-level functions and nominal types.
        let syms: Vec<DocumentSymbol> =
            serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
        let sym_names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        for expected in [
            "readPipelinedResponses",
            "runPipelinedDuplexClient",
            "StoreStats",
            "KvStore",
            "main",
        ] {
            assert!(
                sym_names.contains(&expected),
                "({label}) missing documentSymbol `{expected}` in {sym_names:?}"
            );
        }

        // Hover on `runPipelinedDuplexClient` & `KvStore`
        let h_client: Hover =
            serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
        assert!(
            h_client
                .contents
                .value
                .contains("func runPipelinedDuplexClient"),
            "({label}) unexpected runPipelinedDuplexClient hover: {}",
            h_client.contents.value
        );

        let h_kv: Hover =
            serde_json::from_value(find_response(&frames, 12)["result"].clone()).unwrap();
        assert!(
            h_kv.contents.value.contains("class KvStore"),
            "({label}) unexpected KvStore hover: {}",
            h_kv.contents.value
        );

        // Go-to-definition on the parallel reader call resolves in this example.
        let def_loc: Location =
            serde_json::from_value(find_response(&frames, 13)["result"].clone()).unwrap();
        assert_eq!(
            def_loc.uri, kv_uri,
            "({label}) definition should jump to kv_network_server.finch"
        );
        assert_eq!(
            def_loc.range.start.line, expected_reader_line,
            "({label}) expected line {}, got {}",
            expected_reader_line, def_loc.range.start.line
        );

        // Dot-completion on `replies.` (`[String]`)
        let comp_replies: CompletionList =
            serde_json::from_value(find_response(&frames, 20)["result"].clone()).unwrap();
        let reply_labels: Vec<&str> = comp_replies
            .items
            .iter()
            .map(|i| i.label.as_str())
            .collect();
        assert!(
            reply_labels.contains(&"count")
                && reply_labels.iter().any(|l| l.starts_with("sorted(")),
            "({label}) expected count & sorted(...) on replies., got {reply_labels:?}"
        );

        // Dot-completion on `self.` (`KvStore`)
        let comp_self: CompletionList =
            serde_json::from_value(find_response(&frames, 21)["result"].clone()).unwrap();
        let self_labels: Vec<&str> = comp_self.items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            self_labels.contains(&"values")
                && self_labels.contains(&"tags")
                && self_labels.contains(&"auditLog"),
            "({label}) expected KvStore fields on self., got {self_labels:?}"
        );
    }
}

/// Test 3: Open all `stdlib/**/*.finch` files with `workspaceFolders = [repo_root]` and
/// `workspaceFolders = [stdlib_dir]` -> assert 0 compiler diagnostics and non-empty `documentSymbol`
/// on every single stdlib file!
#[test]
fn e2e_all_stdlib_files_zero_compiler_diagnostics_and_document_symbols() {
    let root = repo_root();
    let stdlib_dir = root.join("stdlib");
    let mut stdlib_files = Vec::new();
    collect_finch_files(&stdlib_dir, &mut stdlib_files);

    assert!(
        stdlib_files.len() >= 34,
        "expected >= 34 stdlib .finch files, found {}",
        stdlib_files.len()
    );

    // A session checks one file at a time, so half of the files go to each. The test
    // above has all files open in one session.
    let session = |ws_label: &str, ws_dir: &Path, files: &[PathBuf]| {
        let mut msgs = vec![
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "workspaceFolders": [{ "uri": path_to_file_uri(ws_dir), "name": ws_label }]
                }
            }),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ];

        let mut sym_req_ids = Vec::new();
        for (idx, path) in files.iter().enumerate() {
            let uri = path_to_file_uri(path);
            let text = fs::read_to_string(path).unwrap();
            msgs.push(json!({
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
            }));
            let req_id = 100 + idx as i64;
            msgs.push(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "textDocument/documentSymbol",
                "params": { "textDocument": { "uri": uri } }
            }));
            sym_req_ids.push((path.clone(), uri, req_id));
        }

        msgs.push(json!({"jsonrpc": "2.0", "id": 999, "method": "shutdown", "params": null}));
        msgs.push(json!({"jsonrpc": "2.0", "method": "exit", "params": null}));

        let (status, frames) = drive_lsp(&msgs);
        assert_eq!(status, ExitStatus::Clean);

        let latest = latest_compiler_diagnostics_by_uri(&frames);
        for (path, uri, req_id) in &sym_req_ids {
            let rel = path.strip_prefix(&root).unwrap_or(path);
            let diags = latest.get(uri).unwrap_or_else(|| {
                panic!(
                    "({ws_label}) missing publishDiagnostics for {}",
                    rel.display()
                )
            });
            assert!(
                diags.is_empty(),
                "({ws_label}) expected 0 compiler diagnostics on {}, got: {:#?}",
                rel.display(),
                diags
            );

            let syms: Vec<DocumentSymbol> =
                serde_json::from_value(find_response(&frames, *req_id)["result"].clone()).unwrap();
            assert!(
                !syms.is_empty(),
                "({ws_label}) expected non-empty documentSymbol on {}",
                rel.display()
            );
        }
    };
    let (session, root, stdlib_dir) = (&session, &root, &stdlib_dir);
    thread::scope(|scope| {
        for half in stdlib_files.chunks(stdlib_files.len().div_ceil(2)) {
            scope.spawn(move || session("repo_root", root, half));
            scope.spawn(move || session("stdlib_dir", stdlib_dir, half));
        }
    });
}
