//! A type that stores an associated type is `Send` if the trait declares
//! that associated type `Send`. Every implementation then has to keep it.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::{
    PackageInput, SemaConfig, SemaOutput, SupportedTarget, check_package, check_source,
};

fn source(bound: &str, rest: &str) -> String {
    format!(
        r#"
trait Endpoint {{
    associatedtype Conn{bound}
    func open() -> Self.Conn
}}
class Pool<E: Endpoint & Send> {{
    let endpoint: E
    let idle: Mutex<[E.Conn]>
}}
struct Slot<E: Endpoint> {{ let conn: E.Conn? }}
enum Reply<E: Endpoint> {{
    case fresh(E.Conn)
    case none
}}
class Link {{ let turn: Semaphore = Semaphore(1) }}
class Counter {{ var n: Int }}
struct Notes {{ let n: Int }}
func shared<T: Send>(_ value: T) -> Bool {{ true }}
{rest}
"#
    )
}

const NOTES: &str = "impl Endpoint for Notes { func open() -> Link { Link() } }";

fn check(bound: &str, rest: &str) -> SemaOutput {
    check_source("endpoints.finch", source(bound, rest))
}

fn errors(output: &SemaOutput) -> String {
    format!("{:#?}", output.diagnostics.diagnostics())
}

#[test]
fn a_declared_bound_makes_the_owner_shareable() {
    for body in [
        "func use<E: Endpoint & Send>(_ e: E) -> Bool { shared(Pool(endpoint: e, idle: Mutex([]))) }",
        "func use<E: Endpoint>(_ slot: Slot<E>, _ reply: Reply<E>) -> Bool { shared(slot) && shared(reply) }",
        "func use(_ pool: Pool<Notes>) -> Int { par let n = pool.idle.read().count
    return n }",
        "struct Owner { let pool: Pool<Notes> }
func use(_ owner: Owner) -> Bool { shared(owner) }",
    ] {
        let output = check(": Send", &format!("{NOTES}\n{body}"));
        assert!(output.is_ok(), "{body}\n{}", errors(&output));
    }
}

#[test]
fn without_a_declared_bound_a_generic_owner_stays_on_its_task() {
    let output = check(
        "",
        "func use<E: Endpoint & Send>(_ pool: Pool<E>) -> Bool { shared(pool) }",
    );
    assert!(!output.is_ok());
    let text = errors(&output);
    assert!(
        text.contains("type `Pool<E>` does not satisfy required bound `Send`"),
        "{text}"
    );
}

#[test]
fn without_a_declared_bound_a_known_implementation_decides() {
    let uses = "func use(_ pool: Pool<Notes>) -> Bool { shared(pool) }
func slot(_ slot: Slot<Notes>) -> Bool { shared(slot) }";
    let link = check("", &format!("{NOTES}\n{uses}"));
    assert!(link.is_ok(), "`Link` is `Send`: {}", errors(&link));

    let counter = "impl Endpoint for Notes { func open() -> Counter { Counter(n: 0) } }";
    for one in uses.lines() {
        let output = check("", &format!("{counter}\n{one}"));
        assert!(!output.is_ok(), "`Counter` has mutable state: {one}");
        assert!(errors(&output).contains("Send"), "{}", errors(&output));
    }
}

#[test]
fn an_implementation_cannot_break_the_bound() {
    let output = check(
        ": Send",
        "impl Endpoint for Notes { func open() -> Counter { Counter(n: 0) } }",
    );
    assert!(!output.is_ok(), "`Counter` has mutable state");
    assert!(errors(&output).contains("Send"), "{}", errors(&output));
}

/// A holder answers the same for a generic type of its own module and for an
/// imported one: the implementation that it names decides.
#[test]
fn a_holder_of_an_imported_owner_follows_the_known_implementation() {
    let library = check_source(
        "ends.finch",
        "pub trait Endpoint { associatedtype Conn
    func open() -> Self.Conn }
pub struct Slot<E: Endpoint> { pub let conn: E.Conn? }
pub enum Reply<E: Endpoint> { case fresh(E.Conn)
    case none }
pub class Pool<E: Endpoint> { let idle: Mutex<[E.Conn]> }
",
    );
    assert!(library.is_ok(), "{}", errors(&library));
    let summary = library
        .emit_module_summary(library.package.root_module, SupportedTarget::MacOsArm64)
        .expect("a summary");
    let mut external = summary.to_external_module_summary();
    external.module_name = "ends".into();

    let link = "class Link { let turn: Semaphore = Semaphore(1) }";
    let counter = "class Link { var n: Int = 0 }";
    for stored in ["Slot", "Reply", "Pool"] {
        for (class, is_send) in [(link, true), (counter, false)] {
            let source = format!(
                "import ends
{class}
struct Notes {{ let n: Int }}
impl ends.Endpoint for Notes {{ func open() -> Link {{ Link() }} }}
struct Owner {{ let stored: ends.{stored}<Notes> }}
func shared<T: Send>(_ value: T) -> Bool {{ true }}
func use(_ owner: Owner) -> Bool {{ shared(owner) }}
"
            );
            let mut app = PackageInput::single_file("app.finch", source.clone());
            app.external_modules.push(external.clone());
            let output = check_package(&app, SemaConfig::default());
            if is_send {
                assert!(output.is_ok(), "{source}\n{}", errors(&output));
                continue;
            }
            let [error] = output.diagnostics.diagnostics() else {
                panic!("one error for {source}\n{}", errors(&output));
            };
            assert_eq!(
                error.code.map(|code| code.to_string()),
                Some("E0368".into())
            );
            let at = error.primary_span().map(|span| span.start.0 as usize);
            assert_eq!(at, source.rfind("shared(owner)"), "{error:#?}");
        }
    }
}
