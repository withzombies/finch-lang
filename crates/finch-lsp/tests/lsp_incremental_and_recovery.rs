#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Cursor;

use finch_lsp::position::{path_to_file_uri, utf16_pos_to_byte_offset_str};
use finch_lsp::protocol::{
    CompletionList, Hover, Location, NotificationMessage, Position, PublishDiagnosticsParams,
    Range, RequestId, RequestMessage, error_codes,
};
use finch_lsp::transport::write_frame;
use finch_lsp::{ExitStatus, Server};
use serde_json::{Value, json};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Reusable JSON-RPC Test Harness & Framed Stream Helpers
// ---------------------------------------------------------------------------

struct LspHarness {
    server: Server,
    next_id: i64,
}

impl LspHarness {
    fn new(root_uri: Option<String>) -> Self {
        let mut h = Self {
            server: Server::new(),
            next_id: 1,
        };
        let params = match root_uri {
            Some(uri) => json!({ "rootUri": uri, "capabilities": {} }),
            None => json!({ "capabilities": {} }),
        };
        let resp = h.request("initialize", params);
        assert!(resp.error.is_none(), "initialize failed: {:?}", resp.error);
        h.notify("initialized", json!({}));
        h
    }

    fn request(&mut self, method: &str, params: Value) -> finch_lsp::protocol::ResponseMessage {
        let id = RequestId::Int(self.next_id);
        self.next_id += 1;
        self.server.handle_request(RequestMessage {
            id,
            method: method.to_string(),
            params,
        })
    }

    fn notify(&mut self, method: &str, params: Value) -> Vec<PublishDiagnosticsParams> {
        let out = self.server.handle_notification(NotificationMessage {
            method: method.to_string(),
            params,
        });
        out.into_iter()
            .filter(|n| n.method == "textDocument/publishDiagnostics")
            .map(|n| serde_json::from_value(n.params).unwrap())
            .collect()
    }

    fn open(&mut self, uri: &str, text: &str) -> Vec<PublishDiagnosticsParams> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": text
                }
            }),
        )
    }

    fn change_full(
        &mut self,
        uri: &str,
        version: i32,
        text: &str,
    ) -> Vec<PublishDiagnosticsParams> {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }]
            }),
        )
    }

    fn change_incremental(
        &mut self,
        uri: &str,
        version: i32,
        changes: Vec<(Range, &str)>,
    ) -> Vec<PublishDiagnosticsParams> {
        let content_changes: Vec<Value> = changes
            .into_iter()
            .map(|(range, text)| json!({ "range": range, "text": text }))
            .collect();
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": content_changes
            }),
        )
    }

    fn save(&mut self, uri: &str, text: Option<&str>) -> Vec<PublishDiagnosticsParams> {
        let mut params = json!({ "textDocument": { "uri": uri } });
        if let Some(t) = text {
            params["text"] = json!(t);
        }
        self.notify("textDocument/didSave", params)
    }

    fn close(&mut self, uri: &str) -> Vec<PublishDiagnosticsParams> {
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
    }

    fn hover(&mut self, uri: &str, pos: Position) -> Option<Hover> {
        let resp = self.request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(resp.error.is_none(), "hover error: {:?}", resp.error);
        let val = resp.result.unwrap();
        if val.is_null() {
            None
        } else {
            Some(serde_json::from_value(val).unwrap())
        }
    }

    fn definition(&mut self, uri: &str, pos: Position) -> Option<Location> {
        let resp = self.request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(resp.error.is_none(), "definition error: {:?}", resp.error);
        let val = resp.result.unwrap();
        if val.is_null() {
            None
        } else {
            Some(serde_json::from_value(val).unwrap())
        }
    }

    fn completion(&mut self, uri: &str, pos: Position) -> CompletionList {
        let resp = self.request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(resp.error.is_none(), "completion error: {:?}", resp.error);
        serde_json::from_value(resp.result.unwrap()).unwrap()
    }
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

fn find_pos(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found"));
    byte_to_pos(source, byte_off)
}

fn find_pos_after(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found"))
        + needle.len();
    byte_to_pos(source, byte_off)
}

fn find_range(source: &str, needle: &str) -> Range {
    let start = find_pos(source, needle);
    let end = find_pos_after(source, needle);
    Range::new(start, end)
}

fn diags_for<'a>(
    notifs: &'a [PublishDiagnosticsParams],
    uri: &str,
) -> &'a [finch_lsp::protocol::Diagnostic] {
    notifs
        .iter()
        .find(|p| p.uri == uri)
        .map(|p| p.diagnostics.as_slice())
        .unwrap_or(&[])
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

fn drive_raw_bytes(raw_input: Vec<u8>) -> (ExitStatus, Vec<Value>) {
    let mut reader = Cursor::new(raw_input);
    let mut output = Vec::new();
    let mut server = Server::new();
    let status = server.run(&mut reader, &mut output);
    (status, parse_output_frames(&output))
}

fn drive_frames(messages: &[Value]) -> (ExitStatus, Vec<Value>) {
    let mut buf = Vec::new();
    for m in messages {
        write_frame(&mut buf, m).unwrap();
    }
    drive_raw_bytes(buf)
}

fn push_raw_frame(buf: &mut Vec<u8>, raw_body: &[u8]) {
    use std::io::Write;
    write!(buf, "Content-Length: {}\r\n\r\n", raw_body.len()).unwrap();
    buf.extend_from_slice(raw_body);
}

// ===========================================================================
// SECTION A: INCREMENTAL UTF-16 `didChange` EDITS
// ===========================================================================

#[test]
fn incremental_utf16_two_byte_accented_chars() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("accents.finch");
    let src = "func greet() -> Int {\n    let msg = \"café\"; let count = 1\n    return count\n}\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let diags = h.open(&uri, src);
    assert!(diags_for(&diags, &uri).is_empty());

    // Replace `café` -> `résumé` (both contain 2-byte UTF-8 / 1 UTF-16 code unit chars)
    let r = find_range(src, "café");
    let d2 = h.change_incremental(&uri, 2, vec![(r, "résumé")]);
    assert!(diags_for(&d2, &uri).is_empty());

    let updated = src.replace("café", "résumé");
    let count_pos = find_pos(&updated, "count = 1");
    let hov = h
        .hover(&uri, count_pos)
        .expect("hover on count after 2-byte edit");
    assert!(hov.contents.value.contains("let count: Int"));

    // Introduce type error on same line after `résumé` and check diagnostic UTF-16 column!
    let r_num = find_range(&updated, "1\n");
    let d3 = h.change_incremental(
        &uri,
        3,
        vec![(
            Range::new(
                r_num.start,
                Position::new(r_num.start.line, r_num.start.character + 1),
            ),
            "\"bad\"",
        )],
    );
    let err_diags = diags_for(&d3, &uri);
    assert!(!err_diags.is_empty(), "expected type mismatch error");
    assert_eq!(err_diags[0].range.start.line, 2); // `return count` returns String instead of Int
}

#[test]
fn incremental_utf16_three_byte_cjk_and_symbols() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cjk.finch");
    let src = "func cjk() -> Int {\n    let tag = \"✓日本語\"; let num = 42\n    return num\n}\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Replace `✓日本語` (4 UTF-16 units, 12 UTF-8 bytes) with `€東京` (3 UTF-16 units, 9 UTF-8 bytes)
    let r = find_range(src, "✓日本語");
    let d2 = h.change_incremental(&uri, 2, vec![(r, "€東京")]);
    assert!(diags_for(&d2, &uri).is_empty());

    let updated = src.replace("✓日本語", "€東京");
    let num_use = find_pos(&updated, "return num");
    let num_use = Position::new(num_use.line, num_use.character + "return ".len() as u32);
    let def = h.definition(&uri, num_use).expect("definition of num");
    assert_eq!(def.range.start, find_pos(&updated, "num = 42"));
}

#[test]
fn incremental_utf16_four_byte_surrogate_pairs_emoji() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("emoji.finch");
    let src =
        "func bird() -> Int {\n    let icon = \"🐦🦀\"; let score = 10\n    return score\n}\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Insert `🚀` (2 UTF-16 code units, 4 UTF-8 bytes) right between `🐦` and `🦀`
    let after_bird = find_pos_after(src, "🐦");
    let d2 = h.change_incremental(&uri, 2, vec![(Range::new(after_bird, after_bird), "🚀")]);
    assert!(diags_for(&d2, &uri).is_empty());

    let updated =
        "func bird() -> Int {\n    let icon = \"🐦🚀🦀\"; let score = 10\n    return score\n}\n";
    let score_decl = find_pos(updated, "score = 10");
    // UTF-16 column check: `    let icon = "` (16) + 3*2 (6) + `"; let ` (7) = 29
    assert_eq!(score_decl, Position::new(1, 29));

    let hov = h
        .hover(&uri, score_decl)
        .expect("hover on score after surrogate pair insert");
    assert!(hov.contents.value.contains("let score: Int"));

    // Delete `🚀` back out via exact UTF-16 range
    let rocket_range = find_range(updated, "🚀");
    assert_eq!(rocket_range.end.character - rocket_range.start.character, 2);
    let d3 = h.change_incremental(&uri, 3, vec![(rocket_range, "")]);
    assert!(diags_for(&d3, &uri).is_empty());

    // Now break `score` on line 1 after the emojis (`let score = unknownVar`) and verify diagnostic UTF-16 column!
    let ten_range = find_range(src, "10");
    let d4 = h.change_incremental(&uri, 4, vec![(ten_range, "missingSym")]);
    let errs = diags_for(&d4, &uri);
    assert!(!errs.is_empty(), "expected unresolved symbol diagnostic");
    let broken = src.replace("10", "missingSym");
    let expected_col = find_pos(&broken, "missingSym").character;
    assert_eq!(
        errs[0].range.start.character, expected_col,
        "diagnostic UTF-16 column after surrogate pairs mismatch: {:?}",
        errs[0].range
    );
}

#[test]
fn incremental_utf16_zwj_emoji_family_cluster() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("zwj.finch");
    // `👨‍👩‍👧‍👦` is 4 astral emojis (2 UTF-16 each = 8) + 3 ZWJ scalars (1 UTF-16 each = 3) = 11 UTF-16 code units, 25 UTF-8 bytes!
    let family = "👨\u{200D}👩\u{200D}👧\u{200D}👦";
    assert_eq!(family.encode_utf16().count(), 11);
    assert_eq!(family.len(), 25);

    let src = format!(
        "func home() -> Int {{\n    let fam = \"{family}\"; let members = 4\n    return members\n}}\n"
    );
    fs::write(&path, &src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, &src), &uri).is_empty());

    // Hover on `members` AFTER the 25-byte / 11-UTF-16-unit ZWJ cluster on the same line
    let mem_pos = find_pos(&src, "members = 4");
    let hov = h
        .hover(&uri, mem_pos)
        .expect("hover after ZWJ family cluster");
    assert!(hov.contents.value.contains("let members: Int"));

    // Replace `4` with `nope` to trigger an error right after the ZWJ cluster
    let r_four = find_range(&src, "4");
    let d2 = h.change_incremental(&uri, 2, vec![(r_four, "nope")]);
    let errs = diags_for(&d2, &uri);
    assert!(!errs.is_empty());
    let broken = src.replace("4", "nope");
    assert_eq!(errs[0].range.start, find_pos(&broken, "nope"));
}

#[test]
fn incremental_crlf_line_endings() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("crlf.finch");
    let src = "func add(_ a: Int, _ b: Int) -> Int {\r\n    return a + b\r\n}\r\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Edit `a + b` -> `a * b + 1` on CRLF line 1
    let r = find_range(src, "a + b");
    let d2 = h.change_incremental(&uri, 2, vec![(r, "a * b + 1")]);
    assert!(diags_for(&d2, &uri).is_empty());

    let updated = src.replace("a + b", "a * b + 1");
    let hov = h
        .hover(&uri, find_pos(&updated, "b + 1"))
        .expect("hover on CRLF line");
    assert!(hov.contents.value.contains("b: Int"));
}

#[test]
fn incremental_lf_and_mixed_line_endings() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("mixed.finch");
    let src = "func f() -> Int {\r\n    let x = 1\n    let y = 2\r\n    return x + y\n}\r\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Edit line 1 (LF) and line 2 (CRLF)
    let r1 = find_range(src, "let x = 1");
    let d2 = h.change_incremental(&uri, 2, vec![(r1, "let x = 10")]);
    assert!(diags_for(&d2, &uri).is_empty());

    let after1 = src.replace("let x = 1", "let x = 10");
    let r2 = find_range(&after1, "let y = 2");
    let d3 = h.change_incremental(&uri, 3, vec![(r2, "let y = 20")]);
    assert!(diags_for(&d3, &uri).is_empty());

    let after2 = after1.replace("let y = 2", "let y = 20");
    let hov = h
        .hover(&uri, find_pos(&after2, "y\n}"))
        .expect("hover on y");
    assert!(hov.contents.value.contains("let y: Int"));
}

#[test]
fn incremental_multiline_range_replacement() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("multiline.finch");
    let src = r#"func compute(_ n: Int) -> Int {
    let a = n + 1
    let b = a + 2
    let c = b + 3
    return c
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Collapse lines 1..5 into a single-line return
    let body_range = Range::new(Position::new(1, 0), Position::new(5, 0));
    let d2 = h.change_incremental(&uri, 2, vec![(body_range, "    return n * 2\n")]);
    assert!(diags_for(&d2, &uri).is_empty());

    // Expand back into a multi-line body
    let one_line = Range::new(Position::new(1, 0), Position::new(2, 0));
    let d3 = h.change_incremental(
        &uri,
        3,
        vec![(
            one_line,
            "    let doubled = n * 2\n    return doubled + 1\n",
        )],
    );
    assert!(diags_for(&d3, &uri).is_empty());

    let hov = h
        .hover(&uri, Position::new(2, 11))
        .expect("hover on doubled");
    assert!(hov.contents.value.contains("let doubled: Int"));
}

#[test]
fn incremental_eof_trailing_newline_insert_and_delete() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("eof_nl.finch");
    let src = "func main() { print(1) }";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Insert trailing newline at EOF
    let eof = Position::new(0, src.len() as u32);
    let d2 = h.change_incremental(&uri, 2, vec![(Range::new(eof, eof), "\n")]);
    assert!(diags_for(&d2, &uri).is_empty());

    // Insert another line after trailing newline
    let d3 = h.change_incremental(
        &uri,
        3,
        vec![(
            Range::new(Position::new(1, 0), Position::new(1, 0)),
            "func extra() -> Int { return 2 }\n",
        )],
    );
    assert!(diags_for(&d3, &uri).is_empty());

    // Delete the trailing newline at EOF
    let d4 = h.change_incremental(
        &uri,
        4,
        vec![(Range::new(Position::new(1, 32), Position::new(2, 0)), "")],
    );
    assert!(diags_for(&d4, &uri).is_empty());

    let hov = h.hover(&uri, Position::new(1, 5)).expect("hover on extra");
    assert!(hov.contents.value.contains("func extra() -> Int"));
}

#[test]
fn incremental_multiple_batched_content_changes_in_single_did_change() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("batched.finch");
    let src = "func f() -> Int {\n    let a = 1\n    return a\n}\n";
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, src), &uri).is_empty());

    // Three sequential edits in ONE `didChange` notification:
    // 1. Rename `let a = 1` -> `let alpha = 10`
    // 2. Rename `return a` -> `return alpha`
    // 3. Append `+ 5` after `return alpha`
    let d2 = h.change_incremental(
        &uri,
        2,
        vec![
            (
                Range::new(Position::new(1, 8), Position::new(1, 13)),
                "alpha = 10",
            ),
            (
                Range::new(Position::new(2, 11), Position::new(2, 12)),
                "alpha",
            ),
            (
                Range::new(Position::new(2, 16), Position::new(2, 16)),
                " + 5",
            ),
        ],
    );
    assert!(
        diags_for(&d2, &uri).is_empty(),
        "batched incremental edits should produce valid code, got: {d2:#?}"
    );

    let hov = h.hover(&uri, Position::new(2, 12)).expect("hover on alpha");
    assert!(hov.contents.value.contains("let alpha: Int"));
}

#[test]
fn incremental_did_change_unopened_uri_and_oob_clamping() {
    let mut h = LspHarness::new(None);
    let uri = "file:///tmp/never_opened_virtual.finch";

    // `didChange` on a URI that never received `didOpen` must be tolerated gracefully
    let d1 = h.change_full(uri, 1, "func ok() -> Int { return 1 }\n");
    assert!(diags_for(&d1, uri).is_empty());

    // OOB range and inverted range must clamp without panicking
    let _ = h.change_incremental(
        uri,
        2,
        vec![
            (
                Range::new(Position::new(500, 999), Position::new(999, 999)),
                "\n// safe\n",
            ),
            (Range::new(Position::new(10, 50), Position::new(0, 0)), ""),
        ],
    );
    let hov = h.hover(uri, Position::new(0, 5));
    assert!(hov.is_some());
}

// ===========================================================================
// SECTION B: LIVE ERROR-TO-FIX-TO-ERROR CYCLES & `last_good` CACHE
// ===========================================================================

#[test]
fn recovery_open_valid_break_mid_expr_then_fix_clears_diags() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cycle.finch");
    let valid = r#"struct Item {
    pub let price: Int
}

func total(_ item: Item) -> Int {
    let base = item.price
    return base
}
"#;
    fs::write(&path, valid).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, valid), &uri).is_empty());

    // Break syntax mid-expression (`let x = `)
    let broken = r#"struct Item {
    pub let price: Int
}

func total(_ item: Item) -> Int {
    let base = item.price
    let x = 
    return base
}
"#;
    let d_broken = h.change_full(&uri, 2, broken);
    assert!(
        !diags_for(&d_broken, &uri).is_empty(),
        "expected syntax error diagnostic on `let x = `"
    );

    // Even while broken, hover on valid `Item` declaration and completion at `let x = ` still work!
    let hov_struct = h.hover(&uri, find_pos(broken, "Item {"));
    assert!(
        hov_struct
            .as_ref()
            .is_some_and(|hv| hv.contents.value.contains("struct Item")),
        "hover on valid struct declaration should still work when body has syntax error"
    );
    let comp = h.completion(&uri, find_pos_after(broken, "let x = "));
    let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"base") || labels.contains(&"item"),
        "completion during syntax error should surface locals via partial AST or last_good: {labels:?}"
    );

    // Fix syntax -> diagnostics MUST clear to `[]`!
    let d_fixed = h.change_full(&uri, 3, valid);
    assert!(
        diags_for(&d_fixed, &uri).is_empty(),
        "expected cleared diagnostics after fix, got: {d_fixed:#?}"
    );
}

#[test]
fn recovery_repeated_error_fix_error_fix_cycle() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("multi_cycle.finch");
    let v1_ok = "func f() -> Int { return 1 }\n";
    let v2_type_err = "func f() -> Int { return \"nope\" }\n";
    let v3_syntax_err = "func f() -> Int { return + }\n";
    let v4_ok = "func f() -> Int { return 2 }\n";
    let v5_unresolved = "func f() -> Int { return unknownVar }\n";
    let v6_ok = "func f() -> Int { return 3 }\n";

    fs::write(&path, v1_ok).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));

    assert!(diags_for(&h.open(&uri, v1_ok), &uri).is_empty());
    assert!(!diags_for(&h.change_full(&uri, 2, v2_type_err), &uri).is_empty());
    assert!(!diags_for(&h.change_full(&uri, 3, v3_syntax_err), &uri).is_empty());
    assert!(diags_for(&h.change_full(&uri, 4, v4_ok), &uri).is_empty());
    assert!(!diags_for(&h.change_full(&uri, 5, v5_unresolved), &uri).is_empty());
    assert!(diags_for(&h.change_full(&uri, 6, v6_ok), &uri).is_empty());
}

#[test]
fn recovery_last_good_dot_completion_when_body_broken() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("last_good_dot.finch");
    let valid = r#"struct Account {
    pub let balance: Int
    pub let owner: String
}

func inspect() {
    let acc = Account(balance: 100, owner: "Ada")
    print(acc.balance)
}
"#;
    fs::write(&path, valid).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, valid), &uri).is_empty());

    // Severely break syntax on line below `acc.`
    let broken = r#"struct Account {
    pub let balance: Int
    pub let owner: String
}

func inspect() {
    let acc = Account(balance: 100, owner: "Ada")
    let x = acc.
    let broken = ((((
}
"#;
    let _ = h.change_full(&uri, 2, broken);

    let comp = h.completion(&uri, find_pos_after(broken, "let x = acc."));
    let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"balance") && labels.contains(&"owner"),
        "expected last_good dot completion on `acc.`, got: {labels:?}"
    );
}

#[test]
fn recovery_last_good_identifier_completion_when_body_broken() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("last_good_ident.finch");
    let valid = r#"func calculate(_ seed: Int) -> Int {
    let multiplier = seed * 2
    let bonus = 10
    return multiplier + bonus
}
"#;
    fs::write(&path, valid).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(diags_for(&h.open(&uri, valid), &uri).is_empty());

    // Break body syntax badly
    let broken = r#"func calculate(_ seed: Int) -> Int {
    let multiplier = seed * 2
    let bonus = 10
    let y = mul
    func (( broken
}
"#;
    let _ = h.change_full(&uri, 2, broken);

    let comp = h.completion(&uri, find_pos_after(broken, "let y = mul"));
    let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels.contains(&"multiplier"),
        "expected `multiplier` from last_good cache during broken parse, got: {labels:?}"
    );
}

#[test]
fn recovery_multifile_break_signature_in_a_triggers_b_diag_didclose_reverts() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"twomod\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let a_path = tmp.path().join("src/a.finch");
    let a_disk = "pub func compute(_ n: Int) -> Int {\n    return n + 1\n}\n";
    fs::write(&a_path, a_disk).unwrap();

    let b_path = tmp.path().join("src/b.finch");
    let b_disk = "func main() {\n    let res: Int = compute(41)\n    print(res)\n}\n";
    fs::write(&b_path, b_disk).unwrap();

    let a_uri = path_to_file_uri(&a_path);
    let b_uri = path_to_file_uri(&b_path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let d_open_a = h.open(&a_uri, a_disk);
    assert!(diags_for(&d_open_a, &a_uri).is_empty());
    assert!(diags_for(&d_open_a, &b_uri).is_empty());

    let d_open_b = h.open(&b_uri, b_disk);
    assert!(diags_for(&d_open_b, &b_uri).is_empty());

    // Break `compute` signature in `a.finch` (takes String instead of Int) via `didChange` (unsaved!)
    let a_broken = "pub func compute(_ n: String) -> String {\n    return n\n}\n";
    let d_break = h.change_full(&a_uri, 2, a_broken);
    let b_diags = diags_for(&d_break, &b_uri);
    assert!(
        !b_diags.is_empty(),
        "breaking signature in a.finch MUST immediately produce diagnostic in b.finch: {d_break:#?}"
    );

    // `didClose` `a.finch` without saving -> reverts to valid disk text and clears `b.finch` diagnostic!
    let d_close = h.close(&a_uri);
    let b_cleared = diags_for(&d_close, &b_uri);
    assert!(
        b_cleared.is_empty(),
        "didClose on a.finch must revert to disk and clear b.finch diagnostics, got: {b_cleared:#?}"
    );
    assert!(
        d_close.iter().any(|p| p.uri == b_uri),
        "expected publishDiagnostics notification explicitly clearing b.finch"
    );
}

#[test]
fn recovery_multifile_did_save_with_text_updates_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("save_test.finch");
    let broken = "func main() -> Int { return \"wrong\" }\n";
    let fixed = "func main() -> Int { return 42 }\n";
    fs::write(&path, broken).unwrap();
    let uri = path_to_file_uri(&path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    assert!(!diags_for(&h.open(&uri, broken), &uri).is_empty());

    // `didSave` delivering the fixed text clears diagnostics
    fs::write(&path, fixed).unwrap();
    let d_save = h.save(&uri, Some(fixed));
    assert!(
        diags_for(&d_save, &uri).is_empty(),
        "didSave with fixed text should clear diagnostics: {d_save:#?}"
    );
}

#[test]
fn recovery_did_close_standalone_file_clears_diagnostics() {
    let mut h = LspHarness::new(None);
    let uri = "untitled:scratch.finch";

    let d_open = h.open(uri, "func bad() -> Int { return \"oops\" }\n");
    assert!(!diags_for(&d_open, uri).is_empty());

    let d_close = h.close(uri);
    assert!(
        d_close
            .iter()
            .any(|p| p.uri == uri && p.diagnostics.is_empty()),
        "closing standalone virtual doc must emit empty publishDiagnostics: {d_close:#?}"
    );
}

#[test]
fn recovery_unsaved_new_file_overlay_in_manifest_package() {
    let tmp = TempDir::new().unwrap();
    // Create the `src/helpers` directory on disk, while keeping `extra.finch` unsaved in memory.
    // NOTE: Bug uncovered in `crates/finch-lsp/src/workspace.rs:902-912`:
    // `canonical_or_normalized` only canonicalizes `path` or `path.parent()` (1 level).
    // On macOS (`/var` -> `/private/var`), if `src/helpers/` does not yet exist on disk,
    // `doc_canon.strip_prefix(&canon_root)` at `workspace.rs:789` fails and drops the overlay.
    fs::create_dir_all(tmp.path().join("src/helpers")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"overlaypkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = "import overlaypkg.helpers\n\nfunc main() {\n    print(helpers.magic())\n}\n";
    fs::write(&main_path, main_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    // `src/helpers/extra.finch` does NOT exist on disk yet!
    let extra_path = tmp.path().join("src/helpers/extra.finch");
    let extra_uri = path_to_file_uri(&extra_path);
    let extra_src = "pub func magic() -> Int {\n    return 777\n}\n";

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    // Initially `main.finch` errors because `helpers` doesn't exist yet
    let d1 = h.open(&main_uri, main_src);
    assert!(!diags_for(&d1, &main_uri).is_empty());

    // Open unsaved `src/helpers/extra.finch` in memory -> error clears & goto works!
    let d2 = h.open(&extra_uri, extra_src);
    assert!(
        diags_for(&d2, &main_uri).is_empty(),
        "expected 0 diagnostics after opening unsaved overlay module, got: {d2:#?}"
    );
    let def = h
        .definition(&main_uri, find_pos(main_src, "magic()"))
        .expect("goto definition into unsaved overlay file");
    assert!(def.uri.ends_with("src/helpers/extra.finch"));
}

// ===========================================================================
// SECTION C: JSON-RPC PROTOCOL LIFECYCLE & TRANSPORT RESILIENCE
// ===========================================================================

#[test]
fn protocol_request_before_initialize_returns_server_not_initialized() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "textDocument/hover", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/symbol", "params": {"query": ""}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(
        frames[0]["error"]["code"],
        json!(error_codes::SERVER_NOT_INITIALIZED)
    );
    assert_eq!(
        frames[1]["error"]["code"],
        json!(error_codes::SERVER_NOT_INITIALIZED)
    );
    assert!(frames[2]["result"]["capabilities"].is_object());
    assert!(frames[3]["result"].is_null());
}

#[test]
fn protocol_unknown_request_method_and_unknown_notification() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        // Unknown notification must be silently ignored (no frame emitted)
        json!({"jsonrpc": "2.0", "method": "custom/ignoredNotification", "params": {"a": 1}}),
        json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 99}}),
        json!({"jsonrpc": "2.0", "method": "$/setTrace", "params": {"value": "verbose"}}),
        // Unknown request returns METHOD_NOT_FOUND (-32601)
        json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/doesNotExist", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(
        frames.len(),
        3,
        "expected exactly 3 responses (init, unknown req, shutdown): {frames:#?}"
    );
    assert_eq!(frames[1]["id"], json!(2));
    assert_eq!(
        frames[1]["error"]["code"],
        json!(error_codes::METHOD_NOT_FOUND)
    );
}

#[test]
fn protocol_malformed_params_returns_invalid_params_across_methods() {
    let bad_methods = [
        "textDocument/hover",
        "textDocument/definition",
        "textDocument/references",
        "textDocument/documentHighlight",
        "textDocument/documentSymbol",
        "textDocument/completion",
        "textDocument/signatureHelp",
    ];
    let mut msgs = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": "not-an-object"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {}}),
    ];
    for (idx, method) in bad_methods.iter().enumerate() {
        msgs.push(json!({
            "jsonrpc": "2.0",
            "id": (10 + idx) as i64,
            "method": method,
            "params": {"wrongField": 123}
        }));
    }
    msgs.push(json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}));
    msgs.push(json!({"jsonrpc": "2.0", "method": "exit", "params": null}));

    let (status, frames) = drive_frames(&msgs);
    assert_eq!(status, ExitStatus::Clean);

    // First initialize failed with INVALID_PARAMS (-32602); second succeeded!
    assert_eq!(
        frames[0]["error"]["code"],
        json!(error_codes::INVALID_PARAMS)
    );
    assert!(frames[1]["result"].is_object());

    for (idx, method) in bad_methods.iter().enumerate() {
        let id = (10 + idx) as i64;
        let resp = frames.iter().find(|f| f["id"] == json!(id)).unwrap();
        assert_eq!(
            resp["error"]["code"],
            json!(error_codes::INVALID_PARAMS),
            "method {method} did not return INVALID_PARAMS: {resp:?}",
        );
    }
}

#[test]
fn protocol_invalid_json_frame_returns_parse_error_and_recovers() {
    let mut raw = Vec::new();
    // 1. Corrupt JSON frame -> PARSE_ERROR (-32700)
    push_raw_frame(&mut raw, b"{not valid json!!!");
    // 2. Subsequent valid initialize + didOpen + hover + shutdown + exit MUST still work!
    let uri = "file:///tmp/recover_after_parse_err.finch";
    let src = "func ok() -> Int { return 9 }\n";
    for msg in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": uri, "languageId": "finch", "version": 1, "text": src}}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/hover",
            "params": {"textDocument": {"uri": uri}, "position": {"line": 0, "character": 5}}
        }),
        json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ] {
        write_frame(&mut raw, &msg).unwrap();
    }

    let (status, frames) = drive_raw_bytes(raw);
    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(frames[0]["error"]["code"], json!(error_codes::PARSE_ERROR));
    let hover_resp = frames.iter().find(|f| f["id"] == json!(2)).unwrap();
    let hov: Hover = serde_json::from_value(hover_resp["result"].clone()).unwrap();
    assert!(hov.contents.value.contains("func ok() -> Int"));
}

#[test]
fn protocol_bad_header_or_invalid_request_frame_recovers_cleanly() {
    let mut raw = Vec::new();
    // Invalid header missing Content-Length followed by valid initialize/shutdown/exit
    raw.extend_from_slice(b"X-Random: 123\r\n\r\n");
    for msg in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ] {
        write_frame(&mut raw, &msg).unwrap();
    }

    let (status, frames) = drive_raw_bytes(raw);
    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(
        frames[0]["error"]["code"],
        json!(error_codes::INVALID_REQUEST)
    );
    assert!(
        frames
            .iter()
            .any(|f| f["id"] == json!(1) && f["result"].is_object())
    );
    assert!(
        frames
            .iter()
            .any(|f| f["id"] == json!(2) && f["result"].is_null())
    );
}

#[test]
fn protocol_request_after_shutdown_returns_invalid_request() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/hover", "params": {"textDocument": {"uri": "file:///a.finch"}, "position": {"line": 0, "character": 0}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "workspace/symbol", "params": {"query": ""}}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(frames[2]["id"], json!(3));
    assert_eq!(
        frames[2]["error"]["code"],
        json!(error_codes::INVALID_REQUEST)
    );
    assert_eq!(frames[3]["id"], json!(4));
    assert_eq!(
        frames[3]["error"]["code"],
        json!(error_codes::INVALID_REQUEST)
    );
}

#[test]
fn protocol_shutdown_then_exit_returns_clean_status_zero() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(status.exit_code(), 0);
    assert_eq!(frames.len(), 2);
}

#[test]
fn protocol_exit_without_shutdown_returns_exit_before_shutdown_one() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::ExitBeforeShutdown);
    assert_eq!(status.exit_code(), 1);
    assert_eq!(frames.len(), 1);
}

#[test]
fn protocol_string_and_integer_request_ids_echoed_faithfully() {
    let (status, frames) = drive_frames(&[
        json!({"jsonrpc": "2.0", "id": "init-req-001", "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 42, "method": "workspace/symbol", "params": {"query": ""}}),
        json!({"jsonrpc": "2.0", "id": "shut-down-99", "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(frames[0]["id"], json!("init-req-001"));
    assert_eq!(frames[1]["id"], json!(42));
    assert_eq!(frames[2]["id"], json!("shut-down-99"));
}

#[test]
fn protocol_percent_encoded_uris_with_spaces_and_unicode() {
    let tmp = TempDir::new().unwrap();
    let proj_dir = tmp.path().join("my finch proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("finch.toml"),
        "[package]\nname = \"spacepkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let file_path = proj_dir.join("src/hello world.finch");
    let src = r#"/// Greets from a path containing spaces.
pub struct SpaceGreeting {
    pub let message: String
}

func main() {
    let g = SpaceGreeting(message: "hi")
    print(g.message)
}
"#;
    fs::write(&file_path, src).unwrap();

    let encoded_uri = path_to_file_uri(&file_path);
    assert!(
        encoded_uri.contains("my%20finch%20proj") && encoded_uri.contains("hello%20world.finch"),
        "expected percent-encoded spaces in URI, got: {encoded_uri}"
    );

    let mut h = LspHarness::new(Some(path_to_file_uri(&proj_dir)));
    let diags = h.open(&encoded_uri, src);
    assert!(
        diags_for(&diags, &encoded_uri).is_empty(),
        "expected 0 diagnostics for space-path URI, got: {diags:#?}"
    );

    let hov = h
        .hover(&encoded_uri, find_pos(src, "SpaceGreeting(message:"))
        .expect("hover on file with spaces in URI");
    assert!(hov.contents.value.contains("SpaceGreeting"));

    let def = h
        .definition(&encoded_uri, find_pos(src, "message)\n}"))
        .expect("definition on file with spaces in URI");
    assert!(def.uri.contains("hello%20world.finch"));
    assert_eq!(def.range.start.line, find_pos(src, "message: String").line);

    // Also verify single-slash hostless `file:/...` URI with percent-encoded spaces (JetBrains VFS style)
    let single_slash_uri = format!(
        "file:{}",
        encoded_uri
            .strip_prefix("file://")
            .expect("starts with file://")
    );
    let mut h2 = LspHarness::new(Some(format!(
        "file:{}",
        path_to_file_uri(&proj_dir).strip_prefix("file://").unwrap()
    )));
    let d2 = h2.open(&single_slash_uri, src);
    assert!(
        diags_for(&d2, &single_slash_uri).is_empty(),
        "expected 0 diagnostics for single-slash space URI, got: {d2:#?}"
    );
    assert!(
        h2.hover(&single_slash_uri, find_pos(src, "SpaceGreeting(message:"))
            .is_some()
    );
}
