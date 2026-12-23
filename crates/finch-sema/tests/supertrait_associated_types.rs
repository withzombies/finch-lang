//! A trait can use the associated types of the traits that it requires.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::check_source;

fn source(returned: &str) -> String {
    format!(
        r#"
trait Driver {{
    associatedtype Conn: Send
    associatedtype Failure: Send
    func open() -> Result<Self.Conn, Self.Failure>
}}
trait Tested: Driver {{
    func number(_ conn: Self.Conn, _ n: Int) -> Result<Int, Self.Failure>
    func block<T>(_ conn: Self.Conn, _ body: (Self.Conn) -> Result<T, Self.Failure>) -> Result<T, Self.Failure>
    func ping(_ conn: Self.Conn) -> Result<Void, Self.Failure>? {{ nil }}
}}
trait Slow: Tested {{ func wait(_ conn: Self.Conn) -> Self.Failure }}
struct Link {{ let id: Int }}
enum Failed {{ case no }}
struct Notes {{}}
impl Slow for Notes {{ func wait(_ conn: Link) -> Failed {{ .no }} }}
impl Tested for Notes {{
    func number(_ conn: Link, _ n: Int) -> Result<{returned}, Failed> {{ .ok(n) }}
    func block<T>(_ conn: Link, _ body: (Link) -> Result<T, Failed>) -> Result<T, Failed> {{ body(conn) }}
}}
impl Driver for Notes {{ func open() -> Result<Link, Failed> {{ .ok(Link(id: 1)) }} }}
func first<D: Tested>(_ driver: D) -> Result<Int, D.Failure> {{
    let conn = driver.open()?
    return driver.block(conn) {{ held in driver.number(held, 1) }}
}}
func use() -> Bool {{ first(Notes()).isOk }}
"#
    )
}

#[test]
fn a_requirement_can_name_an_inherited_associated_type() {
    let output = check_source("tested.finch", source("Int"));
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}

#[test]
fn an_implementation_must_match_the_inherited_type() {
    // The error names the type of the driver, not `Notes.Failure`.
    let output = check_source("tested.finch", source("Link"));
    let text = format!("{:#?}", output.diagnostics.diagnostics());
    assert!(text.contains("E0273"), "{text}");
    assert!(text.contains("expected `Result<Int, Failed>`"), "{text}");
}

#[test]
fn the_supertrait_can_be_declared_later() {
    let text = source("Int");
    let start = text.find("trait Driver").expect("the supertrait");
    let end = text.find("trait Tested").expect("the trait");
    let moved = format!("{}{}{}", &text[..start], &text[end..], &text[start..end]);
    let output = check_source("tested.finch", moved);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}
