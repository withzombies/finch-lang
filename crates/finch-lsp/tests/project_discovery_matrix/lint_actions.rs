use super::*;

fn request(uri: &str, id: i32, pos: Position, kind: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "textDocument/codeAction",
        "params": {
            "textDocument": {"uri": uri},
            "range": {"start": pos, "end": pos},
            "context": {"diagnostics": [], "only": [kind]},
        }
    })
}

#[test]
fn quick_fix_tracks_utf16_ranges_and_unsaved_document_versions() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("demo.finch");
    let uri = path_to_file_uri(&path);
    let clean = "func main() { print(1) }\n";
    fs::write(&path, clean).unwrap();
    let text = "func main() { /* 🐥 */ var answer = 42\n    print(answer)\n}\n";
    let start = find_position(text, "var answer");
    let end = find_position_after(text, "var");
    let cursor = find_position(text, "answer");
    let mut init = init_msg(tmp.path());
    init["params"]["capabilities"] =
        json!({"workspace":{"workspaceEdit":{"documentChanges":true}}});
    let (_, frames) = drive_lsp(&[
        init,
        did_open_msg(&uri, clean),
        did_change_msg(&uri, 7, text),
        request(&uri, 2, cursor, "quickfix"),
        request(&uri, 3, cursor, "refactor"),
        request(&uri, 4, find_position(text, "print"), "quickfix"),
        did_change_msg(&uri, 8, &text.replace("var", "let")),
        request(&uri, 5, cursor, "quickfix"),
    ]);
    assert_eq!(
        find_response(&frames, 1)["result"]["capabilities"]["codeActionProvider"],
        true
    );
    let updates = all_diagnostics_for_uri(&frames, &uri);
    assert_eq!(updates.len(), 3, "{frames:#?}");
    assert!(updates[0].is_empty() && updates[2].is_empty());
    let diag = &updates[1][0];
    assert_eq!(diag.code.as_deref(), Some("L0001"));
    assert_eq!(diag.source.as_deref(), Some("finch-lint"));
    assert_eq!(diag.severity, Some(2));
    let action = &find_response(&frames, 2)["result"][0];
    assert_eq!(action["kind"], "quickfix");
    assert_eq!(action["diagnostics"][0], json!(diag));
    assert_eq!(
        action["edit"],
        json!({"documentChanges":[{
            "textDocument":{"uri": uri, "version":7},
            "edits":[{"range":{"start":start,"end":end},"newText":"let"}]
        }]})
    );
    for id in [3, 4, 5] {
        assert_eq!(find_response(&frames, id)["result"], json!([]));
    }
    assert_eq!(fs::read_to_string(path).unwrap(), clean);
}

#[test]
fn simple_edits_survive_suppression_and_error_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = path_to_file_uri(&tmp.path().join("demo.finch"));
    let src = "func main() {\n    var x = 2\n    print(x)\n}\n";
    let pos = find_position(src, "x =");
    let ignored = src.replace("var x = 2", "var x = 2 // finch-lint: allow(L0001)");
    let (_, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        did_open_msg(&uri, &ignored),
        request(&uri, 2, pos, "quickfix"),
        did_change_msg(&uri, 2, &src.replace("print(x)", "print(undefined)")),
        request(&uri, 3, pos, "quickfix"),
        did_change_msg(&uri, 3, src),
        request(&uri, 4, pos, "quickfix"),
        did_close_msg(&uri),
        request(&uri, 5, pos, "quickfix"),
    ]);
    for id in [2, 3, 5] {
        assert_eq!(find_response(&frames, id)["result"], json!([]));
    }
    let action = &find_response(&frames, 4)["result"][0];
    assert_eq!(
        action["edit"]["changes"][&uri][0]["newText"], "let",
        "{frames:?}"
    );
}

#[test]
fn a_standalone_file_keeps_an_import_that_a_sibling_may_use() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = path_to_file_uri(&tmp.path().join("demo.finch"));
    let src = "import json\nfunc main() {\n    var x = 2\n    print(x)\n}\n";
    // Two scripts in a directory are checked one by one.
    fs::write(tmp.path().join("demo.finch"), src).unwrap();
    fs::write(tmp.path().join("other.finch"), "func main() {}\n").unwrap();
    let (_, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        did_open_msg(&uri, src),
        request(&uri, 2, find_position(src, "json"), "quickfix"),
        request(&uri, 3, find_position(src, "x ="), "quickfix"),
    ]);
    let codes: Vec<_> = latest_diagnostics_by_uri(&frames)[&uri]
        .iter()
        .filter_map(|d| d.code.clone())
        .collect();
    assert_eq!(codes, ["L0015", "L0001"]);
    assert_eq!(find_response(&frames, 2)["result"], json!([]));
    let actions = find_response(&frames, 3)["result"].as_array().unwrap();
    assert_eq!(actions.len(), 1, "{actions:#?}");
    let title = actions[0]["title"].as_str().unwrap();
    assert!(title.ends_with("(L0001)"), "{title}");
}

#[test]
fn extended_design_advice_has_no_editor_rewrite() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = path_to_file_uri(&tmp.path().join("demo.finch"));
    let src = "func parse(_ n: Int, _ ok: Bool) -> (Int, Bool) { (n, ok) }\n";
    for extended in [false, true] {
        let mut init = init_msg(tmp.path());
        init["params"]["initializationOptions"] = json!({"lint":{"extended":extended}});
        let (_, frames) = drive_lsp(&[
            init,
            did_open_msg(&uri, src),
            request(&uri, 2, find_position(src, "ok)"), "quickfix"),
        ]);
        let diagnostics = latest_diagnostics_by_uri(&frames);
        let warned = diagnostics[&uri]
            .iter()
            .any(|d| d.code.as_deref() == Some("L0027"));
        assert_eq!(warned, extended);
        assert_eq!(find_response(&frames, 2)["result"], json!([]));
    }
}

#[test]
fn a_missing_some_is_offered_while_the_file_has_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = path_to_file_uri(&tmp.path().join("demo.finch"));
    let src = "func one() -> Int? {\n    return 1\n}\nfunc main() {\n    let x = one()\n    print(x == 1)\n    print(missing)\n}\n";
    let (_, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        did_open_msg(&uri, src),
        request(&uri, 2, find_position(src, "1\n}"), "quickfix"),
        request(&uri, 3, find_position(src, "1)"), "quickfix"),
        request(&uri, 4, find_position(src, "missing"), "quickfix"),
    ]);
    let actions = find_response(&frames, 2)["result"].as_array().unwrap();
    assert_eq!(actions.len(), 1, "{actions:#?}");
    assert_eq!(actions[0]["title"], "Write `.some(1)`");
    let at = |needle| find_position(src, needle);
    let (start, end) = (at("1\n}"), find_position_after(src, "return 1"));
    assert_eq!(
        actions[0]["edit"]["changes"][&uri],
        json!([
            {"range": {"start": start, "end": start}, "newText": ".some("},
            {"range": {"start": end, "end": end}, "newText": ")"},
        ])
    );
    // A comparison and an unknown name get an explanation only.
    for id in [3, 4] {
        assert_eq!(find_response(&frames, id)["result"], json!([]));
    }
}
