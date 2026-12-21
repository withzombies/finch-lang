//! Indirect consumption of a capture has the same invocation limit as a
//! direct move. The diagnostic belongs on the callback use.
use finch_sema::check_source;

#[test]
fn moving_a_local_alias_makes_the_callback_single_use() {
    for call in [
        "once(consumeAlias)",
        "twice(consumeAlias)",
        "consumeAlias() + again()",
    ] {
        let source = format!(
            r#"
class Item {{ var value: Int }}
func consume(_ item: Item) -> Int {{ item.value }}
func once(_ body: () -> Int) -> Int {{ body() }}
func twice(_ body: () -> Int) -> Int {{ body() + body() }}
func main() {{
    let item = Item(value: 42)
    let consumeAlias = {{
        let alias = item
        return consume(move alias)
    }}
    let again = consumeAlias
    print({call})
}}
"#
        );
        let output = check_source("capture.finch", source);
        let diagnostics = output.diagnostics.diagnostics();
        if call.starts_with("once") {
            assert!(output.is_ok(), "{diagnostics:#?}");
        } else {
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.code.map(|code| code.as_str()) == Some("E0424")
                        && !d.labels.is_empty()),
                "{call}: {diagnostics:#?}"
            );
        }
    }
}
