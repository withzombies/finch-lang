use super::{CodecNode, ParseErr, Tree};

fn json(input: &str) -> Result<(Tree, usize), ParseErr> {
    super::json(input, usize::MAX)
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
    assert_eq!(tree.nodes.len(), 2 * DEPTH + 1);
    let mut node = root;
    for _ in 0..DEPTH {
        let items = tree.items(node).expect("an array");
        assert_eq!(items.len(), 1);
        let [field] = tree.object(items[0]).expect("an object") else {
            panic!("expected one field")
        };
        assert_eq!(tree.text(field.key), "x");
        node = field.value;
    }
    assert!(matches!(tree.nodes[node], CodecNode::Bool(true)));
    text.pop();
    assert!(matches!(json(&text), Err(ParseErr::Syntax(_))));
}

#[test]
fn strict_escapes_and_utf8_runs() {
    for bad in [r#""\u+041""#, r#""\uD83D\u+000""#, r#""\u123""#] {
        assert!(matches!(json(bad), Err(ParseErr::Syntax(_))));
    }
    let prefix = "é🪶".repeat(DEPTH);
    let raw = format!(r#""{prefix}\n\uD83D\uDC26{prefix}""#);
    let (tree, root) = json(&raw).expect("escaped scalar between ordinary runs");
    let CodecNode::Str(s) = tree.nodes[root] else {
        panic!("expected a string")
    };
    assert_eq!(tree.text(s), format!("{prefix}\n🐦{prefix}"));
}

#[test]
fn a_completed_child_belongs_to_its_immediate_parent() {
    for doc in [r#"[1,]"#, r#"{"x":true,}"#, "[1 2]", "[[] []]", "[]{}"] {
        assert!(matches!(json(doc), Err(ParseErr::Syntax(_))), "{doc}");
    }
    let duplicate = json(r#"{"x":0,"a":[{"x":1,"\u0078":2}]}"#);
    assert!(matches!(duplicate, Err(ParseErr::DuplicateKey(k)) if k == "x"));
}

#[test]
fn stops_at_the_bracket_that_passes_the_limit() {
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
    // An unfinished text is refused at the same place, before it is stored.
    at(super::json(&"[".repeat(DEPTH), 3), 3, 3);
}
