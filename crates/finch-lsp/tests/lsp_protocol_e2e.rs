#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Cursor;

use finch_lsp::position::{path_to_file_uri, utf16_pos_to_byte_offset_str};
use finch_lsp::protocol::{
    CompletionList, DocumentHighlight, DocumentSymbol, Hover, Location, Position,
    PublishDiagnosticsParams, RequestId, SignatureHelp, SymbolInformation,
};
use finch_lsp::transport::write_frame;
use finch_lsp::{ExitStatus, Server};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "lsp_protocol_e2e/inlay_hints.rs"]
mod inlay_hints;
#[path = "lsp_protocol_e2e/workspace_references.rs"]
mod workspace_references;

/// Helper parsing all `Content-Length` framed JSON-RPC messages written by `Server`.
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

/// Finds the UTF-16 [`Position`] of the first occurrence of `needle` inside `source`.
fn find_position(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"));
    byte_to_pos(source, byte_off)
}

/// Finds the UTF-16 [`Position`] immediately AFTER the first occurrence of `needle`.
fn find_position_after(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"))
        + needle.len();
    byte_to_pos(source, byte_off)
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

/// Drives a complete sequence of framed JSON-RPC messages through `Server::run`.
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

#[test]
fn e2e_initialize_diagnostics_e0411_and_non_exhaustive_then_fix_clears() {
    let tmp = TempDir::new().unwrap();
    let main_path = tmp.path().join("main.finch");
    let uri = path_to_file_uri(&main_path);

    // Program with THREE real `finch-sema` errors:
    // 1. E0410 `move` use-after-transfer (with relatedInformation pointing to transfer site!)
    // 2. E0411 overlapping `move` alias arguments in one call
    // 3. E0311 non-exhaustive `match` on enum `Color`
    let broken_src = r#"class Box {
    pub var value: Int
}

enum Color {
    case red
    case green
    case blue
}

func consume(_ b: Box) -> Int {
    return b.value
}

func consumePair(_ a: Box, _ b: Box) -> Int {
    return a.value + b.value
}

func testMove() -> Int {
    let first = Box(value: 10)
    let alias = first
    let n = consume(move first)
    return n + alias.value
}

func testOverlap() -> Int {
    let b = Box(value: 1)
    let alias = b
    return consumePair(move b, alias)
}

func describe(_ c: Color) -> Int {
    return match c {
        case .red => 1
    }
}
"#;
    fs::write(&main_path, broken_src).unwrap();

    // Fixed version with zero errors!
    let fixed_src = r#"class Box {
    pub var value: Int
}

enum Color {
    case red
    case green
    case blue
}

func consume(_ b: Box) -> Int {
    return b.value
}

func consumePair(_ a: Box, _ b: Box) -> Int {
    return a.value + b.value
}

func testMove() -> Int {
    let first = Box(value: 10)
    return consume(move first)
}

func testOverlap() -> Int {
    let a = Box(value: 1)
    let b = Box(value: 2)
    return consumePair(move a, b)
}

func describe(_ c: Color) -> Int {
    return match c {
        case .red => 1
        case .green => 2
        case .blue => 3
    }
}
"#;

    let (status, frames) = drive_lsp(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": path_to_file_uri(tmp.path()),
                "capabilities": {}
            }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": broken_src
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": fixed_src }]
            }
        }),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);

    // Verify initialize capabilities
    let init_resp = find_response(&frames, 1);
    let caps = &init_resp["result"]["capabilities"];
    assert_eq!(caps["hoverProvider"], json!(true));
    assert_eq!(caps["definitionProvider"], json!(true));
    assert_eq!(caps["referencesProvider"], json!(true));
    assert_eq!(caps["documentHighlightProvider"], json!(true));
    assert_eq!(caps["documentSymbolProvider"], json!(true));
    assert_eq!(caps["workspaceSymbolProvider"], json!(true));
    assert_eq!(
        caps["completionProvider"]["triggerCharacters"],
        json!([".", ":"])
    );
    assert_eq!(
        caps["signatureHelpProvider"]["triggerCharacters"],
        json!(["(", ","])
    );

    // Collect publishDiagnostics notifications for `uri`
    let diag_notifs: Vec<PublishDiagnosticsParams> = frames
        .iter()
        .filter(|f| {
            f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .map(|f| serde_json::from_value(f["params"].clone()).unwrap())
        .filter(|p: &PublishDiagnosticsParams| p.uri == uri)
        .collect();

    assert!(
        diag_notifs.len() >= 2,
        "expected publishDiagnostics for didOpen and didChange, got {}",
        diag_notifs.len()
    );

    let first_diags = &diag_notifs[0].diagnostics;
    let e0410 = first_diags
        .iter()
        .find(|d| d.code.as_deref() == Some("E0410"))
        .unwrap_or_else(|| {
            panic!("expected E0410 use-after-move diagnostic, got: {first_diags:#?}")
        });
    assert!(
        e0410
            .related_information
            .as_ref()
            .is_some_and(|ri| !ri.is_empty()),
        "expected relatedInformation on E0410 pointing to transfer site: {e0410:#?}"
    );
    assert!(
        first_diags
            .iter()
            .any(|d| d.code.as_deref() == Some("E0411")),
        "expected E0411 overlapping move alias diagnostic, got: {first_diags:#?}"
    );
    assert!(
        first_diags
            .iter()
            .any(|d| d.code.as_deref() == Some("E0311")
                && d.message.to_ascii_lowercase().contains("non-exhaustive")),
        "expected E0311 non-exhaustive match diagnostic, got: {first_diags:#?}"
    );
    assert!(
        first_diags
            .iter()
            .all(|d| d.source.as_deref() == Some("finch")),
        "all diagnostics must have source `finch`"
    );

    // After didChange fixed both errors, diagnostics MUST be cleared (`[]`)!
    let last_diags = &diag_notifs.last().unwrap().diagnostics;
    assert!(
        last_diags.is_empty(),
        "expected cleared diagnostics after fix, got: {last_diags:#?}"
    );

    // Verify shutdown response
    let shutdown_resp = find_response(&frames, 2);
    assert!(shutdown_resp["result"].is_null());
}

#[test]
fn e2e_cross_file_hover_definition_references_highlights_and_symbols() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/pricing")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"travel\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let rates_path = tmp.path().join("src/pricing/rates.finch");
    let rates_src = r#"/// A planned trip with mileage and label.
pub struct Trip: Debug {
    /// Distance in miles.
    pub let miles: Int
    pub let label: String = "standard"

    pub var doubled: Int {
        return self.miles * 2
    }
}

/// Errors returned while quoting a trip.
pub enum CostError {
    /// Distance must be non-negative.
    case negativeDistance
    case capped(Int)
}

/// Computes a trip quote in cents.
pub func quote(for trip: Trip) -> Result<Int, CostError> {
    if trip.miles < 0 {
        return .err(.negativeDistance)
    }
    return .ok(trip.miles * 100)
}

pub class Resource {
    pub var id: Int
}

impl Drop for Resource {
    func drop() {}
}

pub trait Describable {
    associatedtype Output
    func describe() -> Self.Output
}

pub typealias Miles = Int
pub let BASE_RATE: Int = 100

@Test
func testRates() {
    let t = Trip(miles: 5)
    assert(t.miles == 5)
}
"#;
    fs::write(&rates_path, rates_src).unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import travel.pricing

func runQuote() -> Result<Int, pricing.CostError> {
    let trip = pricing.Trip(miles: 42)
    let updated = trip.copy(miles: 50)
    let m = updated.miles
    let q = pricing.quote(for: updated)?
    print(trip.label.count)
    return .ok(q + m)
}

func main() {
    let _ = runQuote()
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let rates_uri = path_to_file_uri(&rates_path);
    let main_uri = path_to_file_uri(&main_path);

    let pos_quote_call = find_position(main_src, "quote(for:");
    let pos_trip_var = find_position(main_src, "trip.copy");
    let pos_copy_call = find_position(main_src, "copy(miles:");
    let pos_miles_access = find_position(main_src, "miles\n");
    let pos_count_prop = find_position(main_src, "count)");
    let pos_trip_type_in_rates = find_position(rates_src, "Trip: Debug");
    let pos_resource_in_rates = find_position(rates_src, "Resource {");
    let pos_trip_ctor = find_position(main_src, "Trip(miles:");

    let (status, frames) = drive_lsp(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(tmp.path()), "capabilities": {} }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": main_uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": main_src
                }
            }
        }),
        // Hover on `pricing.quote(for: updated)`
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_quote_call }
        }),
        // Hover on local `trip`
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_trip_var }
        }),
        // Hover on synthesized `trip.copy(...)`
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_copy_call }
        }),
        // Hover on struct `Trip` (checks `Send` TypeFacts + doc comment)
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": rates_uri }, "position": pos_trip_type_in_rates }
        }),
        // Hover on class `Resource` with `Drop` (checks `Drop` TypeFacts)
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": rates_uri }, "position": pos_resource_in_rates }
        }),
        // Hover on built-in property `label.count`
        json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_count_prop }
        }),
        // Cross-file goto definition on `pricing.quote(for: updated)` -> jumps to `rates.finch`!
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_quote_call }
        }),
        // Cross-file goto definition on `updated.miles` -> jumps to `Trip.miles` in `rates.finch`!
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_miles_access }
        }),
        // Cross-file references for `Trip` from `pricing.Trip(miles: 42)`
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "textDocument/references",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": pos_trip_ctor,
                "context": { "includeDeclaration": true }
            }
        }),
        // Document highlights for local `trip` in `main.finch`
        json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "textDocument/documentHighlight",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_trip_var }
        }),
        // Hierarchical documentSymbol on `rates.finch`
        json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": rates_uri } }
        }),
        // Workspace symbol query for "Trip"
        json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "workspace/symbol",
            "params": { "query": "trip" }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);

    // Verify zero diagnostics on clean multi-module project!
    let diags: Vec<PublishDiagnosticsParams> = frames
        .iter()
        .filter(|f| {
            f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .map(|f| serde_json::from_value(f["params"].clone()).unwrap())
        .collect();
    for p in &diags {
        assert!(
            p.diagnostics.is_empty(),
            "unexpected diagnostics for {}: {:#?}",
            p.uri,
            p.diagnostics
        );
    }

    // Hover 10: `quote(for trip: Trip) -> Result<Int, CostError>` + doc comment
    let h_quote: Hover =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(
        h_quote
            .contents
            .value
            .contains("func quote(for trip: Trip) -> Result<Int, CostError>"),
        "unexpected quote hover: {}",
        h_quote.contents.value
    );
    assert!(
        h_quote
            .contents
            .value
            .contains("Computes a trip quote in cents."),
        "expected doc comment in quote hover: {}",
        h_quote.contents.value
    );

    // Hover 11: local `trip: Trip`
    let h_trip: Hover =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    assert!(
        h_trip.contents.value.contains("let trip: Trip"),
        "unexpected trip hover: {}",
        h_trip.contents.value
    );

    // Hover 12: synthesized `copy(...)`
    let h_copy: Hover =
        serde_json::from_value(find_response(&frames, 12)["result"].clone()).unwrap();
    assert!(
        h_copy.contents.value.contains("func copy(")
            && h_copy.contents.value.contains("miles: Int"),
        "unexpected copy hover: {}",
        h_copy.contents.value
    );

    // Hover 13: struct `Trip` with `Send` TypeFacts + doc comment
    let h_struct: Hover =
        serde_json::from_value(find_response(&frames, 13)["result"].clone()).unwrap();
    assert!(
        h_struct.contents.value.contains("pub struct Trip")
            && h_struct.contents.value.contains("`Send`")
            && h_struct.contents.value.contains("planned trip"),
        "unexpected struct Trip hover: {}",
        h_struct.contents.value
    );

    // Hover 14: class `Resource` with `Drop` fact
    let h_class: Hover =
        serde_json::from_value(find_response(&frames, 14)["result"].clone()).unwrap();
    assert!(
        h_class.contents.value.contains("pub class Resource")
            && h_class.contents.value.contains("Drop"),
        "unexpected class Resource hover: {}",
        h_class.contents.value
    );

    // Hover 15: built-in `String.count`
    let h_count: Hover =
        serde_json::from_value(find_response(&frames, 15)["result"].clone()).unwrap();
    assert!(
        h_count.contents.value.contains("var count: Int"),
        "unexpected count hover: {}",
        h_count.contents.value
    );

    // Definition 20: cross-file jump from `main.finch` -> `rates.finch` (`quote`)
    let def_quote: Location =
        serde_json::from_value(find_response(&frames, 20)["result"].clone()).unwrap();
    assert!(
        def_quote.uri.ends_with("src/pricing/rates.finch"),
        "expected cross-file jump to rates.finch, got {}",
        def_quote.uri
    );
    assert_eq!(
        def_quote.range.start.line,
        find_position(rates_src, "quote(for").line
    );

    // Definition 21: cross-file jump from `updated.miles` -> `Trip.miles` in `rates.finch`
    let def_miles: Location =
        serde_json::from_value(find_response(&frames, 21)["result"].clone()).unwrap();
    assert!(def_miles.uri.ends_with("src/pricing/rates.finch"));
    assert_eq!(
        def_miles.range.start.line,
        find_position(rates_src, "miles: Int").line
    );

    // References 22: `Trip` appears in BOTH `rates.finch` and `main.finch`!
    let refs_trip: Vec<Location> =
        serde_json::from_value(find_response(&frames, 22)["result"].clone()).unwrap();
    assert!(
        refs_trip.iter().any(|l| l.uri.ends_with("rates.finch"))
            && refs_trip.iter().any(|l| l.uri.ends_with("main.finch")),
        "expected cross-file references for Trip, got: {refs_trip:#?}"
    );

    // DocumentHighlight 23: `trip` highlighted multiple times in `main.finch` (decl + 2 reads)
    let highlights: Vec<DocumentHighlight> =
        serde_json::from_value(find_response(&frames, 23)["result"].clone()).unwrap();
    assert!(
        highlights.len() >= 3,
        "expected >= 3 highlights for `trip`, got: {highlights:#?}"
    );

    // DocumentSymbol 30: hierarchical symbols for `rates.finch`
    let doc_syms: Vec<DocumentSymbol> =
        serde_json::from_value(find_response(&frames, 30)["result"].clone()).unwrap();
    let sym_names: Vec<&str> = doc_syms.iter().map(|s| s.name.as_str()).collect();
    for expected in [
        "Trip",
        "CostError",
        "quote",
        "Resource",
        "Describable",
        "Miles",
        "BASE_RATE",
        "testRates",
    ] {
        assert!(
            sym_names.contains(&expected),
            "missing documentSymbol `{expected}` in {sym_names:?}"
        );
    }
    // Check nested children on `Trip` and `CostError` AND range invariant
    let trip_sym = doc_syms.iter().find(|s| s.name == "Trip").unwrap();
    let trip_children = trip_sym.children.as_ref().unwrap();
    assert!(trip_children.iter().any(|c| c.name == "miles"));
    assert!(trip_children.iter().any(|c| c.name == "doubled"));
    for sym in &doc_syms {
        assert!(sym.range.start <= sym.selection_range.start);
        assert!(sym.selection_range.end <= sym.range.end);
    }

    // WorkspaceSymbol 31: query "trip" matches `Trip`
    let ws_syms: Vec<SymbolInformation> =
        serde_json::from_value(find_response(&frames, 31)["result"].clone()).unwrap();
    assert!(
        ws_syms.iter().any(|s| s.name == "Trip"),
        "expected Trip in workspace/symbol results: {ws_syms:#?}"
    );
}

#[test]
fn e2e_completion_and_signature_help() {
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("demo.finch");
    let uri = path_to_file_uri(&file_path);

    // Step 1: Open valid file so `last_good` is populated.
    let good_src = r#"import io

struct Trip {
    pub let miles: Int
    pub let label: String = "std"
}

impl Trip {
    pub func cost(rate cents: Int) -> Int {
        return self.miles * cents
    }
}

enum Status {
    case pending
    case ready(Int)
}

func transfer(from src: String, to dst: String, amount n: Int) -> Int {
    return n
}

func main() {
    let trip = Trip(miles: 12)
    let items: [Int] = [1, 2, 3]
    let res: Result<Int, String> = .ok(1)
    let _ = transfer(from: "a", to: "b", amount: 5)
    print(trip.miles)
    print(items.count)
    print(res.isOk)
}
"#;
    fs::write(&file_path, good_src).unwrap();

    // Step 2: Incomplete edit simulating live typing:
    // - `trip.` (dot completion on struct with fields + copy + inherent method)
    // - `items.` (dot completion on Array<Int> with built-in methods & properties)
    // - `res.` (dot completion on Result<Int, String> with map/andThen/unwrapOr/isOk)
    // - `let st: Status = .` (leading-dot enum completion)
    // - `let _ = transfer(from: "a", to: "b", ` (signature help activeParameter == 2)
    // - `let _ = trip.cost(` (method signature help activeParameter == 0)
    // - `let x = ` (identifier/prelude/stdlib/keyword completion)
    let editing_src = r#"import io

struct Trip {
    pub let miles: Int
    pub let label: String = "std"
}

impl Trip {
    pub func cost(rate cents: Int) -> Int {
        return self.miles * cents
    }
}

enum Status {
    case pending
    case ready(Int)
}

func transfer(from src: String, to dst: String, amount n: Int) -> Int {
    return n
}

func main() {
    let trip = Trip(miles: 12)
    let items: [Int] = [1, 2, 3]
    let res: Result<Int, String> = .ok(1)
    let a = trip.
    let b = items.
    let c = res.
    let d: Status = .
    let e = transfer(from: "a", to: "b", 
    let f = trip.cost(
    let g = 
}
"#;

    let pos_trip_dot = find_position_after(editing_src, "let a = trip.");
    let pos_items_dot = find_position_after(editing_src, "let b = items.");
    let pos_res_dot = find_position_after(editing_src, "let c = res.");
    let pos_leading_dot = find_position_after(editing_src, "let d: Status = .");
    let pos_sig_transfer = find_position_after(editing_src, "transfer(from: \"a\", to: \"b\", ");
    let pos_sig_method = find_position_after(editing_src, "trip.cost(");
    let pos_ident = find_position_after(editing_src, "let g = ");

    let (status, frames) = drive_lsp(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(tmp.path()), "capabilities": {} }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": good_src
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": editing_src }]
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos_trip_dot }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos_items_dot }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos_res_dot }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos_leading_dot }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos_ident }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "textDocument/signatureHelp",
            "params": { "textDocument": { "uri": uri }, "position": pos_sig_transfer }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "textDocument/signatureHelp",
            "params": { "textDocument": { "uri": uri }, "position": pos_sig_method }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);

    // 10: `trip.` -> fields (`miles`, `label`), synthesized `copy(...)`, inherent `cost(rate:)`
    let trip_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    let trip_labels: Vec<&str> = trip_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        trip_labels.contains(&"miles"),
        "missing miles: {trip_labels:?}"
    );
    assert!(
        trip_labels.contains(&"label"),
        "missing label: {trip_labels:?}"
    );
    assert!(
        trip_labels.iter().any(|l| l.starts_with("copy")),
        "missing copy: {trip_labels:?}"
    );
    assert!(
        trip_labels.iter().any(|l| l.starts_with("cost(rate:)")),
        "missing cost(rate:): {trip_labels:?}"
    );

    // 11: `items.` -> Array built-in properties (`count`, `isEmpty`, `first`, `last`) and methods (`map`, `filter`, `parMap`)
    let items_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    let items_labels: Vec<&str> = items_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        items_labels.contains(&"count"),
        "missing count: {items_labels:?}"
    );
    assert!(
        items_labels.contains(&"first"),
        "missing first: {items_labels:?}"
    );
    assert!(
        items_labels.iter().any(|l| l.starts_with("map(")),
        "missing Array.map: {items_labels:?}"
    );

    // 12: `res.` -> Result methods (`map`, `mapError`, `andThen`, `unwrapOr`) & properties (`isOk`, `isErr`)
    let res_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 12)["result"].clone()).unwrap();
    let res_labels: Vec<&str> = res_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(res_labels.contains(&"isOk"), "missing isOk: {res_labels:?}");
    assert!(
        res_labels.iter().any(|l| l.starts_with("andThen(")),
        "missing Result.andThen: {res_labels:?}"
    );
    assert!(
        res_labels.iter().any(|l| l.starts_with("unwrapOr(")),
        "missing Result.unwrapOr: {res_labels:?}"
    );

    // 13: Leading-dot `.` -> `.ok(...)`, `.err(...)`, `.some(...)`, `.none`, `.nfc`, plus user `Status` cases (`pending`, `ready(...)`)
    let dot_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 13)["result"].clone()).unwrap();
    let dot_labels: Vec<&str> = dot_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        dot_labels.iter().any(|l| l.starts_with("ok(")),
        "missing .ok: {dot_labels:?}"
    );
    assert!(
        dot_labels.iter().any(|l| l.starts_with("err(")),
        "missing .err: {dot_labels:?}"
    );
    assert!(
        dot_labels.contains(&"none"),
        "missing .none: {dot_labels:?}"
    );
    assert!(dot_labels.contains(&"nfc"), "missing .nfc: {dot_labels:?}");
    assert!(
        dot_labels.contains(&"pending"),
        "missing .pending: {dot_labels:?}"
    );
    assert!(
        dot_labels.iter().any(|l| l.starts_with("ready(")),
        "missing .ready: {dot_labels:?}"
    );

    // 14: Identifier completion -> locals (`trip`, `items`), prelude (`print`, `scoped`, `withScope`), stdlib modules (`io`, `sync`, `json`), keywords (`move`, `par`)
    let id_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 14)["result"].clone()).unwrap();
    let id_labels: Vec<&str> = id_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        id_labels.contains(&"trip"),
        "missing local trip: {id_labels:?}"
    );
    assert!(
        id_labels.iter().any(|l| l.starts_with("print(")),
        "missing prelude print"
    );
    assert!(
        id_labels.iter().any(|l| l.starts_with("withScope(")),
        "missing prelude withScope"
    );
    assert!(id_labels.contains(&"io"), "missing stdlib module io");
    assert!(id_labels.contains(&"sync"), "missing stdlib module sync");
    assert!(id_labels.contains(&"move"), "missing keyword move");
    assert!(id_labels.contains(&"par"), "missing keyword par");

    // 20: SignatureHelp for `transfer(from: "a", to: "b", ` -> activeParameter == 2!
    let sig_transfer: SignatureHelp =
        serde_json::from_value(find_response(&frames, 20)["result"].clone()).unwrap();
    assert_eq!(sig_transfer.active_parameter, Some(2));
    let sig0 = &sig_transfer.signatures[0];
    assert!(
        sig0.label
            .contains("func transfer(from src: String, to dst: String, amount n: Int) -> Int"),
        "unexpected signature label: {}",
        sig0.label
    );
    assert_eq!(sig0.parameters.as_ref().unwrap().len(), 3);

    // 21: SignatureHelp for `trip.cost(` -> activeParameter == 0, ordered label `rate cents: Int`
    let sig_method: SignatureHelp =
        serde_json::from_value(find_response(&frames, 21)["result"].clone()).unwrap();
    assert_eq!(sig_method.active_parameter, Some(0));
    assert!(
        sig_method.signatures[0]
            .label
            .contains("func cost(rate cents: Int) -> Int"),
        "unexpected method signature: {}",
        sig_method.signatures[0].label
    );
}

#[test]
fn e2e_rust_bindgen_project_loads_external_summaries_and_completes() {
    let tmp = TempDir::new().unwrap();

    // Local Rust crate `math_rs`
    let math_dir = tmp.path().join("math_rs");
    fs::create_dir_all(math_dir.join("src")).unwrap();
    fs::write(
        math_dir.join("Cargo.toml"),
        "[package]\nname = \"math_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        math_dir.join("src/lib.rs"),
        "pub fn add_ints(a: i64, b: i64) -> i64 { a + b }\n",
    )
    .unwrap();

    // Finch app referencing `[rust.math]`
    let app_dir = tmp.path().join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("finch.toml"),
        r#"[package]
name = "app"
version = "0.1.0"

[rust.math]
crate = "math_rs"
path = "../math_rs"
exports = ["add_ints"]
"#,
    )
    .unwrap();

    let main_path = app_dir.join("src/main.finch");
    let main_src = r#"import math

func main() {
    let total = math.addInts(19, 23)
    print(total)
}
"#;
    fs::write(&main_path, main_src).unwrap();
    let main_uri = path_to_file_uri(&main_path);

    let edit_src = r#"import math

func main() {
    let total = math.
}
"#;
    let pos_math_dot = find_position_after(edit_src, "math.");

    let (status, frames) = drive_lsp(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(&app_dir), "capabilities": {} }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": main_uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": main_src
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri, "version": 2 },
                "contentChanges": [{ "text": edit_src }]
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": main_uri }, "position": pos_math_dot }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);

    // First publishDiagnostics (on valid `main_src`) must have 0 errors!
    let first_diag: PublishDiagnosticsParams = frames
        .iter()
        .find(|f| {
            f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .map(|f| serde_json::from_value(f["params"].clone()).unwrap())
        .unwrap();
    assert!(
        first_diag.diagnostics.is_empty(),
        "expected clean type-check with [rust.math], got: {:#?}",
        first_diag.diagnostics
    );

    // Completion after `math.` must include `addInts`!
    let math_comp: CompletionList =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(
        math_comp
            .items
            .iter()
            .any(|i| i.label.starts_with("addInts")),
        "expected math.addInts in completion, got: {:#?}",
        math_comp.items
    );

    // Sanity check RequestId equality in test imports
    assert_ne!(RequestId::Int(1), RequestId::String("1".to_string()));
}

#[test]
fn e2e_stdlib_and_concurrency_dot_completions_and_incremental_edits() {
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("stdlib_demo.finch");
    let uri = path_to_file_uri(&file_path);

    let src = r#"import io
import sync

func inspect(
    _ s: String,
    _ dict: [String: Int],
    _ set: Set<Int>,
    _ opt: Int?,
    _ mtx: Mutex<Int>,
    _ svc: Service<Int>,
    _ atomic: Atomic,
    _ scope: Scope,
    _ sock: Socket,
    _ listener: Listener,
    _ file: File,
    _ reader: Reader
) {
    let a = s.
    let b = dict.
    let b2 = set.
    let c = opt.
    let d = mtx.
    let d2 = svc.
    let e = atomic.
    let f = scope.
    let g = sock.
    let h = listener.
    let i = file.
    let j = reader.
}
"#;
    fs::write(&file_path, src).unwrap();

    let queries = [
        (
            "s.",
            vec![
                "count",
                "isEmpty",
                "utf8",
                "scalars",
                "normalized(_:)",
                "prefix(_:)",
                "slice(utf8:)",
            ],
        ),
        (
            "dict.",
            vec![
                "count",
                "isEmpty",
                "get(_:default:)",
                "inserting(_:forKey:)",
                "removing(_:)",
            ],
        ),
        (
            "set.",
            vec![
                "count",
                "isEmpty",
                "contains(_:)",
                "inserting(_:)",
                "removing(_:)",
            ],
        ),
        (
            "opt.",
            vec!["isSome", "isNone", "map(_:)", "andThen(_:)", "unwrapOr(_:)"],
        ),
        ("mtx.", vec!["read()", "update(_:)", "withLock(_:)"]),
        ("svc.", vec!["call(_:)"]),
        ("atomic.", vec!["read()", "add(_:)", "fetchAdd(_:)"]),
        ("scope.", vec!["spawn(_:)", "serve(_:_:)"]),
        ("sock.", vec!["readLine()", "writeAll(_:)", "close()"]),
        ("listener.", vec!["accept()", "localPort()", "close()"]),
        ("file.", vec!["readAll()", "writeAll(_:)", "close()"]),
        ("reader.", vec!["readLine()"]),
    ];

    let mut msgs = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(tmp.path()), "capabilities": {} }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": src
                }
            }
        }),
    ];

    for (idx, (needle, _)) in queries.iter().enumerate() {
        let pos = find_position_after(src, &format!("= {needle}"));
        msgs.push(json!({
            "jsonrpc": "2.0",
            "id": (10 + idx) as i64,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": uri }, "position": pos }
        }));
    }

    // Also test incremental edit + didClose
    msgs.push(json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 26, "character": 0 }
                },
                "text": "func main() { print(42) }\n"
            }]
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": uri } }
    }));
    msgs.push(json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}));
    msgs.push(json!({"jsonrpc": "2.0", "method": "exit", "params": null}));

    let (status, frames) = drive_lsp(&msgs);
    assert_eq!(status, ExitStatus::Clean);

    for (idx, (needle, expected)) in queries.iter().enumerate() {
        let comp: CompletionList =
            serde_json::from_value(find_response(&frames, (10 + idx) as i64)["result"].clone())
                .unwrap();
        let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
        for exp in expected {
            assert!(
                labels.iter().any(|l| l == exp || l.starts_with(exp)),
                "completion after `{needle}` missing `{exp}`; got {labels:?}"
            );
        }
    }
}

#[test]
fn e2e_protocol_lifecycle_error_codes() {
    let (status, frames) = drive_lsp(&[
        // Request before initialize -> -32002
        json!({"jsonrpc": "2.0", "id": 1, "method": "textDocument/hover", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {}}),
        // Unknown method -> -32601
        json!({"jsonrpc": "2.0", "id": 3, "method": "finch/nonexistent", "params": {}}),
        // Invalid params -> -32602
        json!({"jsonrpc": "2.0", "id": 4, "method": "textDocument/hover", "params": {"bad": true}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null}),
        // Request after shutdown -> -32600
        json!({"jsonrpc": "2.0", "id": 6, "method": "workspace/symbol", "params": {"query": ""}}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);

    assert_eq!(status, ExitStatus::Clean);
    assert_eq!(find_response(&frames, 1)["error"]["code"], json!(-32002));
    assert_eq!(find_response(&frames, 3)["error"]["code"], json!(-32601));
    assert_eq!(find_response(&frames, 4)["error"]["code"], json!(-32602));
    assert_eq!(find_response(&frames, 6)["error"]["code"], json!(-32600));
}

#[test]
fn e2e_binary_stdio_full_session() {
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_finch-lsp");
    let mut child = Command::new(bin)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let src =
        "/// Answers life.\nfunc answer() -> Int { return 42 }\nfunc main() { print(answer()) }\n";
    let uri = "file:///tmp/finch_stdio_test_virtual.finch";
    let hover_pos = find_position(src, "answer()");

    {
        let mut stdin = child.stdin.take().unwrap();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": "finch",
                        "version": 1,
                        "text": src
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "textDocument/hover",
                "params": { "textDocument": { "uri": uri }, "position": hover_pos }
            }),
            json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}),
            json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
        ] {
            write_frame(&mut stdin, &msg).unwrap();
        }
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "expected clean exit code 0, got {:?}",
        output.status.code()
    );
    let frames = parse_output_frames(&output.stdout);
    let hover: Hover = serde_json::from_value(find_response(&frames, 2)["result"].clone()).unwrap();
    assert!(hover.contents.value.contains("func answer() -> Int"));
    assert!(hover.contents.value.contains("Answers life."));
}

fn single_slash_file_uri(path: &std::path::Path) -> String {
    let triple = path_to_file_uri(path);
    let stripped = triple
        .strip_prefix("file://")
        .expect("path_to_file_uri starts with file://");
    format!("file:{stripped}")
}

#[test]
fn e2e_rust_interop_demo_zero_diagnostics_all_uri_forms_and_workspace_roots() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace repo root")
        .to_path_buf();
    let demo_dir = repo_root.join("examples/rust_interop_demo");
    let main_path = demo_dir.join("src/main.finch");
    let main_src = fs::read_to_string(&main_path).expect("read rust_interop_demo/src/main.finch");

    let workspace_folders_cases = [
        ("repo_root", repo_root.clone()),
        ("demo_root", demo_dir.clone()),
        ("demo_src", demo_dir.join("src")),
        ("rust_stats_sibling", demo_dir.join("rust_stats")),
    ];

    for (label, ws_root) in &workspace_folders_cases {
        for use_single_slash in [false, true] {
            let doc_uri = if use_single_slash {
                single_slash_file_uri(&main_path)
            } else {
                path_to_file_uri(&main_path)
            };
            let ws_uri = if use_single_slash {
                single_slash_file_uri(ws_root)
            } else {
                path_to_file_uri(ws_root)
            };

            let (status, frames) = drive_lsp(&[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "workspaceFolders": [{ "uri": ws_uri, "name": label }]
                    }
                }),
                json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
                json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {
                        "textDocument": {
                            "uri": doc_uri,
                            "languageId": "finch",
                            "version": 1,
                            "text": main_src
                        }
                    }
                }),
                json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
                json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
            ]);
            assert_eq!(status, ExitStatus::Clean);

            let pub_diag = frames
                .iter()
                .filter(|f| {
                    f.get("method").and_then(Value::as_str)
                        == Some("textDocument/publishDiagnostics")
                })
                .filter_map(|f| {
                    serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
                })
                .find(|p| p.uri == doc_uri)
                .unwrap_or_else(|| {
                    panic!(
                        "missing publishDiagnostics for exact client URI `{doc_uri}` (ws={label}, single_slash={use_single_slash})"
                    )
                });
            assert!(
                pub_diag.diagnostics.is_empty(),
                "expected 0 diagnostics for rust_interop_demo (ws={label}, single_slash={use_single_slash}), got: {:#?}",
                pub_diag.diagnostics
            );
        }
    }

    // Verify Hover, Go-to-Definition (jumping into `rust_stats/src/lib.rs` & `finch.toml`),
    // and Dot-Completion (`stats.`, `stats.Accumulator.`, `acc.`) using a single-slash `file:/...` URI!
    let doc_uri = single_slash_file_uri(&main_path);
    let pos_import_stats = find_position(&main_src, "stats\n");
    let pos_weighted_sum = find_position(&main_src, "weightedSum");
    let pos_accumulator_ty = find_position(&main_src, "Accumulator");
    let pos_accumulator_new = find_position(&main_src, "new(10)");
    let pos_acc_push = find_position(&main_src, "push(12)");

    let mut completion_stats_src = main_src.clone();
    completion_stats_src = completion_stats_src.replace("stats.weightedSum(10, 4, 8)", "stats.");
    let pos_complete_stats = find_position_after(&completion_stats_src, "let weighted = stats.");

    let mut completion_acc_ty_src = main_src.clone();
    completion_acc_ty_src =
        completion_acc_ty_src.replace("stats.Accumulator.new(10)", "stats.Accumulator.");
    let pos_complete_acc_ty =
        find_position_after(&completion_acc_ty_src, "let acc = stats.Accumulator.");

    let mut completion_acc_inst_src = main_src.clone();
    completion_acc_inst_src = completion_acc_inst_src.replace("acc.push(12)", "acc.");
    let pos_complete_acc_inst =
        find_position_after(&completion_acc_inst_src, "let afterFirst = acc.");

    let (status, frames) = drive_lsp(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{ "uri": single_slash_file_uri(&demo_dir.join("src")), "name": "src" }]
            }
        }),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": doc_uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": main_src
                }
            }
        }),
        // Hover checks
        json!({"jsonrpc": "2.0", "id": 10, "method": "textDocument/hover", "params": { "textDocument": { "uri": doc_uri }, "position": pos_weighted_sum }}),
        json!({"jsonrpc": "2.0", "id": 11, "method": "textDocument/hover", "params": { "textDocument": { "uri": doc_uri }, "position": pos_acc_push }}),
        // Go-to-definition checks
        json!({"jsonrpc": "2.0", "id": 20, "method": "textDocument/definition", "params": { "textDocument": { "uri": doc_uri }, "position": pos_import_stats }}),
        json!({"jsonrpc": "2.0", "id": 21, "method": "textDocument/definition", "params": { "textDocument": { "uri": doc_uri }, "position": pos_weighted_sum }}),
        json!({"jsonrpc": "2.0", "id": 22, "method": "textDocument/definition", "params": { "textDocument": { "uri": doc_uri }, "position": pos_accumulator_ty }}),
        json!({"jsonrpc": "2.0", "id": 23, "method": "textDocument/definition", "params": { "textDocument": { "uri": doc_uri }, "position": pos_accumulator_new }}),
        json!({"jsonrpc": "2.0", "id": 24, "method": "textDocument/definition", "params": { "textDocument": { "uri": doc_uri }, "position": pos_acc_push }}),
        // Dot-completion on `stats.`
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": doc_uri, "version": 2 },
                "contentChanges": [{ "text": completion_stats_src }]
            }
        }),
        json!({"jsonrpc": "2.0", "id": 30, "method": "textDocument/completion", "params": { "textDocument": { "uri": doc_uri }, "position": pos_complete_stats }}),
        // Dot-completion on `stats.Accumulator.`
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": doc_uri, "version": 3 },
                "contentChanges": [{ "text": completion_acc_ty_src }]
            }
        }),
        json!({"jsonrpc": "2.0", "id": 31, "method": "textDocument/completion", "params": { "textDocument": { "uri": doc_uri }, "position": pos_complete_acc_ty }}),
        // Dot-completion on `acc.`
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": doc_uri, "version": 4 },
                "contentChanges": [{ "text": completion_acc_inst_src }]
            }
        }),
        json!({"jsonrpc": "2.0", "id": 32, "method": "textDocument/completion", "params": { "textDocument": { "uri": doc_uri }, "position": pos_complete_acc_inst }}),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let hover_ws: Hover =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(hover_ws.contents.value.contains("func weightedSum"));
    assert!(hover_ws.contents.value.contains("weighted sum"));

    let hover_push: Hover =
        serde_json::from_value(find_response(&frames, 11)["result"].clone()).unwrap();
    assert!(hover_push.contents.value.contains("func push"));
    assert!(hover_push.contents.value.contains("running total"));

    let def_mod: Location =
        serde_json::from_value(find_response(&frames, 20)["result"].clone()).unwrap();
    assert!(
        def_mod
            .uri
            .ends_with("examples/rust_interop_demo/finch.toml"),
        "expected import stats -> finch.toml, got {}",
        def_mod.uri
    );
    assert_eq!(def_mod.range.start.line, 4);

    let def_ws: Location =
        serde_json::from_value(find_response(&frames, 21)["result"].clone()).unwrap();
    assert!(
        def_ws
            .uri
            .ends_with("examples/rust_interop_demo/rust_stats/src/lib.rs"),
        "expected stats.weightedSum -> rust_stats/src/lib.rs, got {}",
        def_ws.uri
    );
    assert_eq!(def_ws.range.start.line, 4);

    let def_acc_ty: Location =
        serde_json::from_value(find_response(&frames, 22)["result"].clone()).unwrap();
    assert!(
        def_acc_ty
            .uri
            .ends_with("examples/rust_interop_demo/rust_stats/src/lib.rs")
    );
    assert_eq!(def_acc_ty.range.start.line, 9);

    let def_acc_new: Location =
        serde_json::from_value(find_response(&frames, 23)["result"].clone()).unwrap();
    assert!(
        def_acc_new
            .uri
            .ends_with("examples/rust_interop_demo/rust_stats/src/lib.rs")
    );
    assert_eq!(def_acc_new.range.start.line, 16);

    let def_push: Location =
        serde_json::from_value(find_response(&frames, 24)["result"].clone()).unwrap();
    assert!(
        def_push
            .uri
            .ends_with("examples/rust_interop_demo/rust_stats/src/lib.rs")
    );
    assert_eq!(def_push.range.start.line, 24);

    let comp_stats: CompletionList =
        serde_json::from_value(find_response(&frames, 30)["result"].clone()).unwrap();
    let stats_labels: Vec<&str> = comp_stats.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        stats_labels.iter().any(|l| l.starts_with("weightedSum(")),
        "expected weightedSum in `stats.` completion, got: {stats_labels:?}"
    );
    assert!(
        stats_labels.contains(&"Accumulator"),
        "expected Accumulator in `stats.` completion, got: {stats_labels:?}"
    );

    let comp_acc_ty: CompletionList =
        serde_json::from_value(find_response(&frames, 31)["result"].clone()).unwrap();
    let acc_ty_labels: Vec<&str> = comp_acc_ty.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        acc_ty_labels.iter().any(|l| l.starts_with("new(")),
        "expected new(_:) in `stats.Accumulator.` completion, got: {acc_ty_labels:?}"
    );

    let comp_acc_inst: CompletionList =
        serde_json::from_value(find_response(&frames, 32)["result"].clone()).unwrap();
    let acc_inst_labels: Vec<&str> = comp_acc_inst
        .items
        .iter()
        .map(|i| i.label.as_str())
        .collect();
    assert!(
        acc_inst_labels.iter().any(|l| l.starts_with("push(")),
        "expected push(_:) in `acc.` completion, got: {acc_inst_labels:?}"
    );
    assert!(
        acc_inst_labels.iter().any(|l| l.starts_with("total(")),
        "expected total() in `acc.` completion, got: {acc_inst_labels:?}"
    );
}

#[test]
fn e2e_workspace_demo_pulse_hub_resolves_workspace_true_dependencies() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace repo root")
        .to_path_buf();
    let ws_root = repo_root.join("examples/workspace_demo");
    let main_path = ws_root.join("apps/pulse_hub/src/main.finch");
    let main_src = fs::read_to_string(&main_path).expect("read pulse_hub/src/main.finch");

    for use_single_slash in [false, true] {
        let doc_uri = if use_single_slash {
            single_slash_file_uri(&main_path)
        } else {
            path_to_file_uri(&main_path)
        };
        let ws_uri = if use_single_slash {
            single_slash_file_uri(&ws_root)
        } else {
            path_to_file_uri(&ws_root)
        };

        let (status, frames) = drive_lsp(&[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "workspaceFolders": [{ "uri": ws_uri, "name": "workspace_demo" }]
                }
            }),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": doc_uri,
                        "languageId": "finch",
                        "version": 1,
                        "text": main_src
                    }
                }
            }),
            json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
            json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
        ]);
        assert_eq!(status, ExitStatus::Clean);

        let pub_diag = frames
            .iter()
            .filter(|f| {
                f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            })
            .filter_map(|f| {
                serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
            })
            .find(|p| p.uri == doc_uri)
            .expect("publishDiagnostics for pulse_hub/src/main.finch");
        assert!(
            pub_diag.diagnostics.is_empty(),
            "expected 0 diagnostics for workspace_demo pulse_hub (single_slash={use_single_slash}), got: {:#?}",
            pub_diag.diagnostics
        );
    }
}

#[test]
fn e2e_broken_rust_binding_emits_explicit_bindgen_diagnostic_on_import() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        r#"[package]
name = "broken_ffi_app"
version = "0.1.0"

[rust.broken]
path = "does_not_exist_rs"
exports = ["foo"]
"#,
    )
    .unwrap();
    let main_path = tmp.path().join("src/main.finch");
    let main_src = "import broken\nfunc main() {}\n";
    fs::write(&main_path, main_src).unwrap();

    let doc_uri = single_slash_file_uri(&main_path);
    let (status, frames) = drive_lsp(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": doc_uri,
                    "languageId": "finch",
                    "version": 1,
                    "text": main_src
                }
            }
        }),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);

    let pub_diag = frames
        .iter()
        .filter(|f| {
            f.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
        })
        .filter_map(|f| {
            serde_json::from_value::<PublishDiagnosticsParams>(f["params"].clone()).ok()
        })
        .find(|p| p.uri == doc_uri)
        .expect("publishDiagnostics for broken_ffi_app");
    assert!(
        pub_diag
            .diagnostics
            .iter()
            .any(|d| { d.code.as_deref() == Some("E0905") && d.message.contains("[rust.broken]") }),
        "expected the compiler's E0905 for a crate it cannot inspect on `import broken`, got: {:#?}",
        pub_diag.diagnostics
    );
}

/// Opens a file in the real program, with this home folder, and answers with
/// the last diagnostics for it.
fn diagnostics_with_home(home: &std::path::Path, file: &std::path::Path) -> Vec<Value> {
    use std::process::{Command, Stdio};

    let uri = path_to_file_uri(file);
    let mut child = Command::new(env!("CARGO_BIN_EXE_finch-lsp"))
        .arg("--stdio")
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let document = json!({
        "uri": uri,
        "languageId": "finch",
        "version": 1,
        "text": fs::read_to_string(file).unwrap()
    });
    for msg in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": document}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ] {
        write_frame(&mut stdin, &msg).unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let frames = parse_output_frames(&output.stdout);
    let published = frames.iter().rev().find(|frame| {
        frame["method"] == "textDocument/publishDiagnostics" && frame["params"]["uri"] == uri
    });
    let params = &published.expect("diagnostics")["params"];
    params["diagnostics"].as_array().unwrap().clone()
}

#[test]
fn e2e_packages_from_a_stored_repository_resolve() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{rest}")
    };
    let (rev, hash) = ("ab".repeat(20), "cd".repeat(32));
    let store = format!("home/.finch/sources/{hash}");
    let lib = "pub struct Word { pub let size: Int }\npub func word() -> Word { Word(size: 1) }\n";
    let words = "[workspace]\nmembers = [\"greet\", \"words\"]\n[workspace.dependencies]\n";
    write(
        &format!("{store}/finch.toml"),
        &format!("{words}words = {{ path = \"words\" }}\n"),
    );
    write(
        &format!("{store}/greet/finch.toml"),
        &package("greet", "words = { workspace = true }\n"),
    );
    let greet = "import words\npub func greet() -> words.Word { words.word() }\n";
    write(&format!("{store}/greet/src/lib.finch"), greet);
    write(&format!("{store}/words/finch.toml"), &package("words", ""));
    write(&format!("{store}/words/src/lib.finch"), lib);

    // The sources are at the root of a workspace, and a member uses them.
    let git = "git = \"https://example.org/birds";
    write(
        "app/finch.toml",
        &format!(
            "[workspace]\nmembers = [\"tool\"]\n[sources.birds]\n{git}.git\"\nrev = \"{rev}\"\n"
        ),
    );
    write(
        "app/tool/finch.toml",
        &package("tool", "greet = { from = \"birds\" }\n"),
    );
    let main = "import greet\nfunc main() { print(f\"{greet.greet().size}\") }\n";
    write("app/tool/src/main.finch", main);
    let (home, file) = (root.join("home"), root.join("app/tool/src/main.finch"));

    let before = diagnostics_with_home(&home, &file);
    assert!(!before.is_empty(), "no lock, so the package is unknown");
    write(
        "app/finch.lock",
        &format!("[[source]]\n{git}\"\nrev = \"{rev}\"\nsha256 = \"{hash}\"\n"),
    );
    assert_eq!(diagnostics_with_home(&home, &file), Vec::<Value>::new());

    // The editor does not follow a package out of its repository either.
    write("words/finch.toml", &package("words", ""));
    // Its type has no `size`, so reading it would give an error.
    write("words/src/lib.finch", &lib.replace("size", "length"));
    let outside = format!(
        "{words}words = {{ path = \"{}\" }}\n",
        root.join("words").display()
    );
    write(&format!("{store}/finch.toml"), &outside);
    assert_eq!(diagnostics_with_home(&home, &file), Vec::<Value>::new());

    // Nor does it look at Rust code before the project allows that. With it,
    // the editor knows the type and that it has no `size`.
    let native = package("greet", "").replace(
        "[dependencies]",
        "[rust.part]\npath = \"part\"\nexports = \"*\"",
    );
    write(&format!("{store}/greet/finch.toml"), &native);
    write(
        &format!("{store}/greet/part/Cargo.toml"),
        "[package]\nname = \"part\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &format!("{store}/greet/part/src/lib.rs"),
        "pub struct Bird(i64);\nimpl Bird { pub fn new() -> Self { Self(1) } }\n",
    );
    let greet = "import part\npub func greet() -> part.Bird { part.Bird() }\n";
    write(&format!("{store}/greet/src/lib.finch"), greet);
    assert_eq!(diagnostics_with_home(&home, &file), Vec::<Value>::new());
    let project = fs::read_to_string(root.join("app/finch.toml")).unwrap();
    write("app/finch.toml", &(project + "rust = [\"greet\"]\n"));
    assert!(!diagnostics_with_home(&home, &file).is_empty());
}
