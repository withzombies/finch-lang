use super::{drive_lsp, find_position_after, find_response};
use finch_lsp::ExitStatus;
use finch_lsp::position::path_to_file_uri;
use finch_lsp::protocol::{Position, Range};
use serde_json::{Value, json};
use tempfile::TempDir;

const WHOLE: Range = Range::new(Position::new(0, 0), Position::new(100, 0));

/// Feed the unsaved editor buffer to the server and request one viewport.
fn session(src: &str, range: Range, updated: Option<&str>) -> Vec<Value> {
    let dir = TempDir::new().unwrap();
    let uri = path_to_file_uri(&dir.path().join("main.finch"));
    let request = |id| {
        json!({"jsonrpc":"2.0","id":id,"method":"textDocument/inlayHint",
        "params":{"textDocument":{"uri":uri},"range":range}})
    };
    let mut messages = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"capabilities":{"textDocument":{"inlayHint":{}}}}}),
        json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{
            "textDocument":{"uri":uri,"version":1,"text":src,"languageId":"finch"}}}),
        request(2),
    ];
    if let Some(text) = updated {
        messages.push(
            json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
            "textDocument":{"uri":uri,"version":2},"contentChanges":[{"text":text}]}}),
        );
        messages.push(request(3));
    }
    messages.push(json!({"jsonrpc":"2.0","id":4,"method":"shutdown","params":null}));
    messages.push(json!({"jsonrpc":"2.0","method":"exit","params":null}));
    let (status, frames) = drive_lsp(&messages);
    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(
        find_response(&frames, 1)["result"]["capabilities"]["inlayHintProvider"],
        true
    );
    frames
}

fn hint(text: &str, marker: &str, ty: &str) -> Value {
    json!({"position":find_position_after(text, marker),"kind":1,"label":format!(": {ty}")})
}

#[test]
fn inferred_bindings_are_in_source_order_even_inside_annotated_initializers() {
    let src = r#"let limit = 4
let fixed: Int = 5
func twice(_ n: Int) -> Int { n * 2 }
func main() {
    var amount = 0
    amount += 1
    let pair = (1, "two")
    let (number, word) = pair
    let (omit, me): (Int, String) = pair
    let _ = 42
    par let child = twice(3)
    par let named: Int = twice(2)
    let nums = [1, 2]
    let rows: [Int] = nums.map { x in
        let sum = x + amount
        return sum
    }
    let explicit: [Int] = nums.map { (y: Int) in y + 1 }
    for value in nums { print(value) }
    let bird: String? = .some("bird")
    if let bird { print(bird) }
    guard let bird else { return }
    if let (size, _) = nums.enumerated().first { print(size) }
    let pile = match pair {
        case let (m, _) => m
    }
    print(child + named)
}"#;
    let frames = session(src, WHOLE, None);
    for frame in &frames {
        if let Some(diags) = frame["params"]["diagnostics"].as_array() {
            assert!(!diags.iter().any(|d| d["severity"] == 1), "{diags:?}");
        }
    }
    let expected = [
        ("let limit", "Int"),
        ("var amount", "Int"),
        ("let pair", "(Int, String)"),
        ("let (number", "Int"),
        ("word", "String"),
        ("par let child", "Int"),
        ("let nums", "[Int]"),
        ("map { x", "Int"),
        ("let sum", "Int"),
        ("for value", "Int"),
        ("if let bird", "String"),
        ("guard let bird", "String"),
        ("if let (size", "Int"),
        ("let pile", "Int"),
        ("case let (m", "Int"),
    ]
    .map(|(marker, ty)| hint(src, marker, ty));
    assert_eq!(find_response(&frames, 2)["result"], json!(expected));
}

#[test]
fn filters_at_utf16_insertion_points_and_recomputes_after_unsaved_edits() {
    let src = "func main() { /* 🪶 */ let a = 14\n    let b = a\n}\n";
    let updated = src.replace("14", r#""wren""#);
    let start = find_position_after(src, "let a");
    let end = find_position_after(src, "let b");
    let frames = session(src, Range::new(start, end), Some(&updated));
    assert_eq!(
        find_response(&frames, 2)["result"],
        json!([hint(src, "let a", "Int")])
    );
    assert_eq!(
        find_response(&frames, 3)["result"],
        json!([hint(&updated, "let a", "String")])
    );
    let frames = session(src, Range::new(start, start), None);
    assert_eq!(find_response(&frames, 2)["result"], json!([]));
}

#[test]
fn an_unresolved_binding_does_not_hide_its_siblings_or_leave_a_stale_hint() {
    let src = "func main() {\n let a = 1\n let b = 2\n let c = 3\n}";
    let updated = "func main() {\n let a: Int = 1\n let b = missing\n let c = 3\n}";
    let frames = session(src, WHOLE, Some(updated));
    assert_eq!(
        find_response(&frames, 2)["result"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        find_response(&frames, 3)["result"],
        json!([hint(updated, "let c", "Int")])
    );
}
