//! The files in `tests/` share the module in `tests/support/`.

use super::*;

#[test]
fn a_test_and_its_helpers_see_each_other() {
    let tmp = TempDir::new().unwrap();
    let write = |path: &str, text: &str| {
        let path = tmp.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path_to_file_uri(&path)
    };
    write(
        "finch.toml",
        "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n",
    );
    write("src/lib.finch", "pub func price() -> Int { 3 }\n");
    write("tests/support/prices.finch", "func cheap() -> Int { 1 }\n");
    let helper = "import shop\n\npub func total() -> Int { shop.price() + cheap() }\n";
    let helper_uri = write("tests/support/total.finch", helper);
    let test = "import support\n\n@Test\nfunc addsUp() { #expect(support.total() == 4) }\n";
    let test_uri = write("tests/shop_test.finch", test);

    let (status, frames) = drive_lsp(&[
        init_msg(tmp.path()),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        did_open_msg(&test_uri, test),
        did_open_msg(&helper_uri, helper),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": test_uri }, "position": find_position(test, "total()") }
        }),
        json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
        json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    ]);
    assert_eq!(status, ExitStatus::Clean);
    let latest = latest_diagnostics_by_uri(&frames);
    for uri in [&test_uri, &helper_uri] {
        assert!(latest.get(uri).is_some_and(Vec::is_empty), "{latest:#?}");
    }
    let found: Location =
        serde_json::from_value(find_response(&frames, 10)["result"].clone()).unwrap();
    assert!(
        found.uri.ends_with("/tests/support/total.finch"),
        "{found:?}"
    );
    assert_eq!(found.range.start.line, 2);
}
