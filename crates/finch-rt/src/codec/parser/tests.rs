use super::{CodecNode, ParseErr};

fn json(input: &str) -> Result<(Vec<CodecNode>, usize), ParseErr> {
    super::json(input, usize::MAX)
}

fn tiny(input: &str) -> Result<(Vec<CodecNode>, usize), ParseErr> {
    super::tiny(input, usize::MAX)
}

// Exercise the same transitions under Miri without allocating a large tree.
const DEPTH: usize = if cfg!(miri) { 4 } else { 25_000 };

#[test]
fn json_closes_mixed_parents_and_drops_partial_documents_iteratively() {
    let mut text = r#"[{"x":"#.repeat(DEPTH);
    assert!(matches!(json(&text), Err(ParseErr::Syntax(_))));
    text.push_str("true");
    text.push_str(&"}]".repeat(DEPTH));
    let (tree, root) = json(&text).expect("complete JSON document");
    assert_eq!(tree.len(), 2 * DEPTH + 1);
    let mut node = root;
    for _ in 0..DEPTH {
        let CodecNode::Array(items) = &tree[node] else {
            panic!("expected an array")
        };
        assert_eq!(items.len(), 1);
        let CodecNode::Object { keys, entries, .. } = &tree[items[0]] else {
            panic!("expected an object")
        };
        assert_eq!(keys, &["x"]);
        node = entries["x"];
    }
    assert!(matches!(tree[node], CodecNode::Bool(true)));
    text.pop();
    assert!(matches!(json(&text), Err(ParseErr::Syntax(_))));
}

#[test]
fn tiny_requires_the_last_separator_at_every_depth() {
    let mut text = "Node{next=".repeat(DEPTH);
    assert!(matches!(tiny(&text), Err(ParseErr::Syntax(_))));
    text.push_str("null");
    text.push_str(&";}".repeat(DEPTH));
    let (tree, root) = tiny(&text).expect("complete Tiny document");
    let mut node = root;
    for _ in 0..DEPTH {
        let CodecNode::Object {
            type_name, entries, ..
        } = &tree[node]
        else {
            panic!("expected a Tiny record")
        };
        assert_eq!(type_name.as_deref(), Some("Node"));
        node = entries["next"];
    }
    assert!(matches!(tree[node], CodecNode::Null));
    text.truncate(text.len() - 2);
    text.push('}');
    assert!(matches!(tiny(&text), Err(ParseErr::Syntax(_))));
}

#[test]
fn strict_escapes_and_utf8_runs_in_both_formats() {
    for parse in [json, tiny] {
        for bad in [r#""\u+041""#, r#""\uD83D\u+000""#, r#""\u123""#] {
            assert!(matches!(parse(bad), Err(ParseErr::Syntax(_))));
        }
        let prefix = "é🪶".repeat(DEPTH);
        let raw = format!(r#""{prefix}\n\uD83D\uDC26{prefix}""#);
        let (tree, root) = parse(&raw).expect("escaped scalar between ordinary runs");
        let CodecNode::Str(s) = &tree[root] else {
            panic!("expected a string")
        };
        assert_eq!(s, &format!("{prefix}\n🐦{prefix}"));
    }
}

#[test]
fn a_completed_child_belongs_to_its_immediate_parent() {
    for doc in [r#"[1,]"#, r#"{"x":true,}"#, "[1 2]", "[[] []]", "[]{}"] {
        assert!(matches!(json(doc), Err(ParseErr::Syntax(_))), "{doc}");
    }
    for doc in ["A{x=B{};y=1}", "A{x=B{y=1};}", "A{x=B{};;}", "A{x=1,}"] {
        assert!(matches!(tiny(doc), Err(ParseErr::Syntax(_))), "{doc}");
    }
    for duplicate in [
        json(r#"{"x":0,"a":[{"x":1,"\u0078":2}]}"#),
        tiny("A{x=0;a=B{x=1;x=2;};}"),
    ] {
        assert!(matches!(duplicate, Err(ParseErr::DuplicateKey(k)) if k == "x"));
    }
}

#[test]
fn both_formats_stop_at_the_bracket_that_passes_the_limit() {
    let at = |result, limit: usize, offset: usize| {
        let want = format!(
            "more than {limit} arrays and objects inside each other at byte offset {offset}"
        );
        assert!(matches!(result, Err(ParseErr::Syntax(found)) if found == want));
    };
    let list = r#"[[],{"a":[]}]"#;
    assert!(super::json(list, 3).is_ok());
    at(super::json(list, 2), 2, 9);
    at(super::json(list, 1), 1, 1);
    at(super::json("{}", 0), 0, 0);
    assert!(super::json("7", 0).is_ok());
    let record = "A{x=B{};y=B{z=C{};};}";
    assert!(super::tiny(record, 3).is_ok());
    at(super::tiny(record, 2), 2, 15);
    // An unfinished text is refused at the same place, before it is stored.
    at(super::json(&"[".repeat(DEPTH), 3), 3, 3);
}
