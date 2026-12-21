//! A hidden receiver can invoke a stored callback just as an explicit input can.
use finch_sema::meta::{MetaError, ModuleSummary};
use finch_sema::{PackageInput, SemaConfig, check_package, check_source};

const SLOT: &str = r#"
pub class Slot {
    pub var body: () -> Int
    var value: Int { self.body() }
}
impl Slot {
    pub func run() -> Int { self.body() }
    pub func twice() -> Int { self.run() + self.run() }
    pub func choose(_ flag: Bool) -> Int {
        if flag { return self.run() }
        return self.body()
    }
    pub func peek() -> Int { 0 }
    pub func save(in other: Slot) { other.body = self.body }
}
pub func make() -> Slot { Slot(body: { 0 }) }
pub func wrap(_ body: () -> Int) -> Slot { Slot(body: body) }
pub func invoke(_ slot: Slot) -> Int { slot.run() }
pub func repeatCall(_ slot: Slot) -> Int { invoke(slot) + slot.run() }
"#;

const LOCAL_SLOT: &str = "let slot = make()\n    slot.body = action";

fn client(construct: &str, use_site: &str) -> String {
    format!(
        r#"
class Item {{ var value: Int }}
func consume(_ item: Item) -> Int {{ item.value }}
func main() {{
    let item = Item(value: 42)
    let action = {{ consume(move item) }}
    {construct}
    {use_site}
}}
"#
    )
}

#[test]
fn methods_count_calls_through_fields_and_aliases() {
    for body in [
        "print(slot.peek() + slot.peek() + slot.choose(false))",
        "let bound = slot.run\n    print(bound())",
        "print(invoke(slot))",
        "print(slot.value)",
        // Both owners are local. The store preserves the callback identity,
        // so a call through either owner can spend the same allowance.
        "let other = make()\n    slot.save(in: other)\n    print(other.run())",
        "let other = make()\n    slot.save(in: other)\n    print(slot.run())",
    ] {
        let source = format!("{SLOT}{}", client(LOCAL_SLOT, body));
        let output = check_source("slot.finch", source);
        assert!(
            output.is_ok(),
            "{body}\n{:#?}",
            output.diagnostics.diagnostics()
        );
    }
    for (body, site) in [
        ("print(slot.run() + slot.run())", "slot.run()"),
        ("print(slot.choose(true) + action())", "action()"),
        ("print(slot.twice())", "slot.twice()"),
        ("let bound = slot.twice\n    print(bound())", "slot.twice"),
        ("print(slot.value + slot.value)", "slot.value"),
        (
            "let call = invoke\n    print(call(slot) + call(slot))",
            "slot",
        ),
        ("print(repeatCall(slot))", "slot"),
        (
            "let other = make()\n    slot.save(in: other)\n    print(slot.run() + other.run())",
            "other.run()",
        ),
        (
            "let other = make()\n    slot.save(in: other)\n    print(other.run() + slot.run())",
            "slot.run()",
        ),
        (
            "let other = make()\n    slot.save(in: other)\n    print(other.twice())",
            "other.twice()",
        ),
        ("for _ in 0..<2 { print(slot.run()) }", "slot.run()"),
    ] {
        let source = format!("{SLOT}{}", client(LOCAL_SLOT, body));
        let output = check_source("slot.finch", &source);
        let errors = output.diagnostics.diagnostics();
        assert!(
            errors.iter().any(|error| {
                error.code.is_some_and(|code| code.as_str() == "E0424")
                    && error.primary_span().and_then(|s| source.get(s.range())) == Some(site)
                    && !error.suggestions.is_empty()
            }),
            "{body}\n{errors:#?}"
        );
    }
}

#[test]
fn imported_summaries_preserve_receiver_and_input_call_counts() -> Result<(), MetaError> {
    let source = check_source("slot.finch", SLOT);
    assert!(source.is_ok(), "{:#?}", source.diagnostics.diagnostics());
    let target = SemaConfig::default().target;
    let metadata = source
        .emit_module_summary(source.package.root_module, target)
        .ok_or_else(|| MetaError::Serialization("missing receiver module".into()))?;
    let imported = ModuleSummary::from_json(&metadata.to_json()?)?;
    imported.verify_compatibility(target)?;
    let mut external = imported.to_external_module_summary();
    external.module_name = "callbacks".into();
    for (body, accepted) in [
        ("print(slot.peek() + slot.choose(true))", true),
        ("print(callbacks.invoke(slot))", true),
        ("print(slot.run() + callbacks.invoke(slot))", false),
        ("print(slot.twice())", false),
        ("print(callbacks.repeatCall(slot))", false),
    ] {
        let src = format!(
            "import callbacks\n{}",
            client("let slot = callbacks.wrap(action)", body)
        );
        let mut input = PackageInput::single_file("client.finch", src);
        input.external_modules.push(external.clone());
        let output = check_package(&input, SemaConfig::default());
        let errors = output.diagnostics.diagnostics();
        assert_eq!(output.is_ok(), accepted, "{body}\n{errors:#?}");
        if !accepted {
            assert!(
                errors
                    .iter()
                    .any(|error| error.code.is_some_and(|code| code.as_str() == "E0424")),
                "{body}\n{errors:#?}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_late_write_does_not_hide_multiple_calls_inside_a_stored_wrapper() {
    for (wrapper, target, accepted) in [
        ("slot.run", "slot.body", true),
        ("{ slot.choose(true) }", "slot.body", true),
        ("{ current() }", "current", true),
        ("slot.twice", "slot.body", false),
        ("{ slot.run() + slot.run() }", "slot.body", false),
        ("{ slot.twice() }", "slot.body", false),
        (
            "{ let alias = current\n        return alias() + alias() }",
            "current",
            false,
        ),
    ] {
        let prepare = format!(
            "let slot = make()\n    var current: () -> Int = {{ 0 }}\n    let call = {wrapper}\n    {target} = action"
        );
        let source = format!("{SLOT}{}", client(&prepare, "print(call())"));
        let output = check_source("late.finch", &source);
        let errors = output.diagnostics.diagnostics();
        assert_eq!(output.is_ok(), accepted, "{wrapper}\n{errors:#?}");
        if !accepted {
            assert!(
                errors.iter().any(|error| {
                    error.code.is_some_and(|code| code.as_str() == "E0424")
                        && error.primary_span().and_then(|s| source.get(s.range()))
                            == Some("call()")
                        && !error.suggestions.is_empty()
                }),
                "{wrapper}\n{errors:#?}"
            );
        }
    }
}

#[test]
fn binding_a_method_that_never_invokes_the_callback_does_not_consume_it() {
    for setup in [
        "let slot = make()\n    let peek = slot.peek\n    slot.body = action",
        "let slot = make()\n    slot.body = action\n    let peek = slot.peek",
    ] {
        let source = format!(
            "{SLOT}{}",
            client(setup, "print(peek() + peek() + slot.run())")
        );
        let output = check_source("peek.finch", source);
        assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
    }
}
