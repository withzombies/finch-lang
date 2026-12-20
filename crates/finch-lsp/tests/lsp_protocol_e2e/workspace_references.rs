use super::{drive_lsp, find_position, find_response};
use finch_lsp::{position::path_to_file_uri, protocol::Location};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::TempDir;

fn source(root: &Path, file: &str, text: &str) -> String {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    path_to_file_uri(&path)
}

fn package(root: &Path, name: &str, deps: &str) {
    source(
        root,
        &format!("{name}/finch.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{deps}"),
    );
}

fn initialize(root: &Path) -> Value {
    json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "rootUri":path_to_file_uri(root),"capabilities":{}
    }})
}

fn open(uri: &str, text: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{
        "textDocument":{"uri":uri,"version":1,"text":text,"languageId":"finch"}
    }})
}

fn refs(id: i64, uri: &str, text: &str, name: &str, include: bool) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"textDocument/references","params":{
        "textDocument":{"uri":uri},"position":find_position(text,name),
        "context":{"includeDeclaration":include}
    }})
}

fn locations(frames: &[Value], id: i64) -> Vec<Location> {
    serde_json::from_value(find_response(frames, id)["result"].clone()).unwrap()
}

const LIB: &str = "pub func score(_ x: Int) -> Int { x + 1 }\n";
const CALL: &str = "import birds\nfunc main() { print(birds.score(1)) }\n";
const DEPS: &str = "[dependencies]\nbirds = { path = \"../birds\" }\n";

#[test]
fn references_follow_declarations_in_unopened_workspace_targets() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        r#"
[workspace]
members = ["birds", "birds", "fish", "client", "other"]
[workspace.dependencies]
birds = { path = "birds" }
"#,
    );
    package(&root, "birds", "");
    let def = source(&root, "birds/src/lib.finch", LIB);
    package(&root, "fish", "");
    // The same identifier and declaration range in a different source file.
    source(&root, "fish/src/lib.finch", LIB);
    package(
        &root,
        "client",
        "[dependencies]\nbirds = { workspace = true }\nfish = { path = \"../fish\" }\n",
    );
    let caller =
        "import birds\nimport fish\nfunc main() { print(birds.score(1) + fish.score(2)) }\n";
    let app = source(&root, "client/src/main.finch", caller);
    let bin = source(&root, "client/src/bin/extra.finch", CALL);
    package(&root, "other", DEPS);
    let other = source(&root, "other/src/main.finch", CALL);
    // Even a real caller outside the declared membership is out of scope.
    package(&root, "outsider", DEPS);
    source(&root, "outsider/src/main.finch", CALL);
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&def, LIB),
        refs(1, &def, LIB, "score", true),
        refs(2, &app, caller, "score", false),
    ]);
    let all = locations(&frames, 1);
    assert_eq!(all.len(), 4, "{all:?}");
    for (uri, text) in [(&def, LIB), (&app, caller), (&bin, CALL), (&other, CALL)] {
        assert!(
            all.iter()
                .any(|l| l.uri == *uri && l.range.start == find_position(text, "score")),
            "{uri}: {all:?}"
        );
    }
    assert_eq!(
        locations(&frames, 2),
        all.into_iter().filter(|l| l.uri != def).collect::<Vec<_>>()
    );
}

#[test]
fn references_honor_edits_to_both_sides_of_a_call_and_restore_disk_on_close() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        "[workspace]\nmembers = [\"birds\", \"client\"]\n",
    );
    package(&root, "birds", "");
    let def = source(&root, "birds/src/lib.finch", LIB);
    package(&root, "client", DEPS);
    let disk = "import birds\nfunc main() {}\n";
    let app = source(&root, "client/src/main.finch", disk);
    let moved = format!("// 🐦\n{LIB}");
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&app, disk),
        open(&def, LIB),
        json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
            "textDocument":{"uri":app,"version":2},"contentChanges":[{"text":CALL}]
        }}),
        json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
            "textDocument":{"uri":def,"version":2},"contentChanges":[{"text":moved}]
        }}),
        refs(1, &def, &moved, "score", false),
        refs(2, &app, CALL, "score", true),
        json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":app}}}),
        refs(3, &def, &moved, "score", false),
    ]);
    let calls = locations(&frames, 1);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].uri, app);
    let both = locations(&frames, 2);
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(
        both.iter()
            .any(|l| l.uri == def && l.range.start == find_position(&moved, "score"))
    );
    assert!(locations(&frames, 3).is_empty());
}

#[test]
fn a_new_public_declaration_resolves_a_previously_unresolved_call() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        "[workspace]\nmembers = [\"birds\", \"client\"]\n",
    );
    package(&root, "birds", "");
    let def = source(&root, "birds/src/lib.finch", "pub func old() {}\n");
    package(&root, "client", DEPS);
    let app = source(&root, "client/src/main.finch", CALL);
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&app, CALL),
        open(&def, LIB),
        refs(1, &app, CALL, "score", true),
        json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":def}}}),
        refs(2, &app, CALL, "score", true),
    ]);
    let both = locations(&frames, 1);
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.iter().any(|l| l.uri == def));
    assert!(locations(&frames, 2).is_empty());
}

#[test]
fn hybrid_root_distinguishes_fields_cases_and_overloads_in_a_member() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        r#"
[package]
name = "display"
version = "0.1.0"
[workspace]
members = ["birds"]
[dependencies]
birds = { path = "birds" }
"#,
    );
    package(&root, "birds", "");
    let lib = r#"pub struct Bird {
    pub let wings: Int
}
impl Bird {
    pub func mark(red: Int) -> Int { red }
    pub func mark(blue: Int) -> Int { blue }
}
pub enum State {
    case flying
    case resting
}
"#;
    let def = source(&root, "birds/src/lib.finch", lib);
    let text = r#"import birds
func displayBird(_ bird: birds.Bird, _ state: birds.State) -> Int {
    let total = bird.mark(red: 1) + bird.mark(blue: 2)
    return match state {
        case .flying => bird.wings + total
        case .resting => 0
    }
}
"#;
    let caller = source(&root, "src/lib.finch", text);
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&def, lib),
        refs(1, &def, lib, "mark(red", false),
        refs(2, &def, lib, "wings", false),
        refs(3, &def, lib, "flying", false),
        json!({"jsonrpc":"2.0","id":4,"method":"workspace/symbol","params":{"query":"displayBird"}}),
    ]);
    for (id, name) in [(1, "mark(red"), (2, "wings"), (3, "flying")] {
        let found = locations(&frames, id);
        assert_eq!(found.len(), 1, "{name}: {found:?}");
        assert_eq!(found[0].uri, caller);
        assert_eq!(found[0].range.start, find_position(text, name), "{name}");
    }
    assert_eq!(
        find_response(&frames, 4)["result"],
        json!([]),
        "a lookup must not publish unopened snapshots"
    );
}

#[test]
fn finds_dev_dependency_integration_tests_and_new_unsaved_binary_targets() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        "[workspace]\nmembers = [\"birds\", \"client\"]\n",
    );
    package(&root, "birds", "");
    let def = source(&root, "birds/src/lib.finch", LIB);
    package(
        &root,
        "client",
        "[dev-dependencies]\nbirds = { path = \"../birds\" }\n",
    );
    source(
        &root,
        "client/src/lib.finch",
        "pub func count() -> Int { 3 }\n",
    );
    let suite = source(
        &root,
        "client/tests/check.finch",
        "import birds\n@Test\nfunc testScore() { #expect(birds.score(1) == 2) }\n",
    );
    let unsaved = path_to_file_uri(&root.join("birds/src/bin/new.finch"));
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&def, LIB),
        open(&unsaved, CALL),
        refs(1, &def, LIB, "score", false),
    ]);
    let found = locations(&frames, 1);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|l| l.uri == suite));
    assert!(found.iter().any(|l| l.uri == unsaved));
}

#[test]
fn imported_dependencies_do_not_add_nonmember_source_files() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        "[workspace]\nmembers = [\"birds\", \"client\"]\n",
    );
    package(&root, "birds", "");
    let def = source(&root, "birds/src/lib.finch", LIB);
    package(
        &root,
        "client",
        &format!("{DEPS}foreign = {{ path = \"../foreign\" }}\n"),
    );
    package(&root, "foreign", DEPS);
    source(
        &root,
        "foreign/src/lib.finch",
        "import birds\npub func call() -> Int { birds.score(2) }\n",
    );
    let text = "import birds\nimport foreign\nfunc main() { print(birds.score(foreign.call())) }\n";
    let caller = source(&root, "client/src/main.finch", text);
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&def, LIB),
        refs(1, &def, LIB, "score", false),
        refs(2, &caller, text, "score", false),
    ]);
    for id in [1, 2] {
        let found = locations(&frames, id);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].uri, caller);
    }
}

#[test]
fn method_on_a_value_returned_by_another_member_is_still_the_same_declaration() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    source(
        &root,
        "finch.toml",
        "[workspace]\nmembers = [\"birds\", \"factory\", \"client\"]\n",
    );
    package(&root, "birds", "");
    let lib = "pub struct Bird { pub let value: Int }\nimpl Bird { pub func score() -> Int { self.value } }\n";
    let def = source(&root, "birds/src/lib.finch", lib);
    package(&root, "factory", DEPS);
    let make = "import birds\npub func make() -> birds.Bird { birds.Bird(value: 9) }\n";
    let factory = source(&root, "factory/src/lib.finch", make);
    package(
        &root,
        "client",
        "[dependencies]\nfactory = { path = \"../factory\" }\n",
    );
    let text = "import factory\nfunc main() { print(factory.make().score()) }\n";
    let caller = source(&root, "client/src/main.finch", text);
    let (_, frames) = drive_lsp(&[
        initialize(&root),
        open(&def, lib),
        refs(1, &def, lib, "score", false),
        refs(2, &caller, text, "score", false),
        refs(3, &def, lib, "Bird", false),
    ]);
    for id in [1, 2] {
        let found = locations(&frames, id);
        assert_eq!(found.len(), 1, "request {id}: {found:?}");
        assert_eq!(found[0].uri, caller);
    }
    let types = locations(&frames, 3);
    for name in ["Bird {", "Bird("] {
        assert!(
            types
                .iter()
                .any(|l| l.uri == factory && l.range.start == find_position(make, name)),
            "{types:?}"
        );
    }
}
