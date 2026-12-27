#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Cursor;

use finch_lsp::position::{path_to_file_uri, utf16_pos_to_byte_offset_str};
use finch_lsp::protocol::{
    CompletionList, DocumentHighlight, DocumentHighlightKind, DocumentSymbol, Hover, Location,
    NotificationMessage, Position, PublishDiagnosticsParams, RequestId, RequestMessage,
    SignatureHelp, SymbolInformation, SymbolKind,
};
use finch_lsp::transport::write_frame;
use finch_lsp::{ExitStatus, Server};
use serde_json::{Value, json};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Reusable JSON-RPC Test Harness Driving `finch_lsp::Server`
// ---------------------------------------------------------------------------

struct LspHarness {
    server: Server,
    next_id: i64,
    last_diagnostics: Vec<PublishDiagnosticsParams>,
}

impl LspHarness {
    fn new(root_uri: Option<String>) -> Self {
        let mut h = Self {
            server: Server::new(),
            next_id: 1,
            last_diagnostics: Vec::new(),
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
        let diags: Vec<PublishDiagnosticsParams> = out
            .into_iter()
            .filter(|n| n.method == "textDocument/publishDiagnostics")
            .map(|n| serde_json::from_value(n.params).unwrap())
            .collect();
        self.last_diagnostics = diags.clone();
        diags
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

    fn open_clean(&mut self, uri: &str, text: &str) {
        let diags = self.open(uri, text);
        for d in &diags {
            assert!(
                d.diagnostics.is_empty(),
                "expected 0 diagnostics for {}, got: {:#?}",
                d.uri,
                d.diagnostics
            );
        }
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

    fn references(&mut self, uri: &str, pos: Position, include_declaration: bool) -> Vec<Location> {
        let resp = self.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": pos,
                "context": { "includeDeclaration": include_declaration }
            }),
        );
        assert!(resp.error.is_none(), "references error: {:?}", resp.error);
        serde_json::from_value(resp.result.unwrap()).unwrap()
    }

    fn highlights(&mut self, uri: &str, pos: Position) -> Vec<DocumentHighlight> {
        let resp = self.request(
            "textDocument/documentHighlight",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(
            resp.error.is_none(),
            "documentHighlight error: {:?}",
            resp.error
        );
        serde_json::from_value(resp.result.unwrap()).unwrap()
    }

    fn completion(&mut self, uri: &str, pos: Position) -> CompletionList {
        let resp = self.request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(resp.error.is_none(), "completion error: {:?}", resp.error);
        serde_json::from_value(resp.result.unwrap()).unwrap()
    }

    fn signature_help(&mut self, uri: &str, pos: Position) -> Option<SignatureHelp> {
        let resp = self.request(
            "textDocument/signatureHelp",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
        );
        assert!(
            resp.error.is_none(),
            "signatureHelp error: {:?}",
            resp.error
        );
        let val = resp.result.unwrap();
        if val.is_null() {
            None
        } else {
            Some(serde_json::from_value(val).unwrap())
        }
    }

    fn document_symbols(&mut self, uri: &str) -> Vec<DocumentSymbol> {
        let resp = self.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        );
        assert!(
            resp.error.is_none(),
            "documentSymbol error: {:?}",
            resp.error
        );
        serde_json::from_value(resp.result.unwrap()).unwrap()
    }

    fn workspace_symbols(&mut self, query: &str) -> Vec<SymbolInformation> {
        let resp = self.request("workspace/symbol", json!({ "query": query }));
        assert!(
            resp.error.is_none(),
            "workspace/symbol error: {:?}",
            resp.error
        );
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
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"));
    byte_to_pos(source, byte_off)
}

fn find_pos_after(source: &str, needle: &str) -> Position {
    let byte_off = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in source"))
        + needle.len();
    byte_to_pos(source, byte_off)
}

fn find_nth_pos(source: &str, needle: &str, nth: usize) -> Position {
    let mut start = 0usize;
    for i in 0..=nth {
        let rel = source[start..]
            .find(needle)
            .unwrap_or_else(|| panic!("occurrence {i} of `{needle}` not found"));
        let abs = start + rel;
        if i == nth {
            return byte_to_pos(source, abs);
        }
        start = abs + needle.len();
    }
    panic!("occurrence {nth} of `{needle}` not found")
}

fn assert_selection_inside_range_recursive(syms: &[DocumentSymbol]) {
    for sym in syms {
        assert!(
            sym.range.start <= sym.selection_range.start
                && sym.selection_range.start <= sym.selection_range.end
                && sym.selection_range.end <= sym.range.end,
            "DocumentSymbol `{}` violated selectionRange inside range: range={:?}, selectionRange={:?}",
            sym.name,
            sym.range,
            sym.selection_range
        );
        if let Some(children) = &sym.children {
            assert_selection_inside_range_recursive(children);
        }
    }
}

fn make_single_file_session(src: &str) -> (TempDir, LspHarness, String) {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("main.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, src);
    (tmp, h, uri)
}

// ===========================================================================
// SECTION A: HOVER (`textDocument/hover`)
// ===========================================================================

#[test]
fn hover_func_ordered_labels_defaults_and_doc_comments() {
    let src = r#"struct Trip {
    pub let miles: Int
}

enum CostError {
    case negative
}

/// Computes a trip quote with an optional flat discount.
func quote(for trip: Trip, _ discount: Int = 0) -> Result<Int, CostError> {
    if trip.miles < 0 {
        return .err(.negative)
    }
    return .ok(trip.miles * 10 - discount)
}

func main() {
    let t = Trip(miles: 20)
    let _ = quote(for: t, 5)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Hover on call site
    let call_hover = h
        .hover(&uri, find_pos(src, "quote(for: t"))
        .expect("hover on call site");
    assert_eq!(call_hover.contents.kind, "markdown");
    assert!(
        call_hover.contents.value.contains(
            "func quote(for trip: Trip, _ discount: Int = ...) -> Result<Int, CostError>"
        ),
        "unexpected hover signature: {}",
        call_hover.contents.value
    );
    assert!(
        call_hover
            .contents
            .value
            .contains("Computes a trip quote with an optional flat discount."),
        "missing doc comment: {}",
        call_hover.contents.value
    );

    // Hover on declaration name
    let decl_hover = h
        .hover(&uri, find_pos(src, "quote(for trip:"))
        .expect("hover on func decl");
    assert!(
        decl_hover.contents.value.contains(
            "func quote(for trip: Trip, _ discount: Int = ...) -> Result<Int, CostError>"
        ),
        "unexpected decl hover: {}",
        decl_hover.contents.value
    );
}

#[test]
fn hover_on_exit_safe_vs_suspending_functions() {
    let src = r#"/// Pure bounded arithmetic helper.
func pureBonus(_ n: Int) -> Int {
    return n + 1
}

/// Performs network I/O and therefore may suspend.
func readGreeting(_ sock: Socket) -> Result<String, IOError> {
    return sock.readLine()
}

func driver(_ sock: Socket) {
    let _ = pureBonus(10)
    let _ = readGreeting(sock)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let pure_hover = h
        .hover(&uri, find_pos(src, "pureBonus(10)"))
        .expect("hover pureBonus");
    assert!(
        pure_hover.contents.value.contains("`onExit`-safe"),
        "expected `onExit`-safe marker on pure function, got: {}",
        pure_hover.contents.value
    );

    let io_hover = h
        .hover(&uri, find_pos(src, "readGreeting(sock)"))
        .expect("hover readGreeting");
    assert!(
        !io_hover.contents.value.contains("`onExit`-safe"),
        "suspending I/O function must NOT claim `onExit`-safe, got: {}",
        io_hover.contents.value
    );
}

#[test]
fn hover_struct_fields_computed_props_synthesized_init_and_copy() {
    let src = r#"/// A 2D point in integer coordinates.
pub struct Point {
    /// Horizontal coordinate.
    pub let x: Int
    /// Vertical coordinate.
    pub let y: Int = 0

    /// Manhattan distance from origin.
    pub var manhattan: Int {
        return self.x + self.y
    }
}

struct DefaultsDemo {
    pub let a: Int
    pub let b: Int = 0
}

func main() {
    let p = Point(x: 3, y: 4)
    let p2 = p.copy(x: 10)
    let px = p2.x
    let d = p2.manhattan
    let defDemo = DefaultsDemo(a: 1)
    print(px + d + defDemo.b)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Struct decl hover
    let h_struct = h.hover(&uri, find_pos(src, "Point {")).unwrap();
    assert!(h_struct.contents.value.contains("pub struct Point"));
    assert!(h_struct.contents.value.contains("`Send`"));
    assert!(h_struct.contents.value.contains("2D point"));

    // Synthesized memberwise init hover on `DefaultsDemo(a: 1)` (with default `= ...`)
    let h_init = h.hover(&uri, find_pos(src, "DefaultsDemo(a: 1")).unwrap();
    assert!(
        h_init
            .contents
            .value
            .contains("init(a: Int, b: Int = ...) -> DefaultsDemo"),
        "unexpected init hover: {}",
        h_init.contents.value
    );

    // Synthesized `.copy(...)` hover
    let h_copy = h.hover(&uri, find_pos(src, "copy(x: 10)")).unwrap();
    assert!(
        h_copy.contents.value.contains("func copy(")
            && h_copy.contents.value.contains("x: Int = ...")
            && h_copy.contents.value.contains("y: Int = ..."),
        "unexpected copy hover: {}",
        h_copy.contents.value
    );

    // Field hover on `p2.x`
    let h_field = h.hover(&uri, find_pos(src, "x\n    let d")).unwrap();
    assert!(
        h_field.contents.value.contains("pub let x: Int")
            && h_field.contents.value.contains("Field of `Point`")
            && h_field.contents.value.contains("Horizontal coordinate."),
        "unexpected field hover: {}",
        h_field.contents.value
    );

    // Computed property hover on `p2.manhattan` — verifies that a `///` doc comment
    // immediately following a default-valued field (`pub let y: Int = 0`) is NOT swallowed
    // by expression parsing and attaches cleanly to `manhattan`.
    let h_prop = h
        .hover(&uri, find_pos(src, "manhattan\n    let defDemo"))
        .unwrap();
    assert!(
        h_prop.contents.value.contains("pub var manhattan: Int")
            && h_prop
                .contents
                .value
                .contains("Computed property on `Point`")
            && h_prop.contents.value.contains("Manhattan distance"),
        "unexpected computed property hover: {}",
        h_prop.contents.value
    );
}

#[test]
fn hover_class_weak_var_drop_and_non_send_facts() {
    let src = r#"/// Reference-counted node with a weak parent link.
pub class Node {
    pub var id: Int
    /// Back-pointer that does not keep parent alive.
    pub weak var parent: Node? = nil
}

/// Acyclic resource with deterministic cleanup.
pub class FileHandle {
    pub var fd: Int
}

impl Drop for FileHandle {
    func drop() {}
}

func main() {
    let n = Node(id: 1)
    let p = n.parent
    let fh = FileHandle(fd: 3)
    print(fh.fd)
    let _ = p
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_node = h.hover(&uri, find_pos(src, "Node {")).unwrap();
    assert!(
        h_node.contents.value.contains("pub class Node")
            && h_node.contents.value.contains("weak var parent: Node?")
            && h_node.contents.value.contains("not `Send`"),
        "unexpected Node class hover: {}",
        h_node.contents.value
    );

    let h_weak = h.hover(&uri, find_pos(src, "parent\n    let fh")).unwrap();
    assert!(
        h_weak.contents.value.contains("weak var parent: Node?")
            && h_weak.contents.value.contains("Back-pointer"),
        "unexpected weak field hover: {}",
        h_weak.contents.value
    );

    let h_fh = h.hover(&uri, find_pos(src, "FileHandle {")).unwrap();
    assert!(
        h_fh.contents.value.contains("pub class FileHandle")
            && h_fh.contents.value.contains("implements `Drop`")
            && h_fh.contents.value.contains("not `Send`"),
        "unexpected FileHandle hover: {}",
        h_fh.contents.value
    );
}

#[test]
fn actor_completions_keep_stored_state_private() {
    let src = r#"pub actor Desk {
    var remaining: Int
}
impl Desk {
    func seats() -> Int { self.remaining }
}
func main() {
    let actor = Desk(remaining: 1)
    print(actor.seats())
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let hover = h.hover(&uri, find_pos(src, "Desk {")).unwrap();
    assert!(hover.contents.value.contains("pub actor Desk"));
    assert!(!hover.contents.value.contains("remaining"));
    let symbols = h.document_symbols(&uri);
    let desk = symbols.iter().find(|s| s.name == "Desk").unwrap();
    assert_eq!(desk.detail.as_deref(), Some("actor"));
    let client = h.completion(&uri, find_pos_after(src, "actor.")).items;
    assert!(client.iter().any(|c| c.label.starts_with("seats(")));
    assert!(client.iter().all(|c| c.label != "remaining"));
    let owner = h.completion(&uri, find_pos_after(src, "self.")).items;
    assert!(owner.iter().any(|c| c.label == "remaining"));
}

#[test]
fn move_hover_and_navigation_keep_the_marker_separate_from_the_binding() {
    let src = r#"class Batch { var size: Int }
func finish(_ batch: Batch) -> Int { batch.size }
func main() {
    let job = Batch(size: 1)
    print(finish(move job))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let marker = h.hover(&uri, find_pos(src, "move job")).unwrap();
    assert!(marker.contents.value.contains("Transfers ownership"));
    assert_eq!(marker.range.unwrap().end, find_pos_after(src, "move"));
    let arg = find_pos_after(src, "move ");
    let local = h.hover(&uri, arg).unwrap();
    assert!(local.contents.value.contains("let job: Batch"));
    let declaration = find_pos(src, "job =");
    assert_eq!(h.definition(&uri, arg).unwrap().range.start, declaration);
    let refs = h.references(&uri, declaration, false);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].range.start, arg);
}

/// The compiler makes a call from the assignment. Each name keeps its place.
#[test]
fn names_in_an_assignment_through_a_library_type_have_references() {
    let src = r#"import collections
struct Table { let map: [String: [Int]] = [:] }
impl Keyed for Table {
    func get(_ key: String) -> [Int]? { self.map[key] }
    func updating(_ key: String, _ change: ([Int]?) -> [Int]) -> Table {
        self.copy(map: self.map.updating(key, change))
    }
    func removing(_ key: String) -> Table { self }
}
func main() {
    var rooms = Table()
    let name = "hall"
    rooms[name] = (rooms[name] ?? []) + [1]
    print((rooms[name] ?? []).count)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    for (word, count) in [("rooms", 3), ("name", 3)] {
        let declaration = find_pos(src, &format!("{word} = "));
        let refs = h.references(&uri, declaration, false);
        assert_eq!(refs.len(), count, "{word}: {refs:#?}");
        let last = find_nth_pos(src, &format!("{word}]").replace("rooms]", "rooms[name]"), 1);
        let hover = h.hover(&uri, last).unwrap();
        assert!(hover.contents.value.contains(word), "{hover:#?}");
    }
}

#[test]
fn inferred_move_hint_names_the_argument_and_the_operation() {
    let src = r#"class Batch { var size: Int }
func finish(_ batch: Batch) -> Int { batch.size }
func dispatch(job batch: Batch) -> Int {
    par let size = finish(move batch)
    return size
}
func main() {
    let work = Batch(size: 1)
    print(dispatch(job: move work))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let hover = h.hover(&uri, find_pos(src, "dispatch(job:")).unwrap();
    assert!(
        hover
            .contents
            .value
            .contains("func dispatch(job batch: Batch)")
    );
    let help = h
        .signature_help(&uri, find_pos_after(src, "dispatch(job: "))
        .unwrap();
    let param = &help.signatures[0].parameters.as_ref().unwrap()[0];
    assert_eq!(param.label, "job batch: Batch");
    for text in [
        &hover.contents.value,
        &param.documentation.as_ref().unwrap().value,
    ] {
        assert!(text.contains("job: move batch"), "{text}");
        assert!(text.contains("finish(move batch)"), "{text}");
        assert!(text.contains("main.finch:4"), "{text}");
    }
}

#[test]
fn hover_payload_enum_and_cases() {
    let src = r#"/// Result of a remote fetch.
pub enum FetchOutcome {
    /// No data available.
    case empty
    /// HTTP status code and reason.
    case failed(Int, String)
}

func handle() -> FetchOutcome {
    let a = FetchOutcome.empty
    let _ = a
    return .failed(404, "not found")
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_enum = h.hover(&uri, find_pos(src, "FetchOutcome {")).unwrap();
    assert!(
        h_enum.contents.value.contains("pub enum FetchOutcome")
            && h_enum.contents.value.contains("case empty")
            && h_enum.contents.value.contains("case failed(Int, String)")
            && h_enum.contents.value.contains("Result of a remote fetch."),
        "unexpected enum hover: {}",
        h_enum.contents.value
    );

    let h_unit_case = h.hover(&uri, find_pos(src, "empty\n    let _")).unwrap();
    assert!(
        h_unit_case
            .contents
            .value
            .contains("case FetchOutcome.empty")
            && h_unit_case.contents.value.contains("No data available."),
        "unexpected unit enum case hover: {}",
        h_unit_case.contents.value
    );

    let h_payload_case = h.hover(&uri, find_pos(src, "failed(404")).unwrap();
    assert!(
        h_payload_case
            .contents
            .value
            .contains("case FetchOutcome.failed(Int, String)")
            && h_payload_case
                .contents
                .value
                .contains("HTTP status code and reason."),
        "unexpected payload enum case hover: {}",
        h_payload_case.contents.value
    );
}

#[test]
fn enum_payload_labels_agree_in_hover_and_signature_help() {
    let src = r#"enum Delivery {
    case delayed(minutes: Int, reason: String?)
}
func main() {
    let status: Delivery = .delayed(minutes: 15, reason: nil)
    let _ = status
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let hover = h.hover(&uri, find_pos(src, "delayed(minutes: 15")).unwrap();
    let help = h
        .signature_help(&uri, find_pos_after(src, ".delayed(minutes: 15, "))
        .unwrap();
    let expected = "case Delivery.delayed(minutes: Int, reason: String?)";
    assert!(hover.contents.value.contains(expected), "{hover:?}");
    assert!(help.signatures[0].label.contains(expected), "{help:?}");
    assert_eq!(help.active_parameter, Some(1));
}

#[test]
fn a_constant_of_a_type_and_a_payload_default_are_shown() {
    let src = r#"struct Bird { let weight: Int }
impl Bird {
    /// The heaviest bird that flies.
    static let heaviest = Bird(weight: 18)
}
enum Border { case line(width: Int = 1, String) }
func main() {
    let border: Border = .line("red")
    let bird = Bird.heaviest
    let _ = (border, bird)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let used = find_pos(src, "heaviest\n    let _");
    let hover = h.hover(&uri, used).unwrap().contents.value;
    assert!(hover.contains("static let heaviest: Bird"), "{hover}");
    assert!(hover.contains("The heaviest bird"), "{hover}");
    let declared = find_pos(src, "heaviest = ");
    assert_eq!(h.definition(&uri, used).unwrap().range.start, declared);
    assert_eq!(h.references(&uri, declared, true).len(), 2);

    let hover = h.hover(&uri, find_pos(src, "line(\"red")).unwrap();
    let expected = "case Border.line(width: Int = ..., String)";
    assert!(hover.contents.value.contains(expected), "{hover:?}");

    let symbols = h.document_symbols(&uri);
    let children = |name: &str| {
        let symbol = symbols.iter().find(|s| s.name == name).unwrap();
        symbol.children.clone().unwrap()
    };
    let constant = &children("impl Bird")[0];
    assert_eq!(constant.name, "heaviest");
    assert_eq!(constant.kind, SymbolKind::Constant as u8);
    let detail = children("Border")[0].detail.clone().unwrap();
    assert_eq!(detail, "(width: Int = ..., String)");
    assert_eq!(h.workspace_symbols("heaviest").len(), 1);

    let items = h
        .completion(&uri, find_pos_after(src, "let bird = Bird."))
        .items;
    let item = items.iter().find(|i| i.label == "heaviest").unwrap();
    assert_eq!(item.detail.as_deref(), Some("Bird"));
}

#[test]
fn hover_trait_associatedtype_default_method_and_typealias() {
    let src = r#"/// Container exposing an item type and summary.
pub trait Summarizable {
    associatedtype Item
    func firstItem() -> Self.Item
    /// Default summary string.
    func tag() -> String {
        return "item"
    }
}

/// Named alias for an integer score.
pub typealias Score = Int

/// Default score threshold.
pub let THRESHOLD: Score = 100

struct Bag {
    pub let value: Score
}

impl Summarizable for Bag {
    func firstItem() -> Score {
        return self.value
    }
}

func main() {
    let b = Bag(value: THRESHOLD)
    print(b.tag())
    print(b.firstItem())
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_trait = h.hover(&uri, find_pos(src, "Summarizable {")).unwrap();
    assert!(
        h_trait.contents.value.contains("pub trait Summarizable")
            && h_trait.contents.value.contains("Container exposing"),
        "unexpected trait hover: {}",
        h_trait.contents.value
    );

    let h_alias = h.hover(&uri, find_pos(src, "Score = Int")).unwrap();
    assert!(
        h_alias.contents.value.contains("pub typealias Score = Int")
            && h_alias.contents.value.contains("Named alias"),
        "unexpected typealias hover: {}",
        h_alias.contents.value
    );

    let h_mod_let = h.hover(&uri, find_pos(src, "THRESHOLD)")).unwrap();
    assert!(
        h_mod_let.contents.value.contains("pub let THRESHOLD: Int")
            && h_mod_let
                .contents
                .value
                .contains("Default score threshold."),
        "unexpected module let hover: {}",
        h_mod_let.contents.value
    );

    let h_default_method = h.hover(&uri, find_pos(src, "tag()")).unwrap();
    assert!(
        h_default_method
            .contents
            .value
            .contains("func tag() -> String"),
        "unexpected default trait method hover: {}",
        h_default_method.contents.value
    );
}

#[test]
fn hover_local_primitives_vars_and_tuples() {
    let src = r#"func demo() {
    let count = 42
    var label = "finch"
    let ratio = 3.5
    let flag = true
    let pair = (count, label)
    let labeled = (x: 1, y: "ok")
    label = "updated"
    let _ = (count, label, ratio, flag, pair, labeled)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_count = h.hover(&uri, find_pos(src, "count, label")).unwrap();
    assert!(
        h_count.contents.value.contains("let count: Int"),
        "got: {}",
        h_count.contents.value
    );

    let h_label = h.hover(&uri, find_pos(src, "label, ratio")).unwrap();
    assert!(
        h_label.contents.value.contains("var label: String"),
        "got: {}",
        h_label.contents.value
    );

    let h_ratio = h.hover(&uri, find_pos(src, "ratio, flag")).unwrap();
    assert!(
        h_ratio.contents.value.contains("let ratio: Float64"),
        "got: {}",
        h_ratio.contents.value
    );

    let h_flag = h.hover(&uri, find_pos(src, "flag, pair")).unwrap();
    assert!(
        h_flag.contents.value.contains("let flag: Bool"),
        "got: {}",
        h_flag.contents.value
    );

    let h_pair = h.hover(&uri, find_pos(src, "pair, labeled")).unwrap();
    assert!(
        h_pair.contents.value.contains("(Int, String)"),
        "got: {}",
        h_pair.contents.value
    );

    let h_labeled = h.hover(&uri, find_pos(src, "labeled)")).unwrap();
    assert!(
        h_labeled.contents.value.contains("x: Int")
            && h_labeled.contents.value.contains("y: String"),
        "got: {}",
        h_labeled.contents.value
    );
}

#[test]
fn hover_closure_parameter_in_map() {
    let src = r#"func doubleAll(_ items: [Int]) -> [Int] {
    return items.map { x in x + 1 }
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Hover on `x` inside `x + 1`
    let h_x = h
        .hover(&uri, find_pos(src, "x + 1"))
        .expect("hover on closure param use `x`");
    assert!(
        h_x.contents.value.contains("x: Int"),
        "expected closure param x: Int, got: {}",
        h_x.contents.value
    );
}

#[test]
fn hover_guard_let_shadowing_unwrapped_type() {
    let src = r#"struct User {
    pub let name: String
}

func greeting(_ user: User?) -> String {
    let _before = user
    guard let user else {
        return "anon"
    }
    return user.name
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Before `guard let`: `user` is `User?`
    let h_before = h
        .hover(&uri, find_pos(src, "user\n    guard"))
        .expect("hover user before guard let");
    assert!(
        h_before.contents.value.contains("User?"),
        "expected User? before guard let, got: {}",
        h_before.contents.value
    );

    // After `guard let user else`: shadowed `user` is unwrapped `User` (NOT `User?`)
    let h_after = h
        .hover(&uri, find_pos(src, "user.name"))
        .expect("hover user after guard let");
    assert!(
        h_after.contents.value.contains("let user: User")
            && !h_after.contents.value.contains("User?"),
        "expected unwrapped User after guard let, got: {}",
        h_after.contents.value
    );
}

#[test]
fn names_in_a_tuple_condition_have_types_and_references() {
    let src = r#"struct User { let name: String }
func find() -> (Int, User)? { nil }
func main() {
    guard let (count, user) = find() else { return }
    print(count + count)
    print(user.name)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let hover = h.hover(&uri, find_pos(src, "count, user")).unwrap();
    assert!(hover.contents.value.contains("count: Int"));
    let use_pos = find_pos(src, "count + count");
    let declared = find_pos(src, "count, user");
    assert_eq!(h.definition(&uri, use_pos).unwrap().range.start, declared);
    assert_eq!(h.references(&uri, use_pos, true).len(), 3);
    let items = h.completion(&uri, find_pos_after(src, "user.")).items;
    assert!(items.iter().any(|item| item.label == "name"));
}

#[test]
fn hover_if_let_and_match_case_let_bindings() {
    let src = r#"func inspect(_ maybeName: String?, _ outcome: Result<Int, String>) -> Int {
    if let name = maybeName {
        print(name)
    }
    return match outcome {
        case .ok(val) => val + 1
        case .err(msg) => msg.count
    }
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_name = h
        .hover(&uri, find_pos(src, "name)"))
        .expect("hover if-let name");
    assert!(
        h_name.contents.value.contains("name: String")
            && !h_name.contents.value.contains("String?"),
        "expected unwrapped String in if let, got: {}",
        h_name.contents.value
    );

    let h_val = h
        .hover(&uri, find_pos(src, "val + 1"))
        .expect("hover match .ok(val)");
    assert!(
        h_val.contents.value.contains("val: Int"),
        "expected val: Int in match arm, got: {}",
        h_val.contents.value
    );

    let h_msg = h
        .hover(&uri, find_pos(src, "msg.count"))
        .expect("hover match .err(msg)");
    assert!(
        h_msg.contents.value.contains("msg: String"),
        "expected msg: String in match arm, got: {}",
        h_msg.contents.value
    );
}

#[test]
fn hover_for_loop_item_binding() {
    let src = r#"func sumAll(_ items: [Int]) -> Int {
    var total = 0
    for item in items {
        total = total + item
    }
    return total
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_item = h
        .hover(&uri, find_pos(src, "item\n    }"))
        .expect("hover for-loop item");
    assert!(
        h_item.contents.value.contains("item: Int"),
        "expected item: Int, got: {}",
        h_item.contents.value
    );
}

#[test]
fn hover_par_let_bindings() {
    let src = r#"func compute(_ n: Int) -> Int {
    return n * 2
}

func runPar() -> Int {
    par let left = compute(10)
    par let right = compute(20)
    return left + right
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_left = h
        .hover(&uri, find_pos(src, "left + right"))
        .expect("hover par let left");
    assert!(
        h_left.contents.value.contains("par let left: Int"),
        "expected `par let left: Int`, got: {}",
        h_left.contents.value
    );
}

#[test]
fn hover_scoped_acquisition_binding() {
    let src = r#"struct Token {
    pub let id: Int
}

func openToken() -> Token {
    return Token(id: 7)
}

func releaseToken(_ t: Token) {
    let _ = t.id
}

func useScoped() -> Int {
    return scoped(acquire: { openToken() }) { tok in
        tok.id + 1
    } onExit: { tok in
        releaseToken(tok)
    }
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let h_tok = h
        .hover(&uri, find_pos(src, "tok.id + 1"))
        .expect("hover scoped acquisition binding");
    assert!(
        h_tok.contents.value.contains("tok: Token"),
        "expected `tok: Token`, got: {}",
        h_tok.contents.value
    );

    let h_exit_tok = h
        .hover(&uri, find_pos(src, "tok)\n    }"))
        .expect("hover onExit binding");
    assert!(
        h_exit_tok.contents.value.contains("tok: Token"),
        "expected `tok: Token` in onExit, got: {}",
        h_exit_tok.contents.value
    );
}

#[test]
fn hover_unified_stdlib_imports() {
    let src = r#"import math
import strings
import time
import collections
import codec
import sync
import tasks
import streams
import io
import json

func main() {
    let a = math.signum(-5)
    let b = strings.repeatString("hi", count: 2)
    let d = time.Duration.milliseconds(10)
    let c = collections.deduped([1, 1, 2])
    let f = codec.applyField(1, .missing)
    let q = sync.makeBoundedQueue<Int>(capacity: 4)
    let p = tasks.RetryPolicy(maxAttempts: 2, delay: time.Duration.milliseconds(10))
    let _ = streams.countStream([1, 2].stream())
    let r = io.isAbsolutePath("/tmp")
    let j = json.encode(a)
    let _ = (a, b, d, c, f, q, p, r, j)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    for mod_name in [
        "math",
        "strings",
        "time",
        "collections",
        "codec",
        "sync",
        "tasks",
        "streams",
        "io",
        "json",
    ] {
        let needle = format!("import {mod_name}");
        let pos = find_pos(src, &needle);
        let mod_pos = Position::new(pos.line, pos.character + "import ".len() as u32);
        let hov = h
            .hover(&uri, mod_pos)
            .unwrap_or_else(|| panic!("expected hover on `import {mod_name}`"));
        assert!(
            hov.contents.value.contains(&format!("module {mod_name}")),
            "unexpected hover for `import {mod_name}`: {}",
            hov.contents.value
        );
    }

    // Spot-check hover on calls into unified stdlib modules
    let h_signum = h.hover(&uri, find_pos(src, "signum(-5)")).unwrap();
    assert!(h_signum.contents.value.contains("func signum("));

    let h_rep = h.hover(&uri, find_pos(src, "repeatString(")).unwrap();
    assert!(h_rep.contents.value.contains("func repeatString("));

    let h_dedup = h.hover(&uri, find_pos(src, "deduped(")).unwrap();
    assert!(h_dedup.contents.value.contains("func deduped"));
}

#[test]
fn hover_out_of_bounds_whitespace_and_comments_returns_null() {
    let src = r#"// Leading comment line

/// Doc comment on main
func main() {
    let x = 1
    // trailing comment
    let _ = x
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    assert!(h.hover(&uri, Position::new(0, 5)).is_none()); // comment
    assert!(h.hover(&uri, Position::new(1, 0)).is_none()); // blank line
    assert!(h.hover(&uri, Position::new(2, 6)).is_none()); // doc comment
    assert!(h.hover(&uri, Position::new(4, 0)).is_none()); // leading spaces
    assert!(h.hover(&uri, Position::new(5, 10)).is_none()); // inner comment
    assert!(h.hover(&uri, Position::new(999, 999)).is_none()); // far OOB
    assert!(
        h.hover(
            "file:///nonexistent_virtual_file.finch",
            Position::new(0, 0)
        )
        .is_none()
    );
}

// ===========================================================================
// SECTION B: DEFINITION, REFERENCES, AND DOCUMENT HIGHLIGHTS
// ===========================================================================

#[test]
fn references_reach_annotations_closures_and_the_assigned_member() {
    let src = r#"struct Point { let x: Int }

class Log { var size: Int = 0 }

func total(_ log: Log) -> Int {
    let run = {
        var sum = 0
        let point: Point = Point(x: 2)
        let all: [Point] = [point]
        sum = all[0].x
        return sum
    }
    log.size = log.size + run()
    return log.size
}
"#;
    let (_dir, mut lsp, uri) = make_single_file_session(src);
    let mut check = |needle: &str, nth: usize, len: u32, wanted: &[&str]| {
        let found = lsp.references(&uri, find_nth_pos(src, needle, nth), true);
        let wanted: Vec<_> = wanted.iter().map(|at| find_pos_after(src, at)).collect();
        let starts: Vec<_> = found.iter().map(|hit| hit.range.start).collect();
        assert_eq!(starts, wanted, "{needle}");
        for hit in &found {
            assert_eq!(hit.range.end.character - hit.range.start.character, len);
        }
    };
    check(
        "Point",
        0,
        5,
        &[
            "struct ",
            "let point: ",
            "let point: Point = ",
            "let all: [",
        ],
    );
    check(
        "sum",
        1,
        3,
        &[
            "        var ",
            "let all: [Point] = [point]\n        ",
            "        return ",
        ],
    );
    check(
        "size",
        2,
        4,
        &[
            "class Log { var ",
            "    }\n    log.",
            "log.size = log.",
            "    return log.",
        ],
    );
}

#[test]
fn goto_and_refs_local_let_var_reads_and_writes() {
    let src = r#"func counter() -> Int {
    let step = 2
    var acc = 0
    acc = acc + step
    acc = acc + step
    return acc
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let acc_decl_line = find_pos(src, "acc = 0").line;
    let acc_use_pos = find_pos(src, "return acc");
    let acc_use_pos = Position::new(
        acc_use_pos.line,
        acc_use_pos.character + "return ".len() as u32,
    );

    // Go-to-definition from `return acc` -> `var acc = 0`
    let def = h.definition(&uri, acc_use_pos).expect("def for acc");
    assert_eq!(def.uri, uri);
    assert_eq!(def.range.start.line, acc_decl_line);

    // References & DocumentHighlights for `acc`:
    // `refs_incl` has all 6 sites (decl + 2 LHS writes + 3 reads) and `refs_excl`
    // has 5 sites (2 LHS writes + 3 reads, excluding the `var acc = 0` declaration).
    let refs_incl = h.references(&uri, acc_use_pos, true);
    let refs_excl = h.references(&uri, acc_use_pos, false);
    assert_eq!(
        refs_incl.len(),
        6,
        "expected 6 refs (decl + 2 writes + 3 reads), got: {refs_incl:#?}"
    );
    assert_eq!(
        refs_excl.len(),
        5,
        "expected 5 refs (2 writes + 3 reads, excluding decl), got: {refs_excl:#?}"
    );
    assert!(refs_incl.contains(&def));
    assert!(!refs_excl.contains(&def));

    // Document highlights include 3 Write sites (decl + 2 LHS reassignments) and 3 Read sites
    let highlights = h.highlights(&uri, acc_use_pos);
    assert_eq!(
        highlights.len(),
        6,
        "expected 6 highlights for acc, got: {highlights:#?}"
    );
    let write_count = highlights
        .iter()
        .filter(|hl| hl.kind == Some(DocumentHighlightKind::Write as u8))
        .count();
    let read_count = highlights
        .iter()
        .filter(|hl| hl.kind == Some(DocumentHighlightKind::Read as u8))
        .count();
    assert_eq!(
        write_count, 3,
        "expected 3 Write highlights: {highlights:#?}"
    );
    assert_eq!(read_count, 3, "expected 3 Read highlights: {highlights:#?}");
}

#[test]
fn goto_and_refs_params_internal_name_vs_external_label() {
    let src = r#"func scale(_ base: Int, by factor: Int) -> Int {
    let doubled = factor + factor
    return base * doubled
}

func main() {
    let _ = scale(3, by: 4)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let param_line = find_pos(src, "factor: Int").line;
    let body_factor_pos = find_pos(src, "factor + factor");

    let def = h.definition(&uri, body_factor_pos).expect("def for factor");
    assert_eq!(def.uri, uri);
    assert_eq!(def.range.start.line, param_line);

    let refs_incl = h.references(&uri, body_factor_pos, true);
    let refs_excl = h.references(&uri, body_factor_pos, false);
    assert_eq!(
        refs_excl.len(),
        2,
        "expected 2 body uses of factor: {refs_excl:#?}"
    );
    assert_eq!(
        refs_incl.len(),
        3,
        "expected decl + 2 uses of factor: {refs_incl:#?}"
    );
    assert!(
        refs_incl.iter().all(|l| l.range.start.line <= 3),
        "external label `by:` at call site must not pollute internal param refs: {refs_incl:#?}"
    );
}

#[test]
fn goto_and_refs_shadowed_guard_let_and_inner_blocks_no_leak() {
    let src = r#"func scopes(_ input: Int?) -> Int {
    let total = 10
    if true {
        let total = 99
        let _inner = total + 1
    }
    let _outerCheck = total
    guard let input else {
        return total
    }
    return input + total
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Inner `total` (line 3..4) must NOT leak to outer `total` (lines 1, 6, 8, 10)
    let inner_total_use = find_pos(src, "total + 1");
    let inner_refs = h.references(&uri, inner_total_use, true);
    assert_eq!(
        inner_refs.len(),
        2,
        "inner shadowed `total` should only match its own decl + use: {inner_refs:#?}"
    );
    for loc in &inner_refs {
        assert!(
            loc.range.start.line == 3 || loc.range.start.line == 4,
            "inner `total` leaked to line {}: {inner_refs:#?}",
            loc.range.start.line
        );
    }

    // Outer `total` must NOT include lines 3 or 4
    let outer_total_use = find_pos(src, "return total");
    let outer_total_use = Position::new(
        outer_total_use.line,
        outer_total_use.character + "return ".len() as u32,
    );
    let outer_refs = h.references(&uri, outer_total_use, true);
    assert!(
        outer_refs.len() >= 4,
        "outer `total` should have decl + 3 uses: {outer_refs:#?}"
    );
    for loc in &outer_refs {
        assert!(
            loc.range.start.line != 3 && loc.range.start.line != 4,
            "outer `total` leaked into inner shadowed block: {outer_refs:#?}"
        );
    }

    // Unwrapped `guard let input` must NOT jump back to parameter line 0
    let unwrapped_input = find_pos(src, "input + total");
    let def_unwrapped = h
        .definition(&uri, unwrapped_input)
        .expect("def for unwrapped guard let input");
    assert_eq!(
        def_unwrapped.range.start.line,
        find_pos(src, "guard let input").line,
        "unwrapped `input` should jump to `guard let input` binding, got: {def_unwrapped:?}"
    );
}

#[test]
fn goto_and_refs_struct_and_class_fields() {
    let src = r#"struct Point {
    pub let x: Int
    pub let y: Int
}

class Counter {
    pub var value: Int
}

func work() -> Int {
    let p = Point(x: 1, y: 2)
    let c = Counter(value: p.x)
    c.value = c.value + p.x
    return c.value
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // `p.x` -> `pub let x: Int`
    let px_pos = find_pos(src, "x)\n    c.value");
    let def_x = h.definition(&uri, px_pos).expect("def for Point.x");
    assert_eq!(def_x.range.start.line, find_pos(src, "x: Int").line);

    let refs_x_incl = h.references(&uri, px_pos, true);
    let refs_x_excl = h.references(&uri, px_pos, false);
    assert!(refs_x_incl.len() > refs_x_excl.len());
    assert!(
        refs_x_excl.len() >= 2,
        "expected >= 2 reads of Point.x: {refs_x_excl:#?}"
    );

    // `c.value` write + reads
    let val_pos = find_pos(src, "value\n}");
    let def_val = h.definition(&uri, val_pos).expect("def for Counter.value");
    assert_eq!(def_val.range.start.line, find_pos(src, "value: Int").line);
    let hl_val = h.highlights(&uri, val_pos);
    assert!(
        hl_val.len() >= 4,
        "expected decl + write + 2 reads of c.value: {hl_val:#?}"
    );
}

/// The word that each reference to the symbol at `at` covers, with the text
/// that follows it on its line.
fn reference_texts<'a>(h: &mut LspHarness, uri: &str, src: &'a str, at: Position) -> Vec<&'a str> {
    let found = h.references(uri, at, true);
    let highlights = h.highlights(uri, at);
    let ranges: Vec<_> = found.iter().map(|hit| hit.range).collect();
    let highlighted: Vec<_> = highlights.iter().map(|hit| hit.range).collect();
    assert_eq!(ranges, highlighted);
    let line = |at: Position| src.lines().nth(at.line as usize).unwrap();
    for range in &ranges {
        assert_eq!(range.start.line, range.end.line);
        let end = range.end.character as usize;
        let rest = &line(range.start)[end..];
        assert!(!rest.starts_with(char::is_alphanumeric), "{range:?}");
    }
    let from = |at: Position| &line(at)[at.character as usize..];
    ranges.iter().map(|range| from(range.start)).collect()
}

#[test]
fn a_label_is_found_after_one_that_ends_with_its_name() {
    let src = r#"struct Size {
    pub let max: Int
    pub let x: Int
}

class Tank {
    var max: Int
    var x: Int
}

func main() {
    let size = Size(max: 1, x: 2)
    let wide = size.copy(max: 3, x: size.max)
    let maybe: Size? = .some(wide)
    let last = maybe?.copy(max: 4, x: 5)
    let tank = Tank(max: 6, x: 7)
    print(last?.x ?? tank.x)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let field = find_pos_after(src, "Size(max: 1, ");
    let expected = ["x: Int", "x: 2)", "x: size.max)", "x: 5)", "x ?? tank.x)"];
    assert_eq!(reference_texts(&mut h, &uri, src, field), expected);
    let field = find_pos_after(src, "Tank(max: 6, ");
    let expected = ["x: Int", "x: 7)", "x)"];
    assert_eq!(reference_texts(&mut h, &uri, src, field), expected);
    let hover = h.hover(&uri, find_pos(src, "x: 2)")).unwrap();
    assert!(hover.contents.value.contains("let x: Int"), "{hover:#?}");
}

#[test]
fn a_member_is_found_beside_other_words_that_contain_its_name() {
    let src = r#"enum Mood {
    case some(Int)
    case calm
}

struct Person {
    pub let name: String
}

impl Person {
    static func on(_ day: Int) -> Person { Person(name: f"{day}") }
    func rename(rename: String) -> Person { self.copy(name: rename) }
}

func level(_ mood: Mood = .calm) -> Int {
    match mood {
        case .some(awesome) => awesome
        case .calm => 0
    }
}

func main() {
    let awesome = 1
    let person = Person.on(awesome)
    let rename = person.rename(rename: person.name)
    print(rename.name)
    print(level(.some(awesome)) + level())
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let mut check = |declared: &str, expected: &[&str]| {
        let at = find_pos(src, declared);
        assert_eq!(reference_texts(&mut h, &uri, src, at), expected);
    };
    check(
        "some(Int)",
        &[
            "some(Int)",
            "some(awesome) => awesome",
            "some(awesome)) + level())",
        ],
    );
    // `level()` uses the default, but does not name the case.
    check("calm\n}", &["calm", "calm => 0"]);
    check(
        "on(_ day",
        &[
            r#"on(_ day: Int) -> Person { Person(name: f"{day}") }"#,
            "on(awesome)",
        ],
    );
    check(
        "rename(rename: String",
        &[
            "rename(rename: String) -> Person { self.copy(name: rename) }",
            "rename(rename: person.name)",
        ],
    );
}

/// The names in `if let` are found like those of any other pattern. The
/// optional that the condition opens adds no use of its own.
#[test]
fn the_names_of_an_if_let_are_found_with_their_uses() {
    let src = r#"func place() -> (Int, Int)? { .some((1, 2)) }

func main() {
    let bird: String? = .some("wren")
    if let name = bird { print(name) }
    if let bird { print(bird) }
    if let (row, seat) = place() { print(row + seat) }
    print(bird?.trimmed() == nil)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let mut check = |at: &str, expected: &[&str]| {
        let at = find_pos_after(src, at);
        assert_eq!(reference_texts(&mut h, &uri, src, at), expected, "{at:?}");
    };
    check("if let ", &["name = bird { print(name) }", "name) }"]);
    check("print(na", &["name = bird { print(name) }", "name) }"]);
    check(
        "if let (",
        &[
            "row, seat) = place() { print(row + seat) }",
            "row + seat) }",
        ],
    );
    check(
        "(row, ",
        &["seat) = place() { print(row + seat) }", "seat) }"],
    );
}

/// A call is a reference to a type only where it writes a name for the type.
#[test]
fn a_type_is_found_in_the_calls_that_write_its_name() {
    let src = r#"enum Mood {
    case some(Int)
    case calm
}

enum Either<L, R> {
    case left(L)
    case right(R)
}

struct Size {
    pub let max: Int
    pub let x: Int
}

class Tank {
    var x: Int
}

typealias Extent = Size

func level(_ mood: Mood) -> Int { 0 }

func main() {
    let mood = Mood.some(1)
    print(level(mood) + level(.some(2)))
    let either = Either<Int, String>.left(3)
    let size = Size(max: 1, x: 2)
    let copied = size.copy(x: 3)
    let extent = Extent(max: 4, x: 5)
    let tank = Tank(x: 6)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let mut check = |declared: &str, expected: &[&str]| {
        let at = find_pos_after(src, declared);
        assert_eq!(reference_texts(&mut h, &uri, src, at), expected);
    };
    check("enum ", &["Mood {", "Mood) -> Int { 0 }", "Mood.some(1)"]);
    check(
        "}\n\nenum ",
        &["Either<L, R> {", "Either<Int, String>.left(3)"],
    );
    // An alias in a call stands for its type.
    check(
        "struct ",
        &[
            "Size {",
            "Size",
            "Size(max: 1, x: 2)",
            "Extent(max: 4, x: 5)",
        ],
    );
    check("class ", &["Tank {", "Tank(x: 6)"]);
}

#[test]
fn a_type_of_another_module_is_found_behind_the_module() {
    let main = r#"import shapes_app.shapes

func main() {
    let mood = shapes.Mood.some(1)
    let size = shapes.Size(x: 2)
}
"#;
    let shapes = r#"pub enum Mood {
    case some(Int)
}

pub struct Size {
    pub let x: Int
}
"#;
    let tmp = TempDir::new().unwrap();
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"shapes_app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let uris = [("shapes/shapes.finch", shapes), ("main.finch", main)].map(|(name, text)| {
        let path = tmp.path().join("src").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path_to_file_uri(&path)
    });
    h.open_clean(&uris[0], shapes);
    h.open_clean(&uris[1], main);
    for name in ["Mood", "Size"] {
        let found = h.references(&uris[0], find_pos(shapes, name), false);
        let [hit] = found.as_slice() else {
            panic!("{name}: {found:#?}");
        };
        let start = find_pos(main, name);
        assert_eq!((&hit.uri, hit.range.start), (&uris[1], start));
        assert_eq!(hit.range.end.character, start.character + 4);
    }
}

/// An operator writes no name, so the whole of it stands for the method.
#[test]
fn an_operator_is_a_reference_to_its_method() {
    let src = r#"struct Meters {
    let n: Int
}

impl Addable for Meters {
    func adding(_ other: Meters) -> Meters { Meters(n: self.n + other.n) }
}

func main() {
    let one = Meters(n: 1)
    let two = one.adding(one)
    let three = one + two
    print(three.n)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let method = find_pos(src, "adding(_ other");
    let expected = [
        "adding(_ other: Meters) -> Meters { Meters(n: self.n + other.n) }",
        "adding(one)",
        "one + two",
    ];
    assert_eq!(reference_texts(&mut h, &uri, src, method), expected);
    let sign = h.definition(&uri, find_pos(src, "+ two")).unwrap();
    assert_eq!(sign.range.start, method);
}

#[test]
fn optional_reads_find_the_original_field_and_getter() {
    let src = r#"struct Parcel {
    pub let label: String
    pub var size: Int { self.label.count }
}

func read(_ box: Parcel?) -> Int {
    let description = box?.label
    return box?.size ?? 0
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let read = find_pos_after(src, "description = box?.");
    let label = h.definition(&uri, read).expect("definition of label");
    assert_eq!(label.range.start.line, find_pos(src, "label: String").line);
    let refs = h.references(&uri, label.range.start, false);
    assert!(refs.iter().any(|loc| loc.range.start == read), "{refs:?}");
    let access = find_pos_after(src, "return box?.");
    let getter = h.definition(&uri, access).expect("definition of size");
    assert_eq!(getter.range.start.line, find_pos(src, "size: Int").line);
}

#[test]
fn goto_and_refs_impl_methods_and_static_factory() {
    let src = r#"struct Point {
    pub let x: Int
    pub let y: Int
}

impl Point {
    pub static func origin() -> Point {
        return Point(x: 0, y: 0)
    }

    pub func shifted(dx: Int, dy: Int) -> Point {
        return Point(x: self.x + dx, y: self.y + dy)
    }
}

func main() {
    let a = Point.origin()
    let b = a.shifted(dx: 3, dy: 4)
    let c = b.shifted(dx: 1, dy: 1)
    print(c.x)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Static factory `Point.origin()`
    let origin_call = find_pos(src, "origin()\n");
    let def_origin = h.definition(&uri, origin_call).expect("def for origin");
    assert_eq!(
        def_origin.range.start.line,
        find_pos(src, "func origin()").line
    );
    let refs_origin = h.references(&uri, origin_call, true);
    assert_eq!(
        refs_origin.len(),
        2,
        "decl + 1 call for origin: {refs_origin:#?}"
    );

    // Instance method `a.shifted(...)`
    let shifted_call = find_pos(src, "shifted(dx: 3");
    let def_shifted = h.definition(&uri, shifted_call).expect("def for shifted");
    assert_eq!(
        def_shifted.range.start.line,
        find_pos(src, "func shifted(").line
    );
    let refs_shifted_incl = h.references(&uri, shifted_call, true);
    let refs_shifted_excl = h.references(&uri, shifted_call, false);
    assert_eq!(
        refs_shifted_excl.len(),
        2,
        "2 calls to shifted: {refs_shifted_excl:#?}"
    );
    assert_eq!(
        refs_shifted_incl.len(),
        3,
        "decl + 2 calls to shifted: {refs_shifted_incl:#?}"
    );
}

#[test]
fn goto_and_refs_enum_cases_qualified_and_leading_dot() {
    let src = r#"enum CostError {
    case noFlight
    case capped(Int)
}

func check(_ flag: Bool) -> Result<Int, CostError> {
    let e1 = CostError.noFlight
    let _ = e1
    if flag {
        return .err(.noFlight)
    }
    return .err(.capped(50))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let case_decl_line = find_pos(src, "case noFlight").line;

    // Qualified `CostError.noFlight`
    let qual_pos = find_pos(src, "noFlight\n    let _");
    let def_qual = h
        .definition(&uri, qual_pos)
        .expect("def for CostError.noFlight");
    assert_eq!(def_qual.range.start.line, case_decl_line);

    // Leading-dot `.noFlight`
    let dot_pos = find_pos(src, "noFlight)");
    let def_dot = h.definition(&uri, dot_pos).expect("def for .noFlight");
    assert_eq!(def_dot.range.start.line, case_decl_line);

    // References must find decl + qualified + leading-dot!
    let refs_incl = h.references(&uri, dot_pos, true);
    let refs_excl = h.references(&uri, dot_pos, false);
    assert_eq!(
        refs_excl.len(),
        2,
        "expected qualified + leading-dot refs: {refs_excl:#?}"
    );
    assert_eq!(refs_incl.len(), 3, "expected decl + 2 refs: {refs_incl:#?}");
}

#[test]
fn goto_and_refs_trait_methods_and_impl_trait_for_type() {
    let src = r#"trait Printable {
    func render() -> String
}

struct Badge {
    pub let text: String
}

impl Printable for Badge {
    func render() -> String {
        return self.text
    }
}

func show<T: Printable>(_ item: T) -> String {
    return item.render()
}

func main() {
    let b = Badge(text: "ok")
    print(b.render())
    print(show(b))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Concrete trait conformance call `b.render()` -> jumps to `impl Printable for Badge` method
    let concrete_call = find_pos(src, "render())");
    let def_concrete = h
        .definition(&uri, concrete_call)
        .expect("def for b.render()");
    assert_eq!(
        def_concrete.range.start.line,
        find_nth_pos(src, "func render()", 1).line
    );

    // Generic trait call `item.render()` -> jumps to trait method decl
    let generic_call = find_pos(src, "render()\n}");
    let def_generic = h
        .definition(&uri, generic_call)
        .expect("def for item.render()");
    assert_eq!(
        def_generic.range.start.line,
        find_nth_pos(src, "func render()", 0).line
    );

    // References for trait `Printable` across decl, impl, generic bound
    let trait_pos = find_pos(src, "Printable for");
    let refs_trait = h.references(&uri, trait_pos, true);
    assert!(
        refs_trait.len() >= 3,
        "expected decl + impl + bound refs for Printable: {refs_trait:#?}"
    );
}

#[test]
fn goto_and_refs_cross_file_src_subdirectories() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/net")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let client_path = tmp.path().join("src/net/client.finch");
    let client_src = r#"pub struct Endpoint {
    pub let host: String
    pub let port: Int
}

pub func connect(to ep: Endpoint) -> String {
    return ep.host
}
"#;
    fs::write(&client_path, client_src).unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import myapp.net

func main() {
    let ep = net.Endpoint(host: "localhost", port: 8080)
    let h = net.connect(to: ep)
    print(h)
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let client_uri = path_to_file_uri(&client_path);

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&main_uri, main_src);

    // Cross-file definition on `net.connect` -> `src/net/client.finch`
    let connect_pos = find_pos(main_src, "connect(to:");
    let def_connect = h
        .definition(&main_uri, connect_pos)
        .expect("cross-file def");
    assert!(def_connect.uri.ends_with("src/net/client.finch"));
    assert_eq!(
        def_connect.range.start.line,
        find_pos(client_src, "func connect").line
    );

    // Cross-file references for `Endpoint` span BOTH `client.finch` and `main.finch`
    let ep_pos = find_pos(main_src, "Endpoint(host:");
    let refs_incl = h.references(&main_uri, ep_pos, true);
    let refs_excl = h.references(&main_uri, ep_pos, false);
    assert!(refs_incl.iter().any(|l| l.uri.ends_with("client.finch")));
    assert!(refs_incl.iter().any(|l| l.uri.ends_with("main.finch")));
    assert!(refs_incl.len() > refs_excl.len());

    // `documentHighlight` stays strictly in `main.finch` (does NOT include `client.finch` spans)
    let main_hl = h.highlights(&main_uri, ep_pos);
    assert!(!main_hl.is_empty());
    // And checking from `client.finch`
    let client_hl = h.highlights(&client_uri, find_pos(client_src, "Endpoint {"));
    assert!(client_hl.len() >= 2);
}

/// A bare type name means what it means to the compiler: a type of the
/// module, of the prelude or of an imported standard module. A public type
/// of another imported module needs its module name.
#[test]
fn a_bare_type_of_an_imported_module_resolves_only_from_the_standard_library() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/net")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let client_src = "pub struct Endpoint {\n    pub let port: Int\n}\n";
    fs::write(tmp.path().join("src/net/client.finch"), client_src).unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import myapp.net
import time

func port(_ known: net.Endpoint, _ bare: Endpoint, _ limit: Duration) -> Int {
    return known.port
}
"#;
    fs::write(&main_path, main_src).unwrap();
    let main_uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let reported = h.open(&main_uri, main_src);
    let codes: Vec<_> = (reported.iter().flat_map(|d| &d.diagnostics))
        .map(|d| format!("{:?}", d.code))
        .collect();
    assert_eq!(codes.len(), 1, "only the bare `Endpoint`: {codes:?}");

    let qualified = h.definition(&main_uri, find_pos(main_src, "Endpoint, _ bare"));
    let qualified = qualified.expect("a type after its module name");
    assert!(qualified.uri.ends_with("src/net/client.finch"));
    assert!(
        h.definition(&main_uri, find_pos(main_src, "Endpoint, _ limit"))
            .is_none(),
        "the compiler does not find a bare `Endpoint` either"
    );
    assert!(
        h.hover(&main_uri, find_pos(main_src, "Duration"))
            .is_some_and(|hover| hover.contents.value.contains("Duration")),
        "a type of an imported standard module needs no module name"
    );
}

#[test]
fn goto_and_refs_local_path_dependency_package() {
    let tmp = TempDir::new().unwrap();

    // Local dependency package `util`
    let util_dir = tmp.path().join("util");
    fs::create_dir_all(util_dir.join("src")).unwrap();
    fs::write(
        util_dir.join("finch.toml"),
        "[package]\nname = \"util\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let util_lib_path = util_dir.join("src/lib.finch");
    let util_src = r#"/// Doubles an integer value.
pub func double(_ n: Int) -> Int {
    return n * 2
}
"#;
    fs::write(&util_lib_path, util_src).unwrap();

    // App package depending on `util`
    let app_dir = tmp.path().join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("finch.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nutil = { path = \"../util\" }\n",
    )
    .unwrap();
    let app_main_path = app_dir.join("src/main.finch");
    let app_src = r#"import util

func main() {
    let x = util.double(21)
    print(x)
}
"#;
    fs::write(&app_main_path, app_src).unwrap();

    let app_uri = path_to_file_uri(&app_main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(&app_dir)));
    h.open_clean(&app_uri, app_src);

    let call_pos = find_pos(app_src, "double(21)");
    let def = h
        .definition(&app_uri, call_pos)
        .expect("def into dep package");
    assert!(
        def.uri.ends_with("util/src/lib.finch"),
        "expected jump into util/src/lib.finch, got {}",
        def.uri
    );
    assert_eq!(def.range.start.line, find_pos(util_src, "func double").line);

    let hov = h.hover(&app_uri, call_pos).expect("hover on dep func");
    assert!(
        hov.contents
            .value
            .contains("pub func double(_ n: Int) -> Int")
    );
    assert!(hov.contents.value.contains("Doubles an integer value."));

    let refs = h.references(&app_uri, call_pos, true);
    assert!(refs.iter().any(|l| l.uri.ends_with("util/src/lib.finch")));
    assert!(refs.iter().any(|l| l.uri.ends_with("app/src/main.finch")));
}

#[test]
fn packed_files_of_a_package_and_of_its_library_resolve() {
    let tmp = TempDir::new().unwrap();
    for (name, rest) in [
        ("wren", ""),
        ("app", "[dependencies]\nwren = { path = \"../wren\" }\n"),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[files]\n{name}_pages = \"public\"\n{rest}"
        );
        fs::write(dir.join("finch.toml"), manifest).unwrap();
    }
    fs::write(
        tmp.path().join("wren/src/lib.finch"),
        "pub func one() -> Int { 1 }\n",
    )
    .unwrap();
    let main = tmp.path().join("app/src/main.finch");
    let text = "import app.app_pages\nimport wren.wren_pages\n\nfunc main() {\n    print(app_pages.root().readString(\"a\").isOk)\n    print(wren_pages.root().readString(\"a\").isOk)\n}\n";
    fs::write(&main, text).unwrap();
    let uri = path_to_file_uri(&main);
    let mut h = LspHarness::new(Some(path_to_file_uri(&tmp.path().join("app"))));
    h.open_clean(&uri, text);
    for (call, manifest) in [
        ("root().readString", "app/finch.toml"),
        ("root().readString(\"a\").isOk)\n}", "wren/finch.toml"),
    ] {
        let at = find_pos(text, call);
        let hover = h.hover(&uri, at).expect("hover");
        let shown = &hover.contents.value;
        assert!(shown.contains("pub func root() -> Root"), "{shown}");
        assert!(
            shown.contains("The files that this program carries."),
            "{shown}"
        );
        // The entry in the manifest is what makes the module.
        let def = h.definition(&uri, at).expect("definition");
        assert!(def.uri.ends_with(manifest), "{}", def.uri);
    }
}

#[test]
fn goto_and_hover_rust_ffi_crate_bindings() {
    let tmp = TempDir::new().unwrap();

    let rust_dir = tmp.path().join("my_rust_crate");
    fs::create_dir_all(rust_dir.join("src")).unwrap();
    fs::write(
        rust_dir.join("Cargo.toml"),
        "[package]\nname = \"my_rust_crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    let rust_lib_src = r#"/// Computes a scaled offset in Rust.
pub fn compute(base: i64, delta: i64) -> i64 {
    base * 10 + delta
}

/// Opaque counter handle allocated on the Rust heap.
pub struct Handle {
    value: i64,
}

impl Handle {
    /// Constructs a new Handle initialized with `initial`.
    pub fn new(initial: i64) -> Self {
        Self { value: initial }
    }

    /// Reads the current integer value from the Handle.
    pub fn get(&self) -> i64 {
        self.value
    }
}
"#;
    fs::write(rust_dir.join("src/lib.rs"), rust_lib_src).unwrap();

    let app_dir = tmp.path().join("ffi_app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("finch.toml"),
        r#"[package]
name = "ffi_app"
version = "0.1.0"

[rust.my_rust]
crate = "my_rust_crate"
path = "../my_rust_crate"
exports = ["compute", "Handle", "Handle::new", "Handle::get"]
"#,
    )
    .unwrap();

    let main_path = app_dir.join("src/main.finch");
    let main_src = r#"import my_rust

func main() {
    let c = my_rust.compute(4, 2)
    let h = my_rust.Handle.new(c)
    let v = h.get()
    print(v)
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(&app_dir)));
    h.open_clean(&main_uri, main_src);

    // 1. `import my_rust` -> jumps to `[rust.my_rust]` in `finch.toml`
    let def_mod = h
        .definition(&main_uri, find_pos(main_src, "my_rust\n"))
        .expect("def for import my_rust");
    assert!(
        def_mod.uri.ends_with("ffi_app/finch.toml"),
        "expected finch.toml, got {}",
        def_mod.uri
    );

    // 2. `my_rust.compute` -> jumps to `lib.rs` and hovers mapped Finch types + Rust docstring
    let pos_compute = find_pos(main_src, "compute(4");
    let def_compute = h
        .definition(&main_uri, pos_compute)
        .expect("def for compute");
    assert!(def_compute.uri.ends_with("my_rust_crate/src/lib.rs"));
    assert_eq!(def_compute.range.start.line, 1);

    let hov_compute = h.hover(&main_uri, pos_compute).expect("hover for compute");
    assert!(
        hov_compute.contents.value.contains("func compute(")
            && hov_compute.contents.value.contains("Int")
            && hov_compute.contents.value.contains("scaled offset in Rust"),
        "unexpected FFI compute hover: {}",
        hov_compute.contents.value
    );

    // 3. `my_rust.Handle` -> jumps to `pub struct Handle` in `lib.rs`
    let pos_handle = find_pos(main_src, "Handle.new");
    let def_handle = h.definition(&main_uri, pos_handle).expect("def for Handle");
    assert!(def_handle.uri.ends_with("my_rust_crate/src/lib.rs"));
    assert_eq!(def_handle.range.start.line, 6);

    // 4. `Handle.new` -> jumps to `pub fn new` in `lib.rs`
    let pos_new = find_pos(main_src, "new(c)");
    let def_new = h
        .definition(&main_uri, pos_new)
        .expect("def for Handle.new");
    assert!(def_new.uri.ends_with("my_rust_crate/src/lib.rs"));
    assert_eq!(def_new.range.start.line, 12);

    // 5. `h.get()` -> jumps to `pub fn get` in `lib.rs` and shows Rust docstring
    let pos_get = find_pos(main_src, "get()");
    let def_get = h.definition(&main_uri, pos_get).expect("def for h.get()");
    assert!(def_get.uri.ends_with("my_rust_crate/src/lib.rs"));
    assert_eq!(def_get.range.start.line, 17);

    let hov_get = h.hover(&main_uri, pos_get).expect("hover for h.get()");
    assert!(
        hov_get.contents.value.contains("func get()")
            && hov_get.contents.value.contains("-> Int")
            && hov_get.contents.value.contains("current integer value"),
        "unexpected FFI get hover: {}",
        hov_get.contents.value
    );
}

/// The editor leads to the item that was bound. Another module can declare
/// the same name, and `#[cfg]` can leave a declaration out.
#[test]
fn rust_definition_is_the_bound_item_among_equal_names() {
    let tmp = TempDir::new().unwrap();
    let app = tmp.path().join("app");
    let write = |file: &str, text: &str| {
        let path = app.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[rust.native]\ncrate = \"native_rs\"\npath = \"rust\"\nexports = \"*\"\n",
    );
    write(
        "rust/Cargo.toml",
        "[package]\nname = \"native_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(
        "rust/src/lib.rs",
        r#"mod a_hidden;
pub mod shape;

/// Never built on these targets.
#[cfg(windows)]
pub fn measure() -> i64 { 0 }

/// Measures the bound handle.
pub fn measure() -> i64 { 1 }
"#,
    );
    write(
        "rust/src/a_hidden.rs",
        "/// A private handle.\nstruct Handle;\nimpl Handle {\n    /// A private reader.\n    fn get(&self) -> i64 { 0 }\n}\n",
    );
    write(
        "rust/src/shape.rs",
        r#"const OPEN: &str = "{";

/// The bound handle.
pub struct Handle { n: i64 }

impl Handle {
    pub fn new() -> Self { Self { n: 1 } }
    /// Reads the bound handle.
    pub fn get(&self) -> i64 { self.n }
}
"#,
    );
    let source = "import native\n\nfunc main() {\n    let made = native.Handle.new()\n    print(made.get() + native.measure())\n}\n";
    write("src/main.finch", source);

    let uri = path_to_file_uri(&app.join("src/main.finch"));
    let mut h = LspHarness::new(Some(path_to_file_uri(&app)));
    h.open_clean(&uri, source);
    for (place, file, line, columns, doc) in [
        ("Handle.new", "shape.rs", 3, 11..17, "The bound handle."),
        ("get()", "shape.rs", 8, 11..14, "Reads the bound handle."),
        (
            "measure()",
            "lib.rs",
            8,
            7..14,
            "Measures the bound handle.",
        ),
    ] {
        let pos = find_pos(source, place);
        let found = h.definition(&uri, pos).expect(place);
        assert!(found.uri.ends_with(file), "{place}: {}", found.uri);
        let range = found.range;
        assert_eq!((range.start.line, range.end.line), (line, line), "{place}");
        assert_eq!(
            range.start.character..range.end.character,
            columns,
            "{place}"
        );
        let hover = h.hover(&uri, pos).expect(place).contents.value;
        assert!(hover.contains(doc), "{place}: {hover}");
    }
}

#[test]
fn one_alias_in_two_packages_leads_to_the_rust_part_of_each() {
    let tmp = TempDir::new().unwrap();
    let source = "import dep\nimport native\n\nfunc main() {\n    let made = native.Handle.new()\n    print(made.get() + dep.number())\n}\n";
    let dep_source = "import native\n\npub func number() -> Int { native.Handle.new().other() }\n";
    for (name, method, dependencies, file, text) in [
        (
            "app",
            "get",
            "[dependencies]\ndep = { path = \"../dep\" }\n",
            "main",
            source,
        ),
        ("dep", "other", "", "lib", dep_source),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("rust/src")).unwrap();
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependencies}[rust.native]\ncrate = \"{name}_rs\"\npath = \"rust\"\nexports = \"*\"\n"
        );
        fs::write(dir.join("finch.toml"), manifest).unwrap();
        fs::write(
            dir.join("rust/Cargo.toml"),
            format!("[package]\nname = \"{name}_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(
            dir.join("rust/src/lib.rs"),
            format!(
                "pub struct Handle {{ n: i64 }}\nimpl Handle {{\n    pub fn new() -> Self {{ Self {{ n: 1 }} }}\n    pub fn {method}(&self) -> i64 {{ self.n }}\n}}\n"
            ),
        )
        .unwrap();
        fs::write(dir.join(format!("src/{file}.finch")), text).unwrap();
    }
    let app = tmp.path().join("app");
    let uri = path_to_file_uri(&app.join("src/main.finch"));
    let mut h = LspHarness::new(Some(path_to_file_uri(&app)));
    h.open_clean(&uri, source);
    for (place, file) in [
        ("native\n", "app/finch.toml"),
        ("Handle.new", "app/rust/src/lib.rs"),
        ("new()", "app/rust/src/lib.rs"),
        ("get()", "app/rust/src/lib.rs"),
    ] {
        let found = h.definition(&uri, find_pos(source, place)).expect(place);
        assert!(found.uri.ends_with(file), "{place}: {}", found.uri);
    }
}

#[test]
fn document_highlight_and_refs_on_whitespace_return_empty() {
    let src = "func main() {\n    // comment\n    let x = 1\n    let _ = x\n}\n";
    let (_tmp, mut h, uri) = make_single_file_session(src);

    assert!(h.highlights(&uri, Position::new(1, 8)).is_empty());
    assert!(h.references(&uri, Position::new(1, 8), true).is_empty());
    assert!(h.definition(&uri, Position::new(1, 8)).is_none());
    assert!(h.highlights(&uri, Position::new(99, 99)).is_empty());
}

#[test]
fn goto_definition_on_typealias_and_module_let() {
    let src = r#"typealias Millis = Int
let DEFAULT_TIMEOUT: Millis = 5000

func readTimeout() -> Millis {
    return DEFAULT_TIMEOUT
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let def_alias = h
        .definition(&uri, find_pos(src, "Millis {"))
        .expect("def for typealias Millis");
    assert_eq!(def_alias.range.start.line, 0);

    let def_const = h
        .definition(&uri, find_pos(src, "DEFAULT_TIMEOUT\n}"))
        .expect("def for module let DEFAULT_TIMEOUT");
    assert_eq!(def_const.range.start.line, 1);
}

#[test]
fn goto_definition_on_an_associated_type_name() {
    let src = r#"trait Shelf {
    associatedtype Volume
    func first() -> Self.Volume
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let at = find_pos(src, "Volume\n");
    let def = h
        .definition(&uri, at)
        .expect("definition of associatedtype Volume");
    assert_eq!((def.range.start, def.range.end.line), (at, 1));
    assert_eq!(def.range.end.character, at.character + 6);
}

#[test]
fn references_include_declaration_false_excludes_decl_location() {
    let src = r#"struct Boxed {
    pub let val: Int
}

enum Flag {
    case active
    case idle
}

func make(_ n: Int) -> Boxed {
    return Boxed(val: n)
}

func main() {
    let b = make(1)
    let f = Flag.active
    let _ = (b.val, f)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    for (label, pos) in [
        ("struct Boxed", find_pos(src, "Boxed(val:")),
        ("field val", find_pos(src, "val, f)")),
        ("enum case active", find_pos(src, "active\n    let _")),
        ("func make", find_pos(src, "make(1)")),
        ("param n", find_pos(src, "val: n)")),
        ("local b", find_pos(src, "b.val")),
    ] {
        let decl = h
            .definition(&uri, pos)
            .unwrap_or_else(|| panic!("missing decl for {label}"));
        let with_decl = h.references(&uri, pos, true);
        let without_decl = h.references(&uri, pos, false);

        assert!(
            with_decl.contains(&decl),
            "{label}: includeDeclaration=true must contain decl {decl:?}; got {with_decl:#?}"
        );
        assert!(
            !without_decl.contains(&decl),
            "{label}: includeDeclaration=false must exclude decl {decl:?}; got {without_decl:#?}"
        );
        assert_eq!(
            with_decl.len(),
            without_decl.len() + 1,
            "{label}: expected exactly 1 extra location for decl"
        );
    }
}

// ===========================================================================
// SECTION C: COMPLETIONS (`textDocument/completion`)
// ===========================================================================

#[test]
fn completion_incomplete_dot_at_eof() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("eof_dot.finch");
    let good = r#"struct User {
    pub let name: String
    pub let age: Int
}

impl User {
    pub func greet() -> String {
        return self.name
    }
}

func main() {
    let user = User(name: "Ada", age: 36)
    let _ = user.name
}
"#;
    fs::write(&path, good).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, good);

    // Incomplete dot right at EOF (no closing brace!)
    let eof_src = r#"struct User {
    pub let name: String
    pub let age: Int
}

impl User {
    pub func greet() -> String {
        return self.name
    }
}

func main() {
    let user = User(name: "Ada", age: 36)
    user."#;
    h.change_full(&uri, 2, eof_src);

    let comp = h.completion(&uri, find_pos_after(eof_src, "    user."));
    let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(labels.contains(&"name"), "missing name: {labels:?}");
    assert!(labels.contains(&"age"), "missing age: {labels:?}");
    assert!(
        labels.iter().any(|l| l.starts_with("copy")),
        "missing copy: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with("greet()")),
        "missing greet(): {labels:?}"
    );
}

#[test]
fn completion_incomplete_dot_mid_function_above_next_stmt_and_brace() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("mid_dot.finch");
    let src_mid = r#"struct User {
    pub let name: String
    pub let score: Int
}

func makeUser() -> User {
    return User(name: "Lin", score: 10)
}

func demo() {
    let user = makeUser()
    user.
    let next = 1
    let _ = next
}

func demoBeforeBrace() {
    makeUser().
}
"#;
    fs::write(&path, src_mid).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    // Open directly in broken incomplete state (no prior `last_good`!) to prove patched-text probe works!
    let _ = h.open(&uri, src_mid);

    let comp_mid = h.completion(&uri, find_pos_after(src_mid, "    user."));
    let labels_mid: Vec<&str> = comp_mid.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels_mid.contains(&"name") && labels_mid.contains(&"score"),
        "expected patched probe recovery above `let next = 1`, got: {labels_mid:?}"
    );

    let comp_call = h.completion(&uri, find_pos_after(src_mid, "    makeUser()."));
    let labels_call: Vec<&str> = comp_call.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        labels_call.contains(&"name") && labels_call.contains(&"score"),
        "expected patched probe recovery on `makeUser().` before `}}`, got: {labels_call:?}"
    );
}

#[test]
fn completion_struct_and_class_visibility_same_vs_other_module() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/secret")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"vispkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let vault_path = tmp.path().join("src/secret/vault.finch");
    let vault_src = r#"pub struct Vault {
    pub let label: String
    let pin: Int = 1234
}

impl Vault {
    pub func inspect() -> String {
        return self.label
    }

    func internalPin() -> Int {
        return self.pin
    }
}

func sameModTest() {
    let v = Vault(label: "main")
    let _ = v.
}
"#;
    fs::write(&vault_path, vault_src).unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import vispkg.secret

func main() {
    let v = secret.Vault(label: "ext")
    let _ = v.
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let vault_uri = path_to_file_uri(&vault_path);
    let main_uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&vault_uri, vault_src);
    let _ = h.open(&main_uri, main_src);

    // Same-module completion: sees BOTH public (`label`, `inspect`) AND private (`pin`, `internalPin`) + `copy(...)`
    let same_comp = h.completion(&vault_uri, find_pos_after(vault_src, "let _ = v."));
    let same_labels: Vec<&str> = same_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        same_labels.contains(&"label"),
        "same-mod missing label: {same_labels:?}"
    );
    assert!(
        same_labels.contains(&"pin"),
        "same-mod missing private pin: {same_labels:?}"
    );
    assert!(
        same_labels.iter().any(|l| l.starts_with("inspect()")),
        "same-mod missing inspect(): {same_labels:?}"
    );
    assert!(
        same_labels.iter().any(|l| l.starts_with("internalPin()")),
        "same-mod missing private internalPin(): {same_labels:?}"
    );
    assert!(
        same_labels.iter().any(|l| l.starts_with("copy")),
        "same-mod missing copy: {same_labels:?}"
    );

    // Cross-module completion: sees ONLY `pub` (`label`, `inspect`, `copy`) and EXCLUDES `pin` & `internalPin`!
    let cross_comp = h.completion(&main_uri, find_pos_after(main_src, "let _ = v."));
    let cross_labels: Vec<&str> = cross_comp.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        cross_labels.contains(&"label"),
        "cross-mod missing pub label: {cross_labels:?}"
    );
    assert!(
        cross_labels.iter().any(|l| l.starts_with("inspect()")),
        "cross-mod missing pub inspect(): {cross_labels:?}"
    );
    assert!(
        cross_labels.iter().any(|l| l.starts_with("copy")),
        "cross-mod missing synthesized pub copy: {cross_labels:?}"
    );
    assert!(
        !cross_labels.contains(&"pin"),
        "cross-mod leaked private field `pin`: {cross_labels:?}"
    );
    assert!(
        !cross_labels.iter().any(|l| l.starts_with("internalPin")),
        "cross-mod leaked private method `internalPin`: {cross_labels:?}"
    );
}

#[test]
fn completion_builtin_methods_string_array_dict_set() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("containers.finch");
    let src = r#"func inspect(
    _ s: String,
    _ arr: [Int],
    _ dict: [String: Int],
    _ set: Set<String>
) {
    let a = s.
    let b = arr.
    let c = dict.
    let d = set.
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let check = |h: &mut LspHarness, needle: &str, expected: &[&str]| {
        let comp = h.completion(&uri, find_pos_after(src, needle));
        let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
        for exp in expected {
            assert!(
                labels.iter().any(|l| l == exp || l.starts_with(exp)),
                "completion for `{needle}` missing `{exp}`; got {labels:?}"
            );
        }
    };

    check(
        &mut h,
        "= s.",
        &[
            "count",
            "isEmpty",
            "utf8",
            "scalars",
            "normalized(_:)",
            "prefix(_:)",
            "slice(utf8:)",
        ],
    );
    check(
        &mut h,
        "= arr.",
        &["count", "isEmpty", "first", "last", "map(", "filter("],
    );
    check(
        &mut h,
        "= dict.",
        &[
            "count",
            "isEmpty",
            "get(_:default:)",
            "inserting(_:forKey:)",
            "removing(_:)",
        ],
    );
    check(
        &mut h,
        "= set.",
        &[
            "count",
            "isEmpty",
            "contains(_:)",
            "inserting(_:)",
            "removing(_:)",
        ],
    );
}

#[test]
fn completion_builtin_methods_optional_result_and_optional_chaining() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("opt_res.finch");
    let src = r#"struct Box {
    pub let weight: Int
}

func check(_ optInt: Int?, _ res: Result<Int, String>, _ optBox: Box?) {
    let a = optInt.
    let b = res.
    let c = optBox?.
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let opt_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "optInt."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    for exp in ["isSome", "isNone", "map(_:)", "andThen(_:)", "unwrapOr(_:)"] {
        assert!(
            opt_labels.iter().any(|l| l == exp),
            "Int? completion missing `{exp}`: {opt_labels:?}"
        );
    }

    let res_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "res."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    for exp in [
        "isOk",
        "isErr",
        "map(_:)",
        "mapError(_:)",
        "andThen(_:)",
        "unwrapOr(_:)",
    ] {
        assert!(
            res_labels.iter().any(|l| l == exp),
            "Result completion missing `{exp}`: {res_labels:?}"
        );
    }

    // Optional chaining `optBox?.` unwraps `Box?` -> `Box` members!
    let chain_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "optBox?."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(
        chain_labels.iter().any(|l| l == "weight"),
        "optBox?. should unwrap to Box.weight, got: {chain_labels:?}"
    );
}

#[test]
fn inline_test_imports_control_completions_definitions_and_related_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().canonicalize().unwrap().join("src");
    fs::create_dir_all(src.join("fixture")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"checks\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let imports = "@Test import checks.fixture\n@Test import json\n";
    let tests =
        "@Test func answer() { #expect(fixture.value(1) == 42)\n#expect(json.encode(1).isOk) }";
    let fixture = "pub func value(_ n: Int) -> Int { n + 41 }";
    let fixture_path = src.join("fixture/answer.finch");
    let import_path = src.join("lib.finch");
    let test_path = src.join("inline.finch");
    for (path, text) in [
        (&fixture_path, fixture),
        (&import_path, imports),
        (&test_path, tests),
    ] {
        fs::write(path, text).unwrap();
    }
    let uri = path_to_file_uri(&test_path);
    let import_uri = path_to_file_uri(&import_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    // Deliberately place the test imports in the sibling file. Both are
    // visible to the test, and the linter should point out where to move them.
    for batch in [h.open(&import_uri, imports), h.open(&uri, tests)] {
        let warnings: Vec<_> = batch.iter().flat_map(|p| &p.diagnostics).collect();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|d| {
            d.code.as_deref() == Some("L0015")
                && d.related_information
                    .iter()
                    .flatten()
                    .any(|r| r.location.uri == uri)
        }));
    }
    let choices = h.completion(&import_uri, find_pos_after(imports, "@Test import checks."));
    assert!(choices.items.iter().any(|c| c.label.ends_with("fixture")));
    let members = h.completion(&uri, find_pos_after(tests, "fixture."));
    assert!(members.items.iter().any(|c| c.label.starts_with("value(")));
    let found = h.definition(&uri, find_pos(tests, "value(1)")).unwrap();
    assert_eq!(found.uri, path_to_file_uri(&fixture_path));
    assert!(
        h.signature_help(&uri, find_pos_after(tests, "value("))
            .is_some()
    );

    let ordinary =
        "func helper() -> Int { fixture.value(1) }\nfunc write() { let _ = json.encode(1) }";
    let diagnostics = h.change_full(&uri, 2, ordinary);
    let related = diagnostics
        .iter()
        .flat_map(|d| &d.diagnostics)
        .filter(|d| d.code.as_deref() == Some("E0214"))
        .filter(|d| {
            d.related_information
                .as_ref()
                .is_some_and(|links| links.iter().any(|info| info.location.uri == import_uri))
        })
        .count();
    assert!(related >= 2, "{diagnostics:#?}");
    for (qualifier, label) in [("fixture.", "value("), ("json.", "encode(")] {
        let completion = h.completion(&uri, find_pos_after(ordinary, qualifier));
        assert!(!completion.items.iter().any(|c| c.label.starts_with(label)));
    }
    assert!(h.definition(&uri, find_pos(ordinary, "value(1)")).is_none());
    assert!(
        h.signature_help(&uri, find_pos_after(ordinary, "value("))
            .is_none()
    );
}

#[test]
fn names_of_a_test_file_are_offered_only_to_tests() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().canonicalize().unwrap().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"pages\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let ordinary = "func visits() -> Int { 1 }\nfunc more() -> Int { visits() }";
    let tests = "import json\nfunc sample() -> Int { 41 }\nfunc again() -> Int { sample() }\n\
                 @Test func adds() { #expect(json.encode(sample()).isOk) }";
    let (path, test_path) = (src.join("lib.finch"), src.join("lib_tests.finch"));
    fs::write(&path, ordinary).unwrap();
    fs::write(&test_path, tests).unwrap();
    let (uri, test_uri) = (path_to_file_uri(&path), path_to_file_uri(&test_path));
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    for batch in [h.open(&uri, ordinary), h.open(&test_uri, tests)] {
        let found: Vec<_> = batch.iter().flat_map(|p| &p.diagnostics).collect();
        assert!(found.is_empty(), "{found:?}");
    }
    let mut offers = |uri: &str, text: &str, after: &str, label: &str| {
        let found = h.completion(uri, find_pos_after(text, after));
        found.items.iter().any(|c| c.label.starts_with(label))
    };
    // A helper outside `@Test` sees the other helpers and the import.
    assert!(offers(&test_uri, tests, "again() -> Int { s", "sample("));
    assert!(offers(&test_uri, tests, "json.", "encode("));
    assert!(offers(&test_uri, tests, "again() -> Int { ", "visits("));
    assert!(offers(&uri, ordinary, "more() -> Int { ", "visits("));
    assert!(!offers(&uri, ordinary, "more() -> Int { ", "sample("));

    let broken = "func visits() -> Int { sample() }";
    let diagnostics = h.change_full(&uri, 2, broken);
    let codes: Vec<_> = diagnostics
        .iter()
        .flat_map(|d| &d.diagnostics)
        .map(|d| d.code.as_deref())
        .collect();
    assert_eq!(codes, [Some("E0207")], "{diagnostics:#?}");
}

#[test]
fn completion_stdlib_module_dot_completion() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("std_dots.finch");
    let src = r#"import math
import strings
import time
import collections
import codec
import sync
import tasks
import streams
import io
import json

func probe() {
    let a = math.
    let b = strings.
    let c = time.
    let d = sync.
    let e = tasks.
    let f = io.
    let g = json.
    let h = collections.
    let i = codec.
    let j = streams.
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let cases = [
        ("math.", "signum("),
        ("strings.", "parseInt("),
        ("time.", "Duration"),
        ("sync.", "withLocks"),
        ("tasks.", "RetryPolicy"),
        ("io.", "isAbsolutePath("),
        ("json.", "encode("),
        ("collections.", "chunked("),
        ("codec.", "roundTripJson("),
        ("streams.", "takeStream("),
    ];
    for (needle, expected_prefix) in cases {
        let comp = h.completion(&uri, find_pos_after(src, &format!("= {needle}")));
        let labels: Vec<&str> = comp.items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.iter().any(|l| l.starts_with(expected_prefix)),
            "completion after `{needle}` missing `{expected_prefix}`; got {labels:?}"
        );
    }
}

#[test]
fn completion_module_type_static_dot_completion() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/pricing")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let rates_path = tmp.path().join("src/pricing/rates.finch");
    fs::write(
        &rates_path,
        r#"pub struct Rate {
    pub let cents: Int
}

impl Rate {
    pub static func zero() -> Rate {
        return Rate(cents: 0)
    }
}

pub enum PricingError {
    case invalid
    case overflow(Int)
}
"#,
    )
    .unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import shop.pricing

func main() {
    let r = pricing.Rate.
    let e = pricing.PricingError.
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&main_uri, main_src);

    let rate_labels: Vec<String> = h
        .completion(&main_uri, find_pos_after(main_src, "pricing.Rate."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(
        rate_labels.iter().any(|l| l.starts_with("zero()")),
        "expected pricing.Rate.zero(), got: {rate_labels:?}"
    );

    let err_labels: Vec<String> = h
        .completion(&main_uri, find_pos_after(main_src, "pricing.PricingError."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(
        err_labels.iter().any(|l| l == "invalid")
            && err_labels.iter().any(|l| l.starts_with("overflow(")),
        "expected PricingError cases, got: {err_labels:?}"
    );
}

#[test]
fn completion_scope_identifiers_and_keywords_inside_body_vs_top_level() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("scope_comp.finch");
    let src = r#"let TOP_CONST: Int = 1

func helper() -> Int {
    return 2
}

func bodyFunc(_ myParam: Int) {
    let myLocal = myParam + 1
    let _ = 
}

"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    // Inside function body
    let body_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "let _ = "))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(body_labels.contains(&"myLocal".to_string()));
    assert!(body_labels.contains(&"myParam".to_string()));
    assert!(body_labels.contains(&"TOP_CONST".to_string()));
    assert!(body_labels.iter().any(|l| l.starts_with("helper()")));
    assert!(body_labels.iter().any(|l| l.starts_with("print(")));
    assert!(body_labels.contains(&"guard".to_string()));
    assert!(body_labels.contains(&"move".to_string()));
    assert!(!body_labels.contains(&"sending".to_string()));

    // At top level (EOF after closing brace of bodyFunc)
    let top_pos = Position::new(11, 0);
    let top_labels: Vec<String> = h
        .completion(&uri, top_pos)
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(top_labels.contains(&"struct".to_string()));
    assert!(top_labels.contains(&"actor".to_string()));
    assert!(top_labels.contains(&"func".to_string()));
    assert!(top_labels.contains(&"TOP_CONST".to_string()));
    assert!(
        !top_labels.contains(&"myLocal".to_string()),
        "top-level completion must not include function-scoped `myLocal`"
    );
}

#[test]
fn completion_prefix_filtering_case_insensitive() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("prefix.finch");
    let src = r#"struct Trip {
    pub let miles: Int
    pub let label: String
}

enum Color {
    case neonGreen
    case crimson
}

func main() {
    let t = Trip(miles: 1, label: "a")
    let a = t.MI
    let b: Color = .NE
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let dot_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "t.MI"))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert_eq!(dot_labels, vec!["miles".to_string()]);

    let lead_labels: Vec<String> = h
        .completion(&uri, find_pos_after(src, "Color = .NE"))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(
        lead_labels.contains(&"neonGreen".to_string())
            && !lead_labels.contains(&"crimson".to_string()),
        "expected only prefix-matching leading-dot cases: {lead_labels:?}"
    );
}

#[test]
fn completion_leading_dot_respects_cross_module_enum_visibility() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/sub")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"enumpkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    fs::write(
        tmp.path().join("src/sub/mod.finch"),
        r#"pub enum PublicKind {
    case visibleCase
}

enum PrivateKind {
    case hiddenCase
}
"#,
    )
    .unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import enumpkg.sub

func main() {
    let x = .
}
"#;
    fs::write(&main_path, main_src).unwrap();

    let main_uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&main_uri, main_src);

    let labels: Vec<String> = h
        .completion(&main_uri, find_pos_after(main_src, "let x = ."))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(
        labels.iter().any(|l| l == "visibleCase"),
        "missing pub enum case: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with("ok(")),
        "missing prelude .ok: {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l == "hiddenCase"),
        "private enum case from another module must not appear: {labels:?}"
    );
}

// ===========================================================================
// SECTION D: SIGNATURE HELP (`textDocument/signatureHelp`)
// ===========================================================================

#[test]
fn signature_help_ordered_labels_advancing_parameters() {
    let src = r#"/// Opens a network connection with explicit timeout.
func connect(to host: String, port: Int, timeout: Int) -> Bool {
    return host.count + port + timeout > 0
}

func main() {
    let _ = connect(to: "host", port: 80, timeout: 5)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let p0 = find_pos_after(src, "connect(");
    let p1 = find_pos_after(src, "connect(to: \"host\", ");
    let p2 = find_pos_after(src, "connect(to: \"host\", port: 80, ");

    for (expected_idx, pos) in [(0u32, p0), (1u32, p1), (2u32, p2)] {
        let sig = h
            .signature_help(&uri, pos)
            .unwrap_or_else(|| panic!("missing signatureHelp at param {expected_idx}"));
        assert_eq!(sig.active_parameter, Some(expected_idx));
        let info = &sig.signatures[0];
        assert!(
            info.label
                .contains("func connect(to host: String, port: Int, timeout: Int) -> Bool")
        );
        let params = info.parameters.as_ref().unwrap();
        assert_eq!(params.len(), 3);
        assert_eq!(params[0].label, "to host: String");
        assert_eq!(params[1].label, "port: Int");
        assert_eq!(params[2].label, "timeout: Int");
    }
}

#[test]
fn signature_help_nested_calls_inner_vs_outer() {
    let src = r#"func inner(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func outer(_ x: Int, _ y: Int) -> Int {
    return x * y
}

func main() {
    let _ = outer(inner(1, 2), 3)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    // Inside `inner(1, |2)` -> active callee is `inner`, activeParameter == 1
    let pos_inner = find_pos_after(src, "outer(inner(1, ");
    let sig_inner = h.signature_help(&uri, pos_inner).expect("inner sigHelp");
    assert_eq!(sig_inner.active_parameter, Some(1));
    assert!(
        sig_inner.signatures[0].label.contains("func inner("),
        "expected inner signature, got: {}",
        sig_inner.signatures[0].label
    );

    // After `inner(1, 2), |3)` -> active callee is `outer`, activeParameter == 1
    let pos_outer = find_pos_after(src, "outer(inner(1, 2), ");
    let sig_outer = h.signature_help(&uri, pos_outer).expect("outer sigHelp");
    assert_eq!(sig_outer.active_parameter, Some(1));
    assert!(
        sig_outer.signatures[0].label.contains("func outer("),
        "expected outer signature, got: {}",
        sig_outer.signatures[0].label
    );
}

#[test]
fn signature_help_incomplete_unclosed_paren_mid_body() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("unclosed.finch");
    let src = r#"func connect(to host: String, port: Int, timeout: Int) -> Bool {
    return true
}

func main() {
    let _ = connect(to: "host", 
    let x = 1
    let _ = x
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let pos = find_pos_after(src, "connect(to: \"host\", ");
    let sig = h
        .signature_help(&uri, pos)
        .expect("sigHelp on unclosed call");
    assert_eq!(sig.active_parameter, Some(1));
    assert!(sig.signatures[0].label.contains("func connect("));
}

#[test]
fn signature_help_struct_init_copy_and_enum_case() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sigs.finch");
    let src = r#"struct Trip {
    pub let miles: Int
    pub let label: String = "std"
}

enum CostError {
    case capped(Int, String)
}

func main() {
    let t = Trip(miles: 10)
    let t0 = Trip(miles: 10, 
    let t2 = t.copy(miles: 20, 
    let e1 = CostError.capped(5, 
    let e2: CostError = .capped(5, 
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let s_init = h
        .signature_help(&uri, find_pos_after(src, "let t0 = Trip(miles: 10, "))
        .expect("struct init sigHelp");
    assert_eq!(s_init.active_parameter, Some(1));
    assert!(
        s_init.signatures[0]
            .label
            .contains("init(miles: Int, label: String = ...) -> Trip")
    );

    let s_copy = h
        .signature_help(&uri, find_pos_after(src, "t.copy(miles: 20, "))
        .expect("struct copy sigHelp");
    assert_eq!(s_copy.active_parameter, Some(1));
    assert!(s_copy.signatures[0].label.contains("func copy("));

    let s_enum = h
        .signature_help(&uri, find_pos_after(src, "CostError.capped(5, "))
        .expect("enum case sigHelp");
    assert_eq!(s_enum.active_parameter, Some(1));
    assert!(
        s_enum.signatures[0]
            .label
            .contains("case CostError.capped(Int, String)")
    );

    let s_dot = h
        .signature_help(&uri, find_pos_after(src, ".capped(5, "))
        .expect("leading-dot enum case sigHelp");
    assert_eq!(s_dot.active_parameter, Some(1));
    assert!(
        s_dot.signatures[0]
            .label
            .contains("case CostError.capped(Int, String)")
    );
}

#[test]
fn signature_help_commas_inside_strings_and_arrays_not_counted() {
    let src = r#"func connect(to host: String, port: Int) -> Bool {
    return host.count + port > 0
}

func sum(_ nums: [Int], extra: Int) -> Int {
    return nums.count + extra
}

func main() {
    let _ = connect(to: "a, b, (c)", port: 80)
    let _ = sum([1, 2, 3], extra: 4)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let s1 = h
        .signature_help(&uri, find_pos_after(src, "connect(to: \"a, b, (c)\", "))
        .expect("sigHelp after string containing commas and parens");
    assert_eq!(
        s1.active_parameter,
        Some(1),
        "commas inside string literal must not increment activeParameter"
    );

    let s2 = h
        .signature_help(&uri, find_pos_after(src, "sum([1, 2, 3], "))
        .expect("sigHelp after array literal");
    assert_eq!(
        s2.active_parameter,
        Some(1),
        "commas inside array literal must not increment activeParameter"
    );
}

// ===========================================================================
// SECTION E: DOCUMENT SYMBOLS & WORKSPACE SYMBOLS
// ===========================================================================

#[test]
fn document_symbols_full_hierarchy_and_selection_range_invariant() {
    let src = r#"pub struct Invoice {
    pub let amount: Int
    pub let currency: String = "USD"

    pub var doubled: Int {
        return self.amount * 2
    }
}

pub class Session {
    pub var id: Int
    pub weak var parent: Session? = nil
}

pub enum State {
    case open
    case closed(Int)
}

pub trait Formatter {
    associatedtype Output
    func format() -> Self.Output
    func prefix() -> String {
        return "fmt"
    }
}

impl Invoice {
    pub static func zero() -> Invoice {
        return Invoice(amount: 0)
    }

    pub func tax() -> Int {
        return self.amount / 10
    }
}

impl Formatter for Invoice {
    func format() -> String {
        return self.currency
    }
}

pub typealias Cents = Int
pub let MAX_AMOUNT: Cents = 100000

pub func helper(_ x: Int) -> Int {
    return x + 1
}

@Test
func testInvoice() {
    let inv = Invoice.zero()
    assert(inv.tax() == 0)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let syms = h.document_symbols(&uri);
    assert_selection_inside_range_recursive(&syms);

    let find_sym = |name: &str| {
        syms.iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing top-level DocumentSymbol `{name}`"))
    };

    let inv = find_sym("Invoice");
    assert_eq!(inv.kind, SymbolKind::Struct as u8);
    let inv_children = inv.children.as_ref().unwrap();
    assert!(
        inv_children
            .iter()
            .any(|c| c.name == "amount" && c.kind == SymbolKind::Field as u8)
    );
    assert!(
        inv_children
            .iter()
            .any(|c| c.name == "doubled" && c.kind == SymbolKind::Property as u8)
    );

    let sess = find_sym("Session");
    assert_eq!(sess.kind, SymbolKind::Class as u8);
    assert!(
        sess.children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "parent")
    );

    let st = find_sym("State");
    assert_eq!(st.kind, SymbolKind::Enum as u8);
    assert!(
        st.children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "closed" && c.kind == SymbolKind::EnumMember as u8)
    );

    let fmt = find_sym("Formatter");
    assert_eq!(fmt.kind, SymbolKind::Interface as u8);
    let fmt_children = fmt.children.as_ref().unwrap();
    assert!(
        fmt_children
            .iter()
            .any(|c| c.name == "Output" && c.kind == SymbolKind::TypeParameter as u8)
    );
    assert!(
        fmt_children
            .iter()
            .any(|c| c.name == "prefix" && c.kind == SymbolKind::Method as u8)
    );

    let imp = find_sym("impl Invoice");
    assert!(
        imp.children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "zero")
    );
    assert!(
        imp.children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "tax")
    );

    let trait_imp = find_sym("impl Formatter for Invoice");
    assert!(
        trait_imp
            .children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "format")
    );

    assert_eq!(find_sym("Cents").kind, SymbolKind::Interface as u8);
    assert_eq!(find_sym("MAX_AMOUNT").kind, SymbolKind::Constant as u8);
    assert_eq!(find_sym("helper").kind, SymbolKind::Function as u8);

    let test_sym = find_sym("testInvoice");
    assert!(
        test_sym
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("@Test")),
        "expected @Test detail on test function symbol: {test_sym:?}"
    );
}

#[test]
fn workspace_symbols_empty_query_returns_all() {
    let src = r#"struct Alpha { pub let x: Int }
enum Beta { case one }
func gamma() -> Int { return 1 }
let DELTA: Int = 2
"#;
    let (_tmp, mut h, _uri) = make_single_file_session(src);

    let all = h.workspace_symbols("");
    let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
    for expected in ["Alpha", "x", "Beta", "one", "gamma", "DELTA"] {
        assert!(
            names.contains(&expected),
            "empty workspace/symbol query missing `{expected}` in {names:?}"
        );
    }
}

#[test]
fn workspace_symbols_include_computed_properties_and_associated_types() {
    let src = r#"struct Crate {
    pub let width: Int
    var doubled: Int { self.width * 2 }
}
trait Shelf {
    associatedtype Volume
    func first() -> Self.Volume
}
"#;
    let (_tmp, mut h, _uri) = make_single_file_session(src);

    let found = |hits: Vec<SymbolInformation>| -> Vec<(String, u8, Option<String>, u32)> {
        hits.into_iter()
            .map(|s| {
                (
                    s.name,
                    s.kind,
                    s.container_name,
                    s.location.range.start.line,
                )
            })
            .collect()
    };
    assert_eq!(
        found(h.workspace_symbols("doubled")),
        [("doubled".to_string(), 7, Some("Crate".to_string()), 2)]
    );
    assert_eq!(
        found(h.workspace_symbols("volume")),
        [("Volume".to_string(), 26, Some("Shelf".to_string()), 5)]
    );
}

#[test]
fn workspace_symbols_case_insensitive_substring_query() {
    let src = r#"struct QuoteEngine { pub let base: Int }
func computeQuote() -> Int { return 1 }
func unrelated() -> Int { return 2 }
"#;
    let (_tmp, mut h, _uri) = make_single_file_session(src);

    let hits = h.workspace_symbols("QUOT");
    let names: Vec<&str> = hits.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"QuoteEngine"),
        "missing QuoteEngine: {names:?}"
    );
    assert!(
        names.contains(&"computeQuote"),
        "missing computeQuote: {names:?}"
    );
    assert!(
        !names.contains(&"unrelated"),
        "unrelated should be filtered out: {names:?}"
    );
}

#[test]
fn workspace_symbols_multi_package_search() {
    let tmp = TempDir::new().unwrap();

    let pkg_a = tmp.path().join("pkg_a");
    fs::create_dir_all(pkg_a.join("src")).unwrap();
    fs::write(
        pkg_a.join("finch.toml"),
        "[package]\nname = \"alpha_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let a_path = pkg_a.join("src/lib.finch");
    let a_src = "pub struct LedgerEntry { pub let id: Int }\n";
    fs::write(&a_path, a_src).unwrap();

    let pkg_b = tmp.path().join("pkg_b");
    fs::create_dir_all(pkg_b.join("src")).unwrap();
    fs::write(
        pkg_b.join("finch.toml"),
        "[package]\nname = \"beta_pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let b_path = pkg_b.join("src/lib.finch");
    let b_src = "pub struct LedgerSummary { pub let count: Int }\n";
    fs::write(&b_path, b_src).unwrap();

    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&path_to_file_uri(&a_path), a_src);
    h.open_clean(&path_to_file_uri(&b_path), b_src);

    let results = h.workspace_symbols("ledger");
    assert!(
        results
            .iter()
            .any(|s| s.name == "LedgerEntry" && s.location.uri.ends_with("pkg_a/src/lib.finch")),
        "missing LedgerEntry from pkg_a: {results:#?}"
    );
    assert!(
        results
            .iter()
            .any(|s| s.name == "LedgerSummary" && s.location.uri.ends_with("pkg_b/src/lib.finch")),
        "missing LedgerSummary from pkg_b: {results:#?}"
    );
}

#[test]
fn framed_server_run_smoke_feature_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let main_path = tmp.path().join("main.finch");
    let src = "/// Greets.\nfunc greet() -> Int { return 7 }\nfunc main() { print(greet()) }\n";
    fs::write(&main_path, src).unwrap();
    let uri = path_to_file_uri(&main_path);

    let msgs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"rootUri": path_to_file_uri(tmp.path())}}),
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
            "params": {"textDocument": {"uri": uri}, "position": find_pos(src, "greet())")}
        }),
        json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ];

    let mut input = Vec::new();
    for m in &msgs {
        write_frame(&mut input, m).unwrap();
    }
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let mut server = Server::new();
    let status = server.run(&mut reader, &mut output);
    assert_eq!(status, ExitStatus::Clean);
    let out_str = String::from_utf8(output).unwrap();
    assert!(out_str.contains("func greet() -> Int"));
    assert!(out_str.contains("Greets."));
}

#[test]
fn standalone_toolchain_overlays_are_distinct_from_lookalike_projects() {
    let tmp = TempDir::new().unwrap();
    let fake_dir = tmp.path().join("stdlib/crypto");
    fs::create_dir_all(&fake_dir).unwrap();
    let fake = fake_dir.join("crypto.finch");
    let overlay = r#"pub func sample(_ count: Int) -> [UInt8] {
    return rt_crypto_random_bytes(count)
}
"#;
    fs::write(&fake, overlay).unwrap();
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let diagnostics = h.open(&path_to_file_uri(&fake), overlay);
    assert!(
        diagnostics
            .iter()
            .flat_map(|p| &p.diagnostics)
            .any(|d| d.message.contains("rt_crypto_random_bytes")),
        "lookalike project must not acquire builtin declarations: {diagnostics:?}"
    );

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../stdlib")
        .canonicalize()
        .unwrap();
    let real = root.join("crypto/crypto.finch");
    let mut h = LspHarness::new(Some(path_to_file_uri(&root)));
    // Preserve the definitions used by other members of the same module.
    let edited = format!("{}\n{overlay}", fs::read_to_string(&real).unwrap());
    let diagnostics = h.open(&path_to_file_uri(&real), &edited);
    assert!(
        diagnostics
            .iter()
            .flat_map(|p| &p.diagnostics)
            .all(|d| d.source.as_deref() == Some("finch-lint") && d.severity == Some(2)),
        "real toolchain overlay should see its private declarations: {diagnostics:?}"
    );
}

#[test]
fn edited_toolchain_members_replace_their_embedded_trait_impls() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../stdlib")
        .canonicalize()
        .unwrap();
    let source = root.join("io/transport.finch");
    let mut overlay = fs::read_to_string(&source).unwrap();
    overlay.push_str(
        "\nfunc readEdited(_ input: bytes.ByteReader) -> Result<[UInt8], IOError> { input.read(2) }\n",
    );
    let mut h = LspHarness::new(Some(path_to_file_uri(&root)));
    let diagnostics = h.open(&path_to_file_uri(&source), &overlay);
    assert!(
        diagnostics
            .iter()
            .flat_map(|p| &p.diagnostics)
            .all(|d| d.source.as_deref() == Some("finch-lint") && d.severity == Some(2)),
        "an edited ByteReader must resolve once: {diagnostics:?}"
    );
}

#[test]
fn split_stdlib_exports_supply_docs_and_navigable_definitions() {
    let source = r#"import term
func main() {
    let line = LineBuilder.new()
    line.append("hello")
    print(line.build().truncated(to: 3).plain())
    print(term.bold("yes"))
}
"#;
    let (_dir, mut h, uri) = make_single_file_session(source);
    for (call, phrase, filename) in [
        ("truncated(to:", "grapheme boundary", "term.finch"),
        ("bold(", "Renders", "layout.finch"),
    ] {
        let pos = find_pos(source, call);
        let hover = h.hover(&uri, pos).unwrap();
        assert!(
            hover.contents.value.contains(phrase),
            "{}",
            hover.contents.value
        );
        let target = h.definition(&uri, pos).expect("Go to definition");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../stdlib/term")
            .join(filename)
            .canonicalize()
            .unwrap();
        assert_eq!(target.uri, path_to_file_uri(&path));
        let text = fs::read_to_string(path).unwrap();
        assert!(
            text.lines()
                .nth(target.range.start.line as usize)
                .unwrap()
                .contains(call.split('(').next().unwrap())
        );
    }
    let pos = find_pos_after(source, "truncated(to: 3).");
    let methods = h.completion(&uri, pos).items;
    assert!(methods.iter().any(|item| item.label == "plain()"));
    let pos = find_pos_after(source, "truncated(to: 3).plain(");
    let help = h.signature_help(&uri, pos).unwrap();
    assert!(help.signatures[0].label.contains("plain()"));
}

#[test]
fn variadic_pack_preserves_both_the_call_and_individual_argument_targets() {
    let src = r#"import path
func main() {
    let filename = "finch.toml"
    print(path.join("project", filename))
}
"#;
    let (_dir, mut h, uri) = make_single_file_session(src);
    let call = find_pos(src, "join(");
    let joined = h.definition(&uri, call).unwrap();
    assert!(joined.uri.ends_with("/path/path.finch"));
    let arg = find_pos(src, "filename))");
    let local = h.definition(&uri, arg).unwrap();
    assert_eq!(local.uri, uri);
    assert_eq!(local.range.start, find_pos(src, "filename ="));
}

#[test]
fn bignum_consumers_complete_public_methods_only() {
    let source = "import bignum\nfunc main() {\n    let n = bignum.BigUInt.zero()\n    print(n.toString())\n}\n";
    let (_dir, mut harness, uri) = make_single_file_session(source);
    let module = harness
        .completion(&uri, find_pos_after(source, "bignum."))
        .items;
    assert!(module.iter().any(|item| item.label == "BigUInt"));
    assert!(!module.iter().any(|item| item.label.starts_with("rt_")));
    let methods = harness
        .completion(&uri, find_pos_after(source, "print(n."))
        .items;
    assert!(
        methods
            .iter()
            .any(|item| item.label.starts_with("toRadixString"))
    );
    assert!(!methods.iter().any(|item| item.label.starts_with("rt_")));
}

#[test]
fn filesystem_defaults_use_the_same_declaration_on_generic_and_concrete_receivers() {
    let src = r#"import fs
func inspect<F: fs.FileSystem>(_ files: F) {
    let _ = files.readString("config")
}
func main() {
    let mem = fs.MemFs.empty()
    let os = fs.OsFs.default()
    let _ = mem.readString("config")
    let _ = os.readString("config")
}
"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("files.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, src);
    for receiver in ["files.", "mem.", "os."] {
        let pos = find_pos_after(src, receiver);
        let items = h.completion(&uri, pos).items;
        for label in ["readString(_:)", "writeBytes(_:_:)", "exists(_:)"] {
            assert_eq!(
                items.iter().filter(|i| i.label == label).count(),
                1,
                "{receiver}{label}"
            );
        }
        let def = h.definition(&uri, pos).unwrap();
        assert!(def.uri.ends_with("/fs/filesystem.finch"), "{def:?}");
        let call = find_pos_after(src, &format!("{receiver}readString("));
        let help = h.signature_help(&uri, call).unwrap();
        assert_eq!(help.signatures.len(), 1);
        assert!(help.signatures[0].label.contains("readString("));
    }
    let partial = src.replace("files.readString(\"config\")", "files.rea");
    h.change_full(&uri, 2, &partial);
    let items = h
        .completion(&uri, find_pos_after(&partial, "files.rea"))
        .items;
    assert!(items.iter().any(|i| i.label == "readString(_:)"));
    assert!(items.iter().all(|i| i.label.starts_with("rea")));
}

#[test]
fn completion_includes_supertraits_of_a_bound_associated_type() {
    let src = r#"trait Render {
    func render() -> String
    static func empty() -> Self
}
trait Described: Render {
    func name() -> String { self.render() }
}
func describe<S: Sequence>(_ item: S.Item, _ sequence: S) -> String where S.Item: Described {
    item.name()
}
"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("bounds.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, src);
    let items = h.completion(&uri, find_pos_after(src, "item.")).items;
    assert!(items.iter().any(|i| i.label == "name()"));
    assert!(items.iter().any(|i| i.label == "render()"));
    assert!(!items.iter().any(|i| i.label == "empty()"));
}

#[test]
fn completion_iteration_methods_follow_sequence_and_cursor_bounds() {
    let src = r#"func consume<S: Sequence>(_ source: S) {
    let items = [1, 2]
    let it = items.iter()
    let alias = it.iter()
    let _ = alias.next()
    let _ = source.iter()
}
func scopedSource<S: Iterable>(_ scoped: S) {
    for _ in scoped {}
}
"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sequence.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);
    for marker in ["items.", "source.", "it."] {
        let items = h.completion(&uri, find_pos_after(src, marker)).items;
        let labels = items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert!(labels.contains(&"iter()"), "{marker} {labels:?}");
        assert!(!labels.contains(&"cursor()"), "{marker} {labels:?}");
        if marker == "it." {
            assert!(labels.contains(&"next()"));
        }
    }
    let pos = find_pos_after(src, "items.iter(");
    let help = h.signature_help(&uri, pos).unwrap();
    assert!(help.signatures.iter().any(|s| s.label.contains("iter(")));
    let changed = src.replace("for _ in scoped {}", "let _ = scoped.");
    let _ = h.change_full(&uri, 2, &changed);
    let items = h
        .completion(&uri, find_pos_after(&changed, "scoped."))
        .items;
    assert!(!items.iter().any(|item| item.label == "iter()"));
    assert!(
        items
            .iter()
            .any(|item| item.label.starts_with("withCursor(")),
        "{items:#?}"
    );
}

#[test]
fn completion_f_string_presentations_use_the_field_type() {
    let src = r#"func main() {
    let n = 42
    let rate = 0.5
    let label = "rate"
    print(f"{n:} {rate:} {label:} {n!r:} {rate:{n}.2f}")
}
"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("columns.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);
    for (marker, present, absent) in [
        ("{n:", "x", "%"),
        ("{rate:", ".2f", "d"),
        ("{label:", "s", "f"),
        ("{n!r:", ">", "x"),
    ] {
        let items = h.completion(&uri, find_pos_after(src, marker)).items;
        let labels = items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert!(labels.contains(&present), "{marker} {labels:?}");
        assert!(!labels.contains(&absent), "{marker} {labels:?}");
    }
}

#[test]
fn completion_search_and_ranges_use_public_method_names_and_labels() {
    let src = r#"import ranges
func main() {
    let numbers = [3, 1, 4]
    let filtered = numbers.view()
    let _ = filtered.take(2)
    let _ = filtered.any { n in n > 2 }
    let bytes = "bird".utf8
    let _ = bytes.firstIndex(of: 98)
    let text = "abc"
    let _ = text.lastByteOffset(of: "b")
}
"#;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("ranges_completion.finch");
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);
    for (marker, required) in [
        (
            "numbers.",
            &["view()", "lastIndex(where:in:)", "splitLast(separator:)"][..],
        ),
        (
            "filtered.",
            &["take(_:)", "any(_:)", "windows(size:)", "sorted()"][..],
        ),
        ("bytes.", &["firstIndex(of:)", "lastIndex(where:in:)"][..]),
        (
            "text.",
            &["lastByteOffset(of:in:)", "first(where:)", "filter(_:)"][..],
        ),
    ] {
        let items = h.completion(&uri, find_pos_after(src, marker)).items;
        let labels = items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert!(
            required.iter().all(|label| labels.contains(label)),
            "{marker} {labels:?}"
        );
        assert!(
            !labels
                .iter()
                .any(|s| s.starts_with("arrayView(") || s.starts_with("anyMatch("))
        );
    }
    let help = h
        .signature_help(&uri, find_pos_after(src, "filtered.take("))
        .unwrap();
    let sig = &help.signatures[0];
    assert!(
        sig.label.contains("take(") && !sig.label.contains("source:"),
        "{sig:?}"
    );
    assert_eq!(sig.parameters.as_ref().unwrap().len(), 1);
    let plain = src
        .replace("import ranges\n", "")
        .replace("numbers.view()", "numbers.lastIndex(of: 3)");
    let _ = h.change_full(&uri, 2, &plain);
    let items = h.completion(&uri, find_pos_after(&plain, "numbers.")).items;
    assert!(!items.iter().any(|item| item.label == "view()"));
}
#[test]
fn integer_type_completions_expose_typed_limits() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("limits.finch");
    let good = "func main() { let n = UInt8.max }\n";
    fs::write(&path, good).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, good);
    let incomplete = "func main() { let n = UInt8.m";
    h.change_full(&uri, 2, incomplete);
    let comp = h.completion(&uri, find_pos_after(incomplete, "UInt8.m"));
    for (label, detail) in [("max", "UInt8 = 255"), ("min", "UInt8 = 0")] {
        assert!(
            comp.items
                .iter()
                .any(|item| item.label == label && item.detail.as_deref() == Some(detail)),
            "{:?}",
            comp.items
        );
    }
    let alias = "typealias UserId = UInt64\nfunc main() { let n = UserId.m";
    h.change_full(&uri, 3, alias);
    let comp = h.completion(&uri, find_pos_after(alias, "UserId.m"));
    assert!(
        comp.items.iter().any(|item| item.label == "max"
            && item.detail.as_deref() == Some("UInt64 = 18446744073709551615")),
        "{:?}",
        comp.items
    );
}

#[test]
fn sendable_function_types_in_hover_and_symbols() {
    let src = r#"struct Route {
    let run: ((Int) -> Int) & Send
    let after: (((Int) -> Int) & Send)?
}

func main() {
    let route = Route(run: { n in n + 1 }, after: nil)
    let work = route.run
    print(work(1))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    for (site, expected) in [
        ("run: ((", "let run: ((Int) -> Int) & Send"),
        ("after: (((", "let after: (((Int) -> Int) & Send)?"),
        ("work(1)", "let work: ((Int) -> Int) & Send"),
    ] {
        let hover = h.hover(&uri, find_pos(src, site)).unwrap();
        assert!(
            hover.contents.value.contains(expected),
            "{site}: {}",
            hover.contents.value
        );
    }
}

#[test]
fn private_channel_hidden_and_shared_native_docs_exposed_in_lsp() {
    let src = r#"func main() {
    let text = String.fromUtf8Lossy([65])
    let x = Float64.fromBits(0)
    let _ = Set.from([1, 2])
    print(text)
    print(x)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let ident_items = h.completion(&uri, find_pos_after(src, "let text = ")).items;
    assert!(
        !ident_items.iter().any(|item| item.label == "Channel"),
        "Channel must stay private to trusted stdlib: {ident_items:?}"
    );

    let hover = h.hover(&uri, find_pos(src, "fromUtf8Lossy")).unwrap();
    assert!(
        hover.contents.value.contains("U+FFFD"),
        "expected shared native-docs.tsv docstring in hover: {}",
        hover.contents.value
    );

    let str_static = h.completion(&uri, find_pos_after(src, "String.")).items;
    for expected in ["fromUtf8(_:)", "fromUtf8Lossy(_:)", "fromScalars(_:)"] {
        let item = str_static
            .iter()
            .find(|i| i.label == expected)
            .unwrap_or_else(|| panic!("missing String.{expected} in {str_static:?}"));
        assert!(
            item.documentation
                .as_ref()
                .is_some_and(|d| !d.value.is_empty()),
            "missing native-docs.tsv documentation on String.{expected}"
        );
    }
}

/// A trait property is offered, found and listed without parentheses. The type
/// that has a field of that name gets no reference that nobody wrote.
#[test]
fn trait_properties_complete_and_resolve_as_properties() {
    let src = r#"trait Sized {
    var count: Int
    var isEmpty: Bool { self.count == 0 }
}

struct Shelf {
    let count: Int
}

impl Sized for Shelf {}

enum Coin { case heads }
impl Sized for Coin { var count: Int { 1 } }

func size<S: Sized>(_ item: S) -> Int {
    item.count
}

func main() {
    let shelf = Shelf(count: 1)
    print(shelf.count + size(shelf))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let items = h.completion(&uri, find_pos_after(src, "item.")).items;
    let count = items.iter().find(|i| i.label == "count").expect("count");
    assert_eq!(
        count.kind,
        Some(finch_lsp::protocol::CompletionItemKind::Property as u8)
    );
    assert_eq!(count.detail.as_deref(), Some("var count: Int"));
    assert!(items.iter().any(|i| i.label == "isEmpty"));

    let generic = find_pos(src, "count\n}\n\nfunc main");
    let found = h.definition(&uri, generic).expect("requirement");
    assert_eq!(found.range.start.line, find_pos(src, "var count: Int").line);
    let hover = format!("{:?}", h.hover(&uri, generic));
    assert!(hover.contains("var count: Int"), "{hover}");

    // The declaration, the label and one read.
    let field = find_pos(src, "count: Int\n}\n\nimpl");
    let found = h.references(&uri, field, true);
    assert_eq!(found.len(), 3, "{found:#?}");
}

// ===========================================================================
// SECTION F: THE CURSOR IS READ FROM LEXER TOKENS
// ===========================================================================

fn labels(list: CompletionList) -> Vec<String> {
    list.items.into_iter().map(|item| item.label).collect()
}

#[test]
fn names_outside_ascii_are_whole_in_completion_signature_help_and_goto() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("namen.finch");
    let src = r#"struct Maß {
    pub let größe: Int
    pub let gewicht: Int
}

func zähle(_ zähler: Int, um schritt: Int) -> Int {
    return zähler + schritt
}

func main() {
    let maß = Maß(größe: 2, gewicht: 3)
    let höhe = maß.grö
    let summe = zähle(1, 
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    // The prefix is `grö`, not the empty text behind `ö`.
    let members = labels(h.completion(&uri, find_pos_after(src, "maß.grö")));
    assert_eq!(members, ["größe"]);

    // The callee is `zähle`, not `hle`.
    let help = h
        .signature_help(&uri, find_pos_after(src, "zähle(1, "))
        .expect("signature of zähle");
    assert_eq!(help.active_parameter, Some(1));
    assert!(help.signatures[0].label.contains("func zähle("), "{help:?}");

    // The label is `größe`, so it leads to the field and not to the struct.
    let label = find_pos_after(src, "Maß(grö");
    let field = h.definition(&uri, label).expect("field of the label");
    assert_eq!(field.range.start, find_pos(src, "größe: Int"));
    assert_eq!(field.range.end, find_pos_after(src, "pub let größe"));

    // The parameter is found from the middle of its name.
    let parameter = find_pos_after(src, "_ zä");
    let hover = format!("{:?}", h.hover(&uri, parameter).expect("parameter"));
    assert!(hover.contains("zähler: Int"), "{hover}");
}

#[test]
fn the_text_of_a_string_or_a_comment_offers_no_completion() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("text.finch");
    let src = r#"struct Trip {
    pub let miles: Int
}

func main() {
    let trip = Trip(miles: 1)
    // See trip.mi
    let plain = "trip.mi
    let field = f"{trip.mi
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let comment = labels(h.completion(&uri, find_pos_after(src, "// See trip.mi")));
    assert_eq!(comment, [""; 0]);
    let string = labels(h.completion(&uri, find_pos_after(src, "\"trip.mi")));
    assert_eq!(string, [""; 0]);
    // A field of an f-string is code.
    let field = labels(h.completion(&uri, find_pos_after(src, "f\"{trip.mi")));
    assert_eq!(field, ["miles"]);
}

#[test]
fn a_shorthand_case_after_return_and_of_an_import_has_completion_and_signature_help() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/sub")).unwrap();
    fs::write(
        tmp.path().join("finch.toml"),
        "[package]\nname = \"enumpkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("src/sub/mod.finch"),
        "pub enum Delivery {\n    case onTime\n    case delayed(minutes: Int)\n}\n",
    )
    .unwrap();

    let main_path = tmp.path().join("src/main.finch");
    let main_src = r#"import enumpkg.sub

func first() -> sub.Delivery {
    return .del
}

func second() -> sub.Delivery {
    return .delayed(minutes: 
}

func main() {}
"#;
    fs::write(&main_path, main_src).unwrap();
    let uri = path_to_file_uri(&main_path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, main_src);

    // `return` is a keyword and not a receiver.
    let cases = labels(h.completion(&uri, find_pos_after(main_src, "return .del")));
    assert_eq!(cases, ["delayed(...)"]);

    // Signature help knows the enums that completion offers.
    let help = h
        .signature_help(&uri, find_pos_after(main_src, ".delayed(minutes: "))
        .expect("signature of an imported case");
    let shown: Vec<&str> = help.signatures.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(shown, ["case Delivery.delayed(minutes: Int)"]);
}

#[test]
fn a_class_initializer_marks_the_fields_that_have_a_default() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("counter.finch");
    let src = r#"class Counter {
    let name: String
    var hits: Int = 0
}

func main() {
    let named = Counter(name: "a")
    let both = Counter(name: "b", 
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    let _ = h.open(&uri, src);

    let help = h
        .signature_help(&uri, find_pos_after(src, "Counter(name: \"b\", "))
        .expect("class init");
    let init = &help.signatures[0];
    assert_eq!(init.label, "init(name: String, hits: Int = ...) -> Counter");
    let parameters: Vec<&str> = init
        .parameters
        .iter()
        .flatten()
        .map(|p| p.label.as_str())
        .collect();
    assert_eq!(parameters, ["name: String", "hits: Int = ..."]);
}

#[test]
fn only_the_drop_of_the_drop_trait_is_left_out_of_completion() {
    let src = r#"trait Faucet {
    func drop() -> Int
}

struct Tap {
    pub let rate: Int
}

impl Faucet for Tap {
    func drop() -> Int {
        return self.rate
    }
}

class Handle {
    var fd: Int
}

impl Drop for Handle {
    func drop() {}
}

func main() {
    let tap = Tap(rate: 1)
    print(tap.drop())
    let handle = Handle(fd: 3)
    print(handle.fd)
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);
    let tap = labels(h.completion(&uri, find_pos_after(src, "print(tap.")));
    assert!(tap.contains(&"drop()".to_string()), "{tap:?}");
    let handle = labels(h.completion(&uri, find_pos_after(src, "print(handle.")));
    assert!(handle.contains(&"fd".to_string()), "{handle:?}");
    assert!(!handle.iter().any(|l| l.starts_with("drop")), "{handle:?}");
}

#[test]
fn a_local_named_like_a_built_in_type_is_a_value_in_signature_help() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("shadow.finch");
    let src = r#"struct Decoder {
    pub let strict: Bool
}

impl Decoder {
    func fromUtf8Lossy(_ bytes: [Int], limit: Int) -> Int {
        return limit
    }
}

func main() {
    let String = Decoder(strict: true)
    let size = String.fromUtf8Lossy([65], limit: 3)
    let _ = size
}

func other() {
    let text = String.fromUtf8Lossy([65])
    let _ = text
}
"#;
    fs::write(&path, src).unwrap();
    let uri = path_to_file_uri(&path);
    let mut h = LspHarness::new(Some(path_to_file_uri(tmp.path())));
    h.open_clean(&uri, src);

    // The local hides the type, so the call is the method of `Decoder`.
    let local = find_pos_after(src, "size = String.fromUtf8Lossy([65], ");
    let help = h.signature_help(&uri, local).expect("method of the local");
    let shown: Vec<&str> = help.signatures.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("limit: Int"), "{shown:?}");
    assert_eq!(help.active_parameter, Some(1));

    // Where no local has the name, it is the built-in type.
    let builtin = find_pos_after(src, "text = String.fromUtf8Lossy(");
    let help = h.signature_help(&uri, builtin).expect("static of String");
    let shown: Vec<&str> = help.signatures.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("fromUtf8Lossy"), "{shown:?}");
    assert!(!shown[0].contains("limit: Int"), "{shown:?}");
}

#[test]
fn a_name_in_a_comment_or_a_string_has_no_hover_and_no_definition() {
    let src = r#"struct Trip {
    pub let miles: Int
}

func total(_ trip: Trip) -> Int {
    return trip.miles
}

func main() {
    // Calls total with a Trip.
    let note = "total of a Trip"
    let _ = total(Trip(miles: 1))
    let _ = note
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    for needle in [
        "total with a Trip",
        "Trip.\n",
        "total of a Trip",
        "Trip\"\n",
    ] {
        let at = find_pos(src, needle);
        assert!(h.hover(&uri, at).is_none(), "hover at {needle:?}");
        assert!(h.definition(&uri, at).is_none(), "definition at {needle:?}");
        assert_eq!(h.references(&uri, at, true), [], "references at {needle:?}");
    }

    // The same names in code are found.
    let call = find_pos(src, "total(Trip(miles");
    assert!(h.hover(&uri, call).is_some());
    let function = h.definition(&uri, call).expect("definition of total");
    assert_eq!(function.range.start, find_pos(src, "total(_ trip"));
    let argument = find_pos(src, "Trip(miles");
    let record = h.definition(&uri, argument).expect("definition of Trip");
    assert_eq!(record.range.start, find_pos(src, "Trip {"));
}

/// A `nil` pattern selects `.none` without naming it, so it is not listed
/// among the references to the case and leads to no declaration.
#[test]
fn a_nil_pattern_is_not_a_reference_to_the_none_case() {
    let src = r#"func named(_ value: Int?) -> String {
    match value {
        case .none => "nothing"
        case .some(_) => "something"
    }
}

func plain(_ value: Int?) -> String {
    match value {
        case nil => "nothing"
        case .some(_) => "something"
    }
}

func main() {
    print(named(.some(1)))
    print(plain(nil))
}
"#;
    let (_tmp, mut h, uri) = make_single_file_session(src);

    let none = find_pos(src, "none =>");
    let nil = find_pos(src, "nil =>");
    let starts: Vec<Position> = h
        .references(&uri, none, true)
        .iter()
        .filter(|at| at.uri == uri)
        .map(|at| at.range.start)
        .collect();
    assert_eq!(starts, [none]);
    assert!(h.definition(&uri, nil).is_none());
    assert_eq!(h.references(&uri, nil, true), []);
}
