//! Raw synchronization storage owns one runtime object. These checks operate
//! on actual Finch source, including overload resolution and alias expansion.

use finch_sema::{SemaOutput, check_source};

fn accept(src: &str) -> SemaOutput {
    let out = check_source("storage.finch", src);
    assert!(out.is_ok(), "{src}\n{:#?}", out.diagnostics.diagnostics());
    out
}

fn reject(src: &str, code: &str) {
    let out = check_source("storage.finch", src);
    let diagnostics = out.diagnostics.diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code.map(|c| c.as_str()) == Some(code) && !d.labels.is_empty()),
        "expected {code} with a source location\n{src}\n{diagnostics:#?}"
    );
}

const START: &str = r#"
class Totals { let count: Atomic<Int> }
func read(_ count: Atomic<Int>) -> Int { count.read() }
func bump(_ count: Atomic<Int>) -> Int { count.add(1) }
func keep(_ count: Atomic<Int>) -> Totals { Totals(count: move count) }
"#;

#[test]
fn a_child_borrows_until_the_scope_that_started_it_drains() {
    let source = |body: &str| {
        format!(
            r#"{START}
func test(_ choose: Bool) -> Totals {{
    let c = Atomic(0)
    withScope {{ outer in
        withScope {{ inner in
            {body}
        }}
        return keep(move c)
    }}
}}
"#
        )
    };
    accept(&source("inner.spawn { _ = bump(c) }"));
    for body in [
        "outer.spawn { _ = bump(c) }",
        "let alias = outer\nalias.spawn { _ = bump(c) }",
        "if choose { outer.spawn { _ = bump(c) } }",
        "let pick = if choose { inner } else { outer }\npick.spawn { _ = bump(c) }",
        "outer.spawn { _ = bump(c) }\nreturn",
        "outer.spawn { _ = bump(c) }\ninner.spawn { _ = bump(c) }",
    ] {
        reject(&source(body), "E0412");
    }
}

#[test]
fn forwarded_children_borrow_until_their_own_supervisor_drains() {
    let program = |body: &str| {
        format!(
            r#"{START}
func forward(_ group: Scope, _ value: Atomic<Int>) {{
    schedule(value, on: group)
}}
func schedule(_ value: Atomic<Int>, on group: Scope) {{
    group.spawn {{ _ = value.add(1) }}
}}
func before(_ g: Scope, _ n: Atomic<Int>) {{ run(g) {{ _ = n.add(1) }} }}
func run(_ group: Scope, _ work: () -> Void) {{ group.spawn(work) }}
func after(_ g: Scope, _ n: Atomic<Int>) {{ run(g) {{ _ = n.add(1) }} }}
func test() -> Totals {{
    let c = Atomic(0)
    withScope {{ outer in
        withScope {{ inner in
            {body}
        }}
        return keep(move c)
    }}
}}
"#
        )
    };
    for call in [
        "schedule(c, on: GROUP)",
        "forward(GROUP, c)",
        "before(GROUP, c)",
        "after(GROUP, c)",
        "run(GROUP) { _ = c.add(1) }",
    ] {
        reject(&program(&call.replace("GROUP", "outer")), "E0412");
        accept(&program(&call.replace("GROUP", "inner")));
    }
}

#[test]
fn starting_a_child_does_not_permit_keeping_its_callback_after_the_join() {
    let source = r#"
class Box { var saved: () -> Void }
func submit(_ work: () -> Void, to group: Scope, box: Box) {
    group.spawn(work)
    box.saved = work
}
func main() {
    let box = Box(saved: {})
    let c = Atomic(0)
    withScope { scope in submit({ _ = c.add(1) }, to: scope, box: box) }
    box.saved()
}
"#;
    reject(source, "E0443");
    reject(
        r#"
func submit(_ work: () -> Void, to group: Scope) -> () -> Void {
    group.spawn(work)
    return work
}
func main() {
    let c = Atomic(0)
    let action = withScope { group in submit({ _ = c.add(1) }, to: group) }
    action()
}
"#,
        "E0443",
    );
}

#[test]
fn scope_parameter_and_borrowed_argument_survive_an_export()
-> Result<(), finch_sema::meta::MetaError> {
    use finch_sema::meta::{MetaError, ModuleSummary};
    use finch_sema::{PackageInput, SemaConfig, check_package};
    let module = accept(
        r#"
pub func submit(_ a: Scope, _ b: Scope, _ x: Atomic<Int>, _ y: Atomic<Int>) {
    b.spawn { _ = x.add(1) }
    a.spawn { _ = y.add(1) }
}
"#,
    );
    let target = SemaConfig::default().target;
    let exported = module
        .emit_module_summary(module.package.root_module, target)
        .ok_or_else(|| MetaError::Serialization("missing public summary".into()))?;
    let summary = ModuleSummary::from_json(&exported.to_json()?)?;
    summary.verify_compatibility(target)?;
    let mut external = summary.to_external_module_summary();
    external.module_name = "batch".into();
    let client = |moving: &str| {
        let source = format!(
            r#"import batch
{START}
func test() -> Totals {{
    let x = Atomic(0)
    let y = Atomic(0)
    withScope {{ outer in
        withScope {{ inner in batch.submit(outer, inner, x, y) }}
        return keep(move {moving})
    }}
}}
"#
        );
        let mut input = PackageInput::single_file("client.finch", &source);
        input.external_modules.push(external.clone());
        check_package(&input, SemaConfig::default())
    };
    let released = client("x");
    assert!(
        released.is_ok(),
        "{:#?}",
        released.diagnostics.diagnostics()
    );
    let pending = client("y");
    let errors = pending.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].code.map(|c| c.as_str()), Some("E0412"));
    assert!(
        errors[0]
            .labels
            .iter()
            .any(|l| l.message.as_deref().is_some_and(|m| m.contains("outer")))
    );
    Ok(())
}

#[test]
fn a_child_can_borrow_the_receiver_but_joining_does_not_clear_a_stored_alias() {
    let method = |group: &str| {
        format!(
            r#"{START}
impl Totals {{
    func start(_ group: Scope) {{ group.spawn {{ _ = self.count.add(1) }} }}
}}
func consume(_ t: Totals) -> Int {{ t.count.read() }}
func test() {{
    let t = Totals(count: Atomic(0))
    withScope {{ outer in
        withScope {{ inner in t.start({group}) }}
        print(consume(move t))
    }}
}}
"#
        )
    };
    accept(&method("inner"));
    reject(&method("outer"), "E0412");
    let bound = |group| method(group).replace("t.start(", "let start = t.start\nstart(");
    accept(&bound("inner"));
    reject(&bound("outer"), "E0412");
    reject(
        &format!(
            r#"{START}
class Box {{ var saved: Totals? = nil }}
func start(_ scope: Scope, _ t: Totals, _ box: Box) {{
    scope.spawn {{ _ = t.count.add(1) }}
    box.saved = .some(t)
}}
func consume(_ t: Totals) -> Int {{ t.count.read() }}
func test() {{
    let t = Totals(count: Atomic(0))
    let box = Box()
    withScope {{ inner in start(inner, t, box) }}
    print(consume(move t))
}}
"#
        ),
        "E0412",
    );
}

#[test]
fn reject_stored_handles_after_alias_resolution_and_generic_substitution() {
    for decl in [
        "struct Desk { let m: Lock }",
        "class Desk { var m: Lock }",
        "actor Desk { var m: Atomic<Int> }",
        "enum Payload { case seats(Lock) }",
        "class Desk { let m: Lock? }",
        "typealias Locks = [Lock]",
        "struct Desk { let m: [String: [Lock]] }",
        "struct Desk { let m: (Lock, Int) }",
        "func make() -> Result<Lock, Int> { .ok(Mutex(1)) }",
        "class Box<T> { let item: T }\nfunc f(_ x: Box<Lock>) {}",
        "class Box<T> { let item: T }\nfunc f() { let box = Box(item: Mutex(1)) }",
        "func f() { let pair = (Mutex(1), 2) }",
        "func f() { let counters = [Atomic(0)] }",
        "func f() { let pair = Mutex(Atomic(0)) }",
    ] {
        reject(&format!("typealias Lock = Mutex<Int>\n{decl}"), "E0440");
    }
    accept(
        r#"
typealias Lock = Mutex<Int>
class Counter { let value: Lock }
struct Desk { let owner: Counter }
func borrow<T: Send>(_ x: Mutex<T>) -> T { x.read() }
func f() {
    let d = Desk(owner: Counter(value: Mutex(1)))
    let copy = d.copy()
    let owners = [d.owner, copy.owner]
    print(borrow(owners[0].value))
}
"#,
    );
}

#[test]
fn generic_send_bounds_do_not_grant_copyability() {
    for decl in ["<T>", "<T: Send>"] {
        reject(
            &format!(
                "func duplicate{decl}(_ x: T) -> (T, T) {{ (x, x) }}\nfunc f() {{ let p = duplicate(Atomic(0)) }}"
            ),
            "E0441",
        );
    }
}

#[test]
fn locals_and_fields_never_duplicate_storage() {
    for body in [
        "let y = count",
        "let y = holder.count",
        "var y = Atomic(0)\n y = count",
        "var y = count",
        "let y = if flag { count } else { Atomic(0) }",
        "let y = if flag { Totals(count: Atomic(0)).count } else { count }",
    ] {
        reject(
            &format!(
                "{START}func run(_ flag: Bool, _ holder: Totals) {{ let count = Atomic(0)\n{body} }}"
            ),
            "E0442",
        );
    }
    for decl in [
        "func take(_ count: Atomic<Int>) -> Atomic<Int> { count }",
        "func take(_ totals: Totals) -> Atomic<Int> { return totals.count }",
        "func take() -> Atomic<Int> { Totals(count: Atomic(0)).count }",
        "let global = Atomic(0)\nfunc take() -> Atomic<Int> { global }",
        "class C { let counter: Atomic<Int>\n var exposed: Atomic<Int> { self.counter } }",
    ] {
        reject(&format!("{START}{decl}"), "E0442");
    }
    accept(&format!(
        "{START}func make() -> Atomic<Int> {{ let c = Atomic(1)\n return c }}\nfunc f() {{ var count = make()\n print(read(count))\n count = Atomic(2)\n print(read(count)) }}"
    ));
}

#[test]
fn actor_reply_and_borrowed_function_type_cannot_hide_a_transfer() {
    reject(
        "actor Desk {}\nimpl Desk { func make() -> Atomic<Int> { Atomic(0) } }",
        "E0440",
    );
    reject(
        &format!("{START}func f() {{ let cb: (Atomic<Int>) -> Totals = keep }}"),
        "E0417",
    );
    reject(
        &format!("{START}func f(_ c: Atomic<Int>) {{ let t = keep(c) }}"),
        "E0421",
    );
    let result = accept(&format!(
        "{START}func f() {{ let x = Atomic(0)\n let t = keep(move x)\n print(read(t.count)) }}"
    ));
    let keep = result.package.modules[&result.package.root_module]
        .functions
        .iter()
        .find(|f| f.name == "keep");
    assert!(keep.is_some_and(|f| f.params[0].is_sending && f.params[0].move_origin.is_some()));
}

#[test]
fn generated_and_explicit_construction_need_owned_inputs() {
    for method in [
        "",
        "impl Holder { init(value: Atomic<Int>) { self.value = value } }",
    ] {
        let prefix = format!(
            "class Holder {{ let value: Atomic<Int> }}\n{method}\nfunc f() {{ let c = Atomic(1)"
        );
        accept(&format!(
            "{prefix}\n let h = Holder(value: move c)\n print(h.value.read()) }}"
        ));
        accept(&format!(
            "{prefix}\n let h = Holder(value: Atomic(2))\n print(h.value.read()) }}"
        ));
        reject(&format!("{prefix}\n let h = Holder(value: c) }}"), "E0421");
        reject(
            &format!("{prefix}\n let h = Holder(value: move c)\n print(c.read()) }}"),
            "E0410",
        );
    }
    reject(
        &format!("{START}func f(_ holder: Totals) {{ let copy = Totals(count: holder.count) }}"),
        "E0421",
    );
    reject(
        &format!("{START}func f() {{ let c = Atomic(0)\n print(read(move c))\n print(c.read()) }}"),
        "E0410",
    );
}

#[test]
fn child_loans_last_until_all_joins_or_implicit_drain() {
    let prefix = format!(
        "{START}func f() {{ var c = Atomic(0)\n par let a = bump(c)\n par let b = read(c)\n"
    );
    for body in [
        "let h = keep(move c)",
        "print(a)\n let h = keep(move c)",
        "print(b)\n c = Atomic(4)",
    ] {
        reject(&format!("{prefix}{body}\n}}"), "E0412");
    }
    accept(&format!(
        "{prefix}print(a)\nprint(b)\nlet h = keep(move c)\nprint(h.count.read()) }}"
    ));
    reject(
        &format!(
            "{START}func f() {{ let t = Totals(count: Atomic(0))\n par let child = bump(t.count)\n print(take(move t)) }}\nfunc take(_ t: Totals) -> Int {{ t.count.read() }}"
        ),
        "E0412",
    );
    accept(&format!(
        "{START}func f() {{ let c = Atomic(0)\n if true {{ par let child = bump(c) }}\n let h = keep(move c) }}"
    ));
}

#[test]
fn stored_and_queued_callbacks_cannot_keep_borrowed_storage() {
    for body in [
        "let later = { c.read() }",
        "let service = Service<Int>()\n let _ = service.call { _ in c.read() }",
        "let _ = stored({ c.read() })",
    ] {
        reject(
            &format!(
                "{START}func stored(_ cb: () -> Int) -> () -> Int {{ cb }}\nfunc f() {{ let c = Atomic(0)\n {body} }}"
            ),
            "E0443",
        );
    }
    accept(&format!(
        "{START}func f() {{ let c = Atomic(0)\n scoped {{ print(c.read()) }} onExit: {{ _ = c.add(1) }}\n withScope {{ scope in scope.spawn {{ _ = bump(c) }} }}\n let t = keep(move c) }}"
    ));
    reject(
        &format!(
            "{START}func f() {{ let c = Atomic(0)\n withScope {{ scope in scope.spawn {{ _ = bump(c) }}\n let t = keep(move c) }} }}"
        ),
        "E0412",
    );
    accept(&format!(
        "{START}func f(_ t: Totals) -> () -> Int {{ {{ t.count.read() }} }}"
    ));
}

#[test]
fn actor_external_request_owns_storage_while_self_can_borrow() {
    let actor = r#"
actor Counter { let own: Atomic<Int> }
impl Counter {
    func count(_ c: Atomic<Int>) -> Int { c.read() }
    func read() -> Int { self.count(self.own) }
}
"#;
    accept(&format!(
        "{actor}func f(_ counter: Counter) {{ let c = Atomic(0)\n print(counter.count(move c)) }}"
    ));
    reject(
        &format!(
            "{actor}func f(_ counter: Counter) {{ let c = Atomic(0)\n print(counter.count(c)) }}"
        ),
        "E0421",
    );
}

#[test]
fn field_defaults_own_distinct_storage() {
    reject(
        "let global = Atomic(0)\nclass Shared { let counter: Atomic<Int> = global }",
        "E0442",
    );
    accept("class Shared { let counter: Atomic<Int> = Atomic(0) }");
}

#[test]
fn runtime_handle_annotations_and_constructors_agree_on_the_payload() {
    for src in [
        "func f(_ x: Atomic<String>) { print(x.read()) }",
        "func f() { let x = Atomic<String>(4) }",
        "typealias Wrong = Atomic<Bool>",
    ] {
        reject(src, "E0371");
    }
    for src in [
        "func f(_ x: Atomic) { print(x.read()) }",
        "func f() { let x = Atomic<Int, Int>(4) }",
        "func f() { let x = Mutex<Int, String>(4) }",
        "func f() { let x = Semaphore<Int>(4) }",
        "func f() { let x = Service() }",
        "func f() { let x = Service<Int, String>() }",
    ] {
        reject(src, "E0367");
    }
    accept(
        r#"
typealias Count = Int
func f() {
    let a: Atomic<Count> = Atomic(4)
    let b = Atomic<Int>(5)
    let c: Mutex<Int?> = Mutex(nil)
    let d: Service<String> = Service()
    print(a.read() + b.read())
}
"#,
    );
}

/// The default was checked without the bounds of its class.
#[test]
fn the_default_of_a_class_field_relies_on_the_bounds_of_the_class() {
    accept("class Notes<T: Send> { let all: Mutex<[T]> = Mutex([]) }");
    reject(
        "class Notes<T> { let all: Mutex<[T]> = Mutex([]) }",
        "E0370",
    );
}
