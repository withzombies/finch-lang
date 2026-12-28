//! Regression cases for actor turns, conditional sharing and caller-side ownership.

use finch_sema::{
    PackageInput, SemaConfig, SemaOutput, SendCondition, check_package, check_source,
};

fn accept(src: &str) -> SemaOutput {
    let out = check_source("actors.finch", src);
    assert!(out.is_ok(), "{:#?}", out.diagnostics.diagnostics());
    out
}

fn reject(src: &str, code: &str) {
    let out = check_source("actors.finch", src);
    let diagnostics = out.diagnostics.diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some(code) && !d.labels.is_empty()),
        "expected {code} with a location\n{src}\n{diagnostics:#?}",
    );
}

#[test]
fn one_seat_two_callers() {
    let out = accept(
        r#"
actor Flight { var remaining: Int }
impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }
    func seatsLeft() -> Int { self.remaining }
}
func book(_ flight: Flight) -> Flight? { flight.reserve() }
func main() {
    let flight = Flight(remaining: 1)
    par let bookingA = book(flight)
    par let bookingB = book(flight)
    precondition(bookingA.isSome != bookingB.isSome)
    precondition(flight.seatsLeft() == 0)
}
"#,
    );
    let flight = &out.package.modules[&out.package.root_module].classes[0];
    let facts = &out.package.type_facts[&flight.def_id];
    assert!(flight.is_actor() && *facts.send_condition() == SendCondition::Always);
}

#[test]
fn only_self_in_a_turn_may_access_state() {
    for src in [
        "func leak(_ a: Desk) -> Int { a.value }",
        "func set(_ a: Desk) { a.value = 1 }",
        "func maybe(_ a: Desk?) -> Int? { a?.value }",
        "impl Desk { func inspect(_ other: Desk) -> Int { other.value } }",
    ] {
        reject(&format!("actor Desk {{ var value: Int }}\n{src}"), "E0415");
    }
    reject(
        "class Buffer { var x: Int }\nactor Desk { let state: Buffer }\nimpl Desk { func leak() -> Buffer? { .some(self.state) } }",
        "E0416",
    );
    reject("actor Desk {}\nclass C { weak var d: Desk? }", "E0219");
    reject(
        "actor Desk {}\nimpl Drop for Desk { func drop() {} }",
        "E0263",
    );
}

#[test]
fn cleanup_cannot_wait_for_an_actor() {
    reject(
        r#"
actor Desk {}
impl Desk { func touch() {} }
func helper(_ desk: Desk) { desk.touch() }
func run(_ desk: Desk) {
    scoped { print(1) } onExit: { helper(desk) }
}
"#,
        "E0432",
    );
}

#[test]
fn class_sharing_requires_fixed_shareable_fields() {
    let src = r#"
class Box<T> { let item: T }
class Fixed { let number: Int }
class Flight { var remaining: Int }
class Holder { let flight: Flight }
class Counter { let value: Atomic<Int> }
actor Desk { let privateState: Flight }
func send<T: Send>(_ value: T) {}
"#;
    accept(&format!(
        r#"{src}
func run(_ desk: Desk, _ counter: Counter) {{
    send(desk)
    send(counter)
    let fixed = Fixed(number: 12)
    par let left = send(fixed)
    par let right = send(Box(item: fixed))
}}
"#
    ));
    for ty in ["Flight", "Holder", "Box<Flight>"] {
        let program = format!("{src}\nfunc fail(_ value: {ty}) {{ send(value) }}");
        let out = check_source("class.finch", program);
        assert!(
            out.diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.message.contains("Send")),
            "{ty} must fail its Send bound\n{:#?}",
            out.diagnostics.diagnostics()
        );
    }
}

const PRIVATE: &str = r#"
class Flight { var remaining: Int }
impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }
}
func book(_ f: Flight) -> Flight? { f.reserve() }
func accept(_ f: Flight) -> Int { f.remaining }
func attempt(_ flight: Flight) -> (Flight, Bool) {
    if let updated = book(flight) { return (updated, true) }
    return (flight, false)
}
"#;

#[test]
fn nested_wrappers_check_stored_values_for_sharing_and_transfer() {
    fn reject_at(source: &str, code: &str, expression: &str) {
        let out = check_source("nested.finch", source);
        let diagnostics = out.diagnostics.diagnostics();
        assert_eq!(out.diagnostics.error_count(), 1, "{diagnostics:?}");
        assert!(
            diagnostics.iter().any(|d| {
                d.code.is_some_and(|c| c.as_str() == code)
                    && d.primary_span().and_then(|s| source.get(s.range())) == Some(expression)
            }),
            "{diagnostics:?}"
        );
    }

    let types = r#"
class State { var n: Int }
struct Box<T, Tag> { let value: T }
"#;
    // A non-Send tag has no storage. Moving State into the stored slot
    // instead must make the entire nested value fail the bound.
    let share = types.to_owned()
        + r#"
func require<T: Send>(_ x: T) {}
func main() {
    let inner = Box<Int, State>(value: 2)
    let wrapped = Box<Box<Int, State>, Int>(value: inner)
    require(wrapped)
}
"#;
    accept(&share);
    let private = share
        .replace("Box<Int, State>", "Box<State, Int>")
        .replace("value: 2", "value: State(n: 2)");
    reject_at(&private, "E0368", "require(wrapped)");
    let shared_call = private
        .replace(
            "func require<T: Send>(_ x: T) {}",
            "func read(_ x: Box<Box<State, Int>, Int>) -> Int { x.value.value.n }",
        )
        .replace(
            "require(wrapped)",
            "par let count = read(wrapped)\n    print(count)",
        );
    reject_at(&shared_call, "E0421", "wrapped");
    let checked = check_source("nested.finch", &shared_call);
    let diagnostic = &checked.diagnostics.diagnostics()[0];
    assert!(
        diagnostic.message.contains("Box<Box<State"),
        "{diagnostic:?}"
    );
    assert!(!diagnostic.message.contains("closure environment"));

    // An ordinary private object can move. A task-local cursor cannot.
    let transfer = types.to_owned()
        + r#"
func take(_ x: Box<Box<State, () -> Int>, Int>) -> Int { x.value.value.n }
func main() {
    let inner = Box<State, () -> Int>(value: State(n: 2))
    let wrapped = Box<Box<State, () -> Int>, Int>(value: inner)
    par let result = take(move wrapped)
    print(result)
}
"#;
    accept(&transfer);
    let cursor = transfer + "impl Cursor for State { func next() -> Int? { .some(self.n) } }";
    reject_at(&cursor, "E0418", "wrapped");
}

#[test]
fn recursive_enum_edges_do_not_hide_nested_payloads() {
    let source = r#"
class State { var n: Int }
enum Tree<T> {
    case children([Tree<T>])
    case value(T)
}
func require<T: Send>(_ x: T) {}
func main() {
    let inner = Tree<Int>.value(2)
    let outer = Tree<Tree<Int>>.value(inner)
    require(outer)
}
"#;
    accept(source);
    reject(
        &source
            .replace("Tree<Int>", "Tree<State>")
            .replace(".value(2)", ".value(State(n: 2))"),
        "E0368",
    );
}

#[test]
fn child_results_are_fresh_bindings_and_can_be_moved_again() {
    let body = r#"
func run() {
    let flight = Flight(remaining: 1)
    let alias = flight
    par let first = attempt(move flight)
    par let inline = accept(Flight(remaining: 1))
    let (flight, sold) = first
    par let second = attempt(move flight)
    let (again, soldAgain) = second
    precondition(sold && !soldAgain && again.remaining == 0)
    print(inline)
}
"#;
    accept(&format!("{PRIVATE}{body}"));
    reject(
        &format!(
            "{PRIVATE}{}",
            body.replace("print(inline)", "print(alias.remaining)")
        ),
        "E0410",
    );
    reject(
        &format!(
            "{PRIVATE}{}",
            body.replace("attempt(move flight)", "attempt(flight)")
        ),
        "E0421",
    );
}

#[test]
fn moves_are_explicit_at_every_call_and_never_hidden_in_function_values() {
    let src = format!(
        r#"{PRIVATE}
func dispatch(_ flight: Flight) -> Int {{
    let input = flight
    par let n = accept(move input)
    return n
}}
func forward(_ job: Flight) -> Int {{ dispatch(move job) }}
"#
    );
    let out = accept(&format!(
        "{src}func main() {{ let f = Flight(remaining: 1)\n print(forward(move f)) }}"
    ));
    for f in &out.package.modules[&out.package.root_module].functions {
        if matches!(f.name.as_str(), "dispatch" | "forward") {
            assert!(f.params[0].move_origin.is_some() && f.params[0].is_sending);
        }
    }
    reject(
        &format!("{src}func fail(_ f: Flight) {{ let _ = forward(f) }}"),
        "E0421",
    );
    reject(
        &format!("{src}func fail() {{ let job: (Flight) -> Int = dispatch }}"),
        "E0417",
    );
    reject(
        &format!(
            "{src}trait Work {{ func run(_ input: Flight) -> Int }}\nstruct Worker {{}}\nimpl Work for Worker {{ func run(_ input: Flight) -> Int {{ dispatch(move input) }} }}"
        ),
        "E0417",
    );
}

#[test]
fn move_value_preserves_other_copies_but_actor_storage_can_retain_handles() {
    let src = r#"
actor Flight {}
struct Ticket { let flight: Flight }
actor Archive { var tickets: [Ticket] = [] }
impl Archive { func save(_ ticket: Ticket) { self.tickets = self.tickets.appending(ticket) } }
func book(_ f: Flight) {}
func run() {
    let archive = Archive()
    let flight = Flight()
    let ticket = Ticket(flight: flight)
    let copy = ticket
    archive.save(move ticket)
    book(copy.flight)
    book(flight)
}
"#;
    accept(src);
    reject(
        &src.replace("book(copy.flight)", "book(ticket.flight)"),
        "E0410",
    );
    reject(&src.replace("book(flight)", "book(move flight)"), "E0412");
}

#[test]
fn private_actor_inputs_need_ownership_and_cannot_return() {
    let src = format!(
        r#"{PRIVATE}
actor Desk {{ let state: Flight }}
impl Desk {{
    func remaining() -> Int {{ self.state.remaining }}
    func check(_ flight: Flight) -> Int {{ flight.remaining }}
}}
func run() {{
    let input = Flight(remaining: 1)
    let other = Flight(remaining: 2)
    let desk = Desk(state: move input)
    print(desk.check(move other))
    print(desk.remaining())
}}"#
    );
    accept(&src);
    reject(&src.replace("move input", "input"), "E0421");
    reject(&src.replace("move other", "other"), "E0421");
    reject(
        &src.replace("print(desk.remaining())", "print(input.remaining)"),
        "E0410",
    );
    reject(
        &format!(
            "{src}\nimpl Desk {{ func take() {{ let copy = self.state\n print(accept(move copy)) }} }}"
        ),
        "E0412",
    );
    reject(
        &format!(
            "{src}\nimpl Desk {{ func leak() {{ par let n = accept(self.state)\n print(n) }} }}"
        ),
        "E0415",
    );
    reject(
        &format!(
            "{src}\nimpl Desk {{ func leak() {{ withScope {{ s in s.spawn {{ print(self.state.remaining) }} }} }} }}"
        ),
        "E0415",
    );
}

#[test]
fn child_may_consume_once_and_never_capture_a_second_alias() {
    let src = format!(
        r#"{PRIVATE}
func run() {{
    let input = Flight(remaining: 1)
    let alias = input
    withScope {{ scope in
        scope.spawn {{ print(accept(move input)) }}
    }}
}}"#
    );
    accept(&src);
    reject(
        &src.replace(
            "print(accept(move input))",
            "print(accept(move input))\n print(alias.remaining)",
        ),
        "E0410",
    );
    reject(
        &src.replace("scope.spawn {", "scope.spawn { print(alias.remaining)\n"),
        "E0423",
    );
    reject(
        &src.replace("    }\n}", "    }\n print(alias.remaining)\n}"),
        "E0410",
    );
}

#[test]
fn helper_result_aliases_and_loop_edges_preserve_ownership() {
    let cases = [
        (
            "let b = echo(a)\n print(accept(move b))\n print(a.remaining)",
            "E0410",
        ),
        ("let b = echo(a)\n consume(b, move a)", "E0411"),
        ("let b = echo(a)\n consume(move a, b)", "E0411"),
        (
            "let b = echo(a)\n if flag { print(accept(move b)) }\n print(a.remaining)",
            "E0410",
        ),
        ("while flag { print(accept(move a)) }", "E0410"),
        (
            "let job = { a.remaining }\n print(accept(move a))\n print(job())",
            "E0410",
        ),
    ];
    let src = format!(
        "{PRIVATE}func echo(_ x: Flight) -> Flight {{ x }}\nfunc consume(_ a: Flight, _ b: Flight) {{}}\n"
    );
    for (body, code) in cases {
        reject(
            &format!("{src}func f(_ flag: Bool) {{ let a = Flight(remaining: 2)\n {body} }}"),
            code,
        );
    }
    accept(&format!(
        "{src}func f(_ flag: Bool) {{ let a = Flight(remaining: 1)\n if flag {{ print(accept(move a))\n return }}\n print(a.remaining) }}"
    ));
    accept(&format!(
        "{src}func f(_ flag: Bool) {{ while flag {{ let a = Flight(remaining: 2)\n print(accept(move a)) }} }}"
    ));
}

#[test]
fn imported_ownership_is_checked_even_if_the_defining_body_is_absent()
-> Result<(), finch_sema::meta::MetaError> {
    use finch_sema::meta::{MetaError, ModuleSummary};
    let module = accept(
        r#"
pub class Flight { var seats: Int }
pub actor Desk { var visits: Int }
pub class Shelf { var saved: Flight? = nil }
pub func shelf() -> Shelf { Shelf() }
pub func savedCount(_ owner: Shelf) -> Int {
    guard let flight = owner.saved else { return -1 }
    return flight.seats
}
pub func reserve(_ flight: Flight) -> Int {
    flight.seats -= 1
    return flight.seats
}
pub class Inventory { let count: Atomic<Int> }
pub func keep(_ count: Atomic<Int>) -> Inventory { Inventory(count: move count) }
impl Flight {
    pub func save(in owner: Shelf) { owner.saved = .some(self) }
    pub func seatsLeft() -> Int { self.seats }
}
pub func make() -> Flight { Flight(seats: 1) }
pub func echo(_ f: Flight) -> Flight { f }
pub func count(_ f: Flight) -> Int { f.seats }
pub func dispatch(_ f: Flight) -> Int {
    par let booked = count(move f)
    return booked
}
"#,
    );
    let target = SemaConfig::default().target;
    let exported = module
        .emit_module_summary(module.package.root_module, target)
        .ok_or_else(|| MetaError::Serialization("module must emit metadata".into()))?;
    let summary = ModuleSummary::from_json(&exported.to_json()?)?;
    summary.verify_compatibility(target)?;
    assert_eq!(summary, exported);
    let mut missing_effect = summary.clone();
    for f in &mut missing_effect.functions {
        if f.name == "save" {
            f.ownership_summary = None;
        }
    }
    assert!(matches!(
        missing_effect.verify_compatibility(target),
        Err(MetaError::Incompatible {
            field: "fingerprint",
            ..
        })
    ));
    assert!(
        summary
            .types
            .iter()
            .any(|t| t.name == "Desk" && t.kind == finch_sema::meta::MetaTypeKind::Actor)
    );
    // The effects of an input are private to the checker. Read the exported form.
    let returns_first_input = |f: &finch_sema::meta::MetaFuncEntry| {
        serde_json::to_value(&f.ownership_summary)
            .is_ok_and(|effects| effects["params"][0]["returned"] == true)
    };
    assert!(
        summary
            .functions
            .iter()
            .any(|f| f.name == "echo" && returns_first_input(f))
    );
    assert!(
        summary
            .functions
            .iter()
            .any(|f| f.name == "dispatch" && f.params[0].is_sending)
    );
    let mut external = summary.to_external_module_summary();
    external.module_name = "flights".into();
    let check = |body: &str| {
        let src = format!(
            "import flights\nclass Unrelated {{}}\nfunc client() {{\n let flight = flights.make()\n {body}\n}}"
        );
        let mut input = PackageInput::single_file("client.finch", src);
        input.external_modules.push(external.clone());
        check_package(&input, SemaConfig::default())
    };
    let valid = check(
        "print(flight.seatsLeft())\n let _ = flights.dispatch(move flight)\n let c = Atomic(0)\n let _ = flights.keep(move c)",
    );
    assert!(valid.is_ok(), "{:#?}", valid.diagnostics.diagnostics());
    for (body, code) in [
        ("let _ = flights.dispatch(flight)", "E0421"),
        (
            "let owner = flights.shelf()\n flight.save(in: owner)\n par let n = flights.reserve(move flight)\n print(flights.savedCount(owner))\n print(n)",
            "E0412",
        ),
        ("let c = Atomic(0)\n let _ = flights.keep(c)", "E0421"),
        (
            "let c = Atomic(0)\n let _ = flights.keep(move c)\n print(c.read())",
            "E0410",
        ),
        (
            "let same = flights.echo(flight)\n let _ = flights.dispatch(move same)\n print(flights.count(flight))",
            "E0410",
        ),
        (
            "let cb: (flights.Flight) -> Int = flights.dispatch",
            "E0417",
        ),
    ] {
        let out = check(body);
        assert!(
            out.diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == code)),
            "{body}\n{:#?}",
            out.diagnostics.diagnostics()
        );
    }
    // A direct embedder can hand the checker a summary without going
    // through the on-disk fingerprint verifier. Missing information must
    // never make an aliasing method look like a simple read.
    let mut incomplete = missing_effect.to_external_module_summary();
    incomplete.module_name = "flights".into();
    let mut input = PackageInput::single_file(
        "client.finch",
        r#"
import flights
func client() {
    let flight = flights.make()
    let owner = flights.shelf()
    flight.save(in: owner)
    par let n = flights.reserve(move flight)
    print(flights.savedCount(owner))
    print(n)
}
"#,
    );
    input.external_modules.push(incomplete);
    let out = check_package(&input, SemaConfig::default());
    assert!(
        out.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|c| c.as_str() == "E0412"))
    );
    Ok(())
}

#[test]
fn reassignment_updates_live_closure_aliases_and_branches() {
    for reader in [
        "{ current.remaining }",
        "{ () -> Int in let result = current.remaining\n current = Flight(remaining: 0)\n return result }",
    ] {
        for assignment in ["current = next", "if switchNow { current = next }"] {
            let src = format!(
                r#"{PRIVATE}
func check(_ switchNow: Bool) {{
    var current = Flight(remaining: 1)
    let next = Flight(remaining: 2)
    let read = {reader}
    {assignment}
    par let n = accept(move next)
    print(read())
    print(n)
}}
"#
            );
            reject(&src, "E0410");
        }
    }
    let escaped = format!(
        r#"{PRIVATE}
func save(_ f: () -> Int) -> () -> Int {{ f }}
func check() {{
    var current = Flight(remaining: 1)
    let read = save {{ current.remaining }}
    let next = Flight(remaining: 2)
    current = next
    par let n = accept(move next)
    print(read())
    print(n)
}}
"#
    );
    reject(&escaped, "E0412");
}

#[test]
fn locks_keep_aliases_of_protected_handles() {
    for operation in [
        "let lock = Mutex(flight)",
        "let lock = Mutex(Flight())\n let _ = lock.update { _ in flight }",
        "let lock = Mutex(Flight())\n let _ = lock.withLock { _ in (flight, true) }",
        "let lock = Mutex(Flight())\n let other = Mutex(0)\n let _ = sync.withLocks(lock, other) { _, n in ((flight, n), true) }",
    ] {
        let src = format!(
            r#"import sync
actor Flight {{}}
func book(_ f: Flight) {{}}
func check() {{
    let flight = Flight()
    {operation}
    book(move flight)
    book(lock.read())
}}
"#
        );
        reject(&src, "E0412");
        accept(&src.replace("book(move flight)", "book(flight)"));
    }
}

#[test]
fn closure_writes_and_moves_reach_the_caller_on_every_exit() {
    let src = format!(
        r#"{PRIVATE}
class Holder {{ var saved: Flight? = nil }}
func once(_ body: () -> Void) {{ body() }}
func check(_ flag: Bool) {{
    let holder = Holder()
    let alias = holder
    let flight = Flight(remaining: 1)
    let old = flight
    BODY
}}
"#
    );
    for body in [
        "once { holder.saved = .some(flight) }",
        "once { if flag { holder.saved = .some(flight)\n return } }",
        "let store = { holder.saved = .some(flight) }\n store()",
        "withScope { scope in holder.saved = .some(flight) }",
        "[1].forEach { _ in holder.saved = .some(flight) }",
    ] {
        reject(&src.replace("BODY", &format!("{body}\npar let n = accept(move flight)\nprint(alias.saved?.remaining ?? 0)\n print(n)")), "E0410");
    }
    reject(
        &src.replace(
            "BODY",
            "once { if flag { print(accept(move flight))\n return } }\n print(old.remaining)",
        ),
        "E0410",
    );
}

#[test]
fn receiver_and_trait_witnesses_cannot_hide_saved_aliases() {
    let src = format!(
        r#"{PRIVATE}
class Store {{ var saved: Flight? = nil }}
trait Save {{ func save(_ flight: Flight) }}
impl Save for Store {{ func save(_ flight: Flight) {{ self.saved = .some(flight) }} }}
trait Attach {{ func attach(_ store: Store) }}
impl Attach for Flight {{ func attach(_ store: Store) {{ store.saved = .some(self) }} }}
func save<S: Save>(_ store: S, _ flight: Flight) {{ store.save(flight) }}
func attach<A: Attach>(_ flight: A, _ store: Store) {{ flight.attach(store) }}
func launch() {{
    let store = Store()
    let flight = Flight(remaining: 1)
    KEEP
    par let child = accept(move flight)
    print(store.saved?.remaining ?? 0)
    print(child)
}}
"#
    );
    for keep in [
        "store.save(flight)",
        "flight.attach(store)",
        "save(store, flight)",
        "attach(flight, store)",
    ] {
        reject(&src.replace("KEEP", keep), "E0412");
        reject(
            &src.replace("KEEP", keep)
                .replace("var saved:", "weak var saved:"),
            "E0412",
        );
    }
    accept(&src.replace("KEEP", "print(accept(flight))"));
}

#[test]
fn initialized_fields_do_not_publish_an_actor_before_the_constructor_finishes() {
    let actor = r#"
actor Desk { var seats: Int }
impl Desk {
    init() {
        self.seats = 1
        WORK
        self.seats = self.seats + 1
    }
    func reserve() -> Int {
        self.seats -= 1
        return self.seats
    }
}
func main() {
    let desk = Desk()
    print(desk.reserve())
}
"#;
    accept(&actor.replace("WORK", "let previous = self.seats"));
    for work in [
        "par let child = self.reserve()",
        "let alias = self\n        par let child = alias.reserve()",
        "withScope { scope in scope.spawn { _ = self.reserve() } }",
        "let callback = { self.reserve() }",
    ] {
        reject(&actor.replace("WORK", work), "E0326");
    }
}

#[test]
fn actor_calls_through_a_stable_name_keep_the_current_turn() {
    let prefix = r#"
class Ledger { var n: Int }
actor Counter { let ledger: Ledger }
impl Counter {
    func read(_ value: Ledger) -> Int { value.n }
"#;
    accept(&format!(
        "{prefix}func snapshot() -> Int {{ let owner = self\n let again = owner\n return again.read(self.ledger) }}\n}}"
    ));
    for body in [
        "var owner = self\n owner = other",
        "let owner = if pick { self } else { other }",
    ] {
        reject(
            &format!(
                "{prefix}func snapshot(_ other: Counter, _ pick: Bool) -> Int {{ {body}\n return owner.read(self.ledger) }}\n}}"
            ),
            "E0421",
        );
    }
}

const ELEMENTS: &str = r#"
class Cell { var n: Int }
class Holder { var saved: Cell? = nil }
impl Holder {
    func save(_ v: Cell) { self.saved = .some(v) }
    func read() -> Int { self.saved?.n ?? -1 }
}
func inspect(_ value: Cell) { print(value.n) }
func apply<T>(_ a: [T], _ body: (T) -> Void) { a.forEach(body) }
func bump(_ c: Cell) -> Int { c.n += 1
    return c.n }
func run() {
    let x = Cell(n: 1)
    let h = Holder()
"#;
const AFTER_HANDOFF: &str = r#"
    par let n = bump(move x)
    print(n)
    print(h.read())
}
"#;

#[test]
fn references_saved_by_collection_callbacks_follow_the_element() {
    for body in [
        "[x].forEach { v in h.saved = .some(v) }",
        "let _ = [x].map { v in h.saved = .some(v)\n return 1 }",
        "let _ = [x].filter { v in h.saved = .some(v)\n return true }",
        "let _ = [1].reduce(x) { acc, _ in h.saved = .some(acc)\n return acc }",
        "let a: Cell? = .some(x)\n let _ = a.map { v in h.saved = .some(v)\n return 1 }",
        "let r: Result<Cell, String> = .ok(x)\n let _ = r.map { v in h.saved = .some(v)\n return 1 }",
        "let d: [String: Cell] = [\"v\": x]\n let _ = d.mapValues { v in h.saved = .some(v)\n return 1 }",
        "var output = Cell(n: 0)\n [x].forEach { v in output = v }\n h.saved = .some(output)",
        "let it = [x].iter()\n h.saved = it.next()",
        "[x].withCursor { it in h.saved = it.next() }",
        "let first = [x].withCursor { it in it.next() }\n h.saved = first",
        "let captured = [1].withCursor { _ in x }\n h.saved = .some(captured)",
    ] {
        reject(&format!("{ELEMENTS}{body}{AFTER_HANDOFF}"), "E0410");
    }
}

#[test]
fn named_callbacks_pass_element_retention_to_callers() {
    for body in [
        "[x].forEach(h.save)",
        "let update: (Cell) -> Void = { v in h.saved = .some(v) }\n [x].forEach(update)",
        "apply([x]) { v in h.saved = .some(v) }",
    ] {
        reject(&format!("{ELEMENTS}{body}{AFTER_HANDOFF}"), "E0412");
    }
    for body in [
        "[x].forEach { v in print(v.n) }",
        "let _ = [x].map { v in v.n }",
        "let _ = [x].withCursor { it in it.next()?.n }",
        "let _ = [1].map { i in i+1 }",
        "[x].forEach(inspect)",
    ] {
        let src = format!("{ELEMENTS}{body}{AFTER_HANDOFF}");
        accept(&src);
    }
}

/// `withLock` stores the new value while it holds the lock. A task that could
/// give the lock up inside the body would let others read half an update.
#[test]
fn a_program_cannot_unlock_a_mutex_itself() {
    let source = r"
class Box { let m: Mutex<[Int]> = Mutex([1]) }
class Early { let home: Box }
impl Drop for Early { func drop() { self.home.m.unlock() } }
";
    reject(source, "E0358");
    accept(&source.replace("self.home.m.unlock()", ""));
}
