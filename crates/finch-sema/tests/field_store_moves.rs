//! The caller owns the destination of a field write. A private graph
//! may share a counter without sharing its mutable nodes.

use finch_sema::meta::{MetaError, ModuleSummary};
use finch_sema::{PackageInput, SemaConfig, check_package, check_source};

const GRAPH: &str = r#"
class State { let n: Atomic<Int> = Atomic(0) }
class Node {
    let state: State
    var next: Node? = nil
    weak var observer: Node? = nil
    var copies: [Node] = []
}
func link(_ a: Node, _ b: Node) {
    a.next = .some(b)
    a.observer = .some(b)
    a.copies = [b, b]
}
func pair(_ state: State) -> Node {
    let a = Node(state: state)
    let b = Node(state: state)
    link(a, b)
    link(b, a)
    return a
}
func read(_ node: Node) -> Int { node.state.n.read() }
func count(_ state: State) -> Int { state.n.read() }
actor Holder { let node: Node }
"#;

fn check(body: &str, expected: Option<&str>) {
    let source = format!("{GRAPH}{body}");
    let output = check_source("store.finch", &source);
    let diagnostics = output.diagnostics.diagnostics();
    if let Some(code) = expected {
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == code) && d.primary_span().is_some()),
            "expected {code}\n{body}\n{diagnostics:#?}"
        );
    } else {
        assert!(output.is_ok(), "{body}\n{diagnostics:#?}");
    }
}

#[test]
fn a_private_graph_moves_while_its_counter_remains_readable() {
    check(
        r#"
func install(_ state: State) {
    let node = pair(state)
    let alias = node
    let holder = Holder(node: move alias)
    print(count(state))
}
func spawn(_ state: State) {
    let node = pair(state)
    withScope { group in group.spawn { print(read(move node)) } }
}
func main() {
    let state = State()
    install(state)
    spawn(state)
    let node = pair(state)
    par let before = count(state)
    par let value = read(move node)
    print(before + value + count(state))
}
"#,
        None,
    );
}

#[test]
fn a_shared_descendant_can_still_be_on_loan_or_retained() {
    for handoff in [
        "par let value = read(move node)",
        "let holder = Holder(node: move node)",
    ] {
        check(
            &format!(
                r#"
func main() {{
    let state = State()
    let node = Node(state: state)
    {handoff}
    print(count(move state))
}}
"#
            ),
            Some("E0412"),
        );
    }
    check(
        r#"
func keep(_ state: State) { _ = count(move state) }
func main() { let state = State()
    keep(state) }
"#,
        Some("E0421"),
    );
}

#[test]
fn unknown_and_caller_owned_storage_still_prevent_transfer() {
    check(
        r#"
func save(_ owner: Node, _ state: State) -> Node {
    let next = Node(state: state)
    owner.next = .some(next)
    return next
}
func main() {
    let state = State()
    let owner = Node(state: state)
    let next = save(owner, state)
    let holder = Holder(node: move next)
}
"#,
        Some("E0412"),
    );
    check(
        r#"
func handoff(_ owner: Node, _ next: Node) {
    link(owner, next)
    let holder = Holder(node: move next)
}
"#,
        Some("E0412"),
    );
}

#[test]
fn helper_stores_invalidate_private_aliases_including_weak_links() {
    for write in [
        "link(a,b)",
        "let write = link\n    write(a,b)",
        "observe(a,b)",
        "chain(b, middle, a)",
        "forward(a,b)",
    ] {
        check(
            &format!(
                r#"
func observe(_ a: Node, _ b: Node) {{ a.observer = .some(b) }}
func chain(_ last: Node, _ middle: Node, _ first: Node) {{
    first.next = .some(middle)
    middle.next = .some(last)
}}
func forward(_ dst: Node, _ src: Node) {{ link(dst,src) }}
func main() {{
    let state = State()
    let a = Node(state: state)
    let middle = Node(state: state)
    let b = Node(state: state)
    {write}
    par let value = read(move a)
    b.next = nil
    print(value)
}}
"#
            ),
            Some("E0410"),
        );
    }
}

#[test]
fn exported_writes_remember_which_argument_owns_the_alias() -> Result<(), MetaError> {
    let module = check_source(
        "library.finch",
        r#"
pub class Node { var next: Node? = nil }
pub func make() -> Node { Node() }
pub func link(_ child: Node, to parent: Node) { parent.next = .some(child) }
pub func read(_ n: Node) -> Bool { n.next.isSome }
"#,
    );
    assert!(module.is_ok(), "{:#?}", module.diagnostics.diagnostics());
    let config = SemaConfig::default();
    let summary = module
        .emit_module_summary(module.package.root_module, config.target)
        .ok_or_else(|| MetaError::Serialization("expected module metadata".into()))?;
    let restored = ModuleSummary::from_json(&summary.to_json()?)?;
    restored.verify_compatibility(config.target)?;
    assert_eq!(restored, summary);
    let mut old = restored.clone();
    old.identity.format_version = 4;
    assert!(matches!(
        old.verify_compatibility(config.target),
        Err(MetaError::Incompatible {
            field: "format_version",
            ..
        })
    ));
    let mut external = restored.to_external_module_summary();
    external.module_name = "nodes".into();
    for (statement, valid) in [("print(answer)", true), ("print(nodes.read(child))", false)] {
        let source = format!(
            r#"import nodes
func main() {{
    let root = nodes.make()
    let child = nodes.make()
    nodes.link(child, to: root)
    par let answer = nodes.read(move root)
    {statement}
}}"#
        );
        let mut input = PackageInput::single_file("client.finch", source);
        input.external_modules.push(external.clone());
        let checked = check_package(&input, SemaConfig::default());
        let diagnostics = checked.diagnostics.diagnostics();
        assert_eq!(checked.is_ok(), valid, "{diagnostics:#?}");
        if !valid {
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.code.is_some_and(|c| c.as_str() == "E0410")),
                "{diagnostics:#?}"
            );
        }
    }
    Ok(())
}

#[test]
fn only_known_immutable_function_aliases_use_the_original_summary() {
    let source = r#"
func echo(_ node: Node) -> Node { node }
func main() {
    let item = Node(state: State())
    let alias = read
    let call = alias
    _ = call(item)
    _ = read(move item)
}
"#;
    check(source, None);
    check(
        &source.replace("let alias = read", "var alias = read"),
        Some("E0412"),
    );
    check(
        &source
            .replace("let alias = read", "let alias = echo")
            .replace("_ = call(item)", "let other = call(item)")
            .replace(
                "_ = read(move item)",
                "_ = read(move item)\n    print(read(other))",
            ),
        Some("E0410"),
    );
}

#[test]
fn a_receiver_or_returned_child_must_move_with_its_owner() {
    for setup in [
        "let child = Node(state: State())\n    root.save(child)",
        "let child = Node(state: State())\n    child.attach(to: root)",
        "let child = install(root)",
        "let child = relay(root)",
        "let child = root.createChild()",
        "let child = Node(state: State())\n    projected([root], child)",
        "let child = Node(state: State())\n    generic(root, child)",
    ] {
        let program = format!(
            r#"
impl Node {{
    func save(_ item: Node) {{ self.next = .some(item) }}
    func attach(to owner: Node) {{ owner.next = .some(self) }}
    func createChild() -> Node {{
        let item = Node(state: State())
        self.next = .some(item)
        return item
    }}
}}
func install(_ owner: Node) -> Node {{
    let item = Node(state: State())
    owner.next = .some(item)
    return item
}}
func relay(_ owner: Node) -> Node {{ install(owner) }}
func projected(_ nodes: [Node], _ child: Node) {{ nodes[0].next = .some(child) }}
trait Link {{ func connect(_ child: Node) }}
impl Link for Node {{ func connect(_ child: Node) {{ self.next = .some(child) }} }}
func generic<T: Link>(_ owner: T, _ child: Node) {{ owner.connect(child) }}
func main() {{
    let root = Node(state: State())
    {setup}
    par let n = read(move root)
    print(n)
}}
"#
        );
        check(&program, None);
        check(
            &program.replace("print(n)", "child.next = nil\n    print(n)"),
            Some("E0410"),
        );
        check(&program.replace("move root", "move child"), Some("E0412"));
    }
}
