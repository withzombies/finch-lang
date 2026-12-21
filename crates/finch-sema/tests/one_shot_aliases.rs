//! Storing or forwarding a named consuming closure preserves its single use.
use finch_sema::check_source;

const PRELUDE: &str = r#"
class Item { var value: Int }
class Slot { var body: () -> Int }
func read(_ item: Item) -> Int { item.value }
func once(_ action: () -> Int) -> Int { action() }
func twice(_ action: () -> Int) -> Int { action() + action() }
func pass(_ action: () -> Int) -> () -> Int { action }
func store(_ slot: Slot, _ action: () -> Int) { slot.body = action }
func install(_ slot: Slot, _ action: () -> Int) -> () -> Int {
    slot.body = action
    return action
}
func exercise(_ flag: Bool) -> Int {
    let item = Item(value: 42)
    let action = { read(move item) }
"#;

fn exercise(body: &str) -> String {
    format!("{PRELUDE}    {body}\n}}\nfunc main() {{ print(exercise(true)) }}\n")
}

#[test]
fn projected_callbacks_are_usable_once() {
    for body in [
        "let call = once\n    let stored = [action]\n    return call(stored[0])",
        "let stored = (action, action)\n    return pass(stored.0)()",
        "let slot = Slot(body: { 0 })\n    slot.body = action\n    return slot.body()",
        "let wrapper = { action() }\n    return once(wrapper)",
        "let stored = [action]\n    if flag { return stored[0]() }\n    return stored[0]()",
        "let forwarded = pass(pass(action))\n    return forwarded()",
    ] {
        let out = check_source("stored.finch", exercise(body));
        assert!(out.is_ok(), "{body}\n{:#?}", out.diagnostics.diagnostics());
    }
}

#[test]
fn a_second_use_names_both_calls_even_when_the_storage_paths_differ() {
    for (body, first, second) in [
        (
            "let stored = [action]\n    return stored[0]() + action()",
            "stored[0]()",
            "action()",
        ),
        (
            "let pair = (action, action)\n    return pair.0() + pair.1()",
            "pair.0()",
            "pair.1()",
        ),
        (
            "let slot = Slot(body: { 0 })\n    let other = slot\n    slot.body = action\n    return other.body() + slot.body()",
            "other.body()",
            "slot.body()",
        ),
        (
            "var callbacks: [() -> Int] = [{ 0 }]\n    callbacks[0] = action\n    return action() + callbacks[0]()",
            "action()",
            "callbacks[0]()",
        ),
        (
            "let wrapped = pass(action)\n    return wrapped() + wrapped()",
            "wrapped()",
            "wrapped()",
        ),
        (
            "let wrapper = { action() }\n    return wrapper() + wrapper()",
            "wrapper()",
            "wrapper()",
        ),
        (
            "let selected = match flag { case true => action case false => action }\n    return selected() + action()",
            "selected()",
            "action()",
        ),
        (
            "let second = Item(value: 12)\n    var selected = action\n    if flag { selected = { read(move second) } }\n    return selected() + action()",
            "selected()",
            "action()",
        ),
    ] {
        let src = exercise(body);
        let out = check_source("stored.finch", &src);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors.iter().any(|error| {
                error.code.is_some_and(|code| code.as_str() == "E0424")
                    && error.primary_span().and_then(|s| src.get(s.range())) == Some(second)
                    && error.labels.iter().any(|label| {
                        src.get(label.span.range()) == Some(first)
                            && Some(label.span) != error.primary_span()
                    })
                    && !error.suggestions.is_empty()
            }),
            "{body}\n{errors:#?}"
        );
    }
}

#[test]
fn loops_and_untracked_owners_report_the_use_site() {
    for (body, site) in [
        (
            "let values = [action]\n    for _ in 0..<2 { _ = values[0]() }\n    return 0",
            "values[0]()",
        ),
        (
            "let call = twice\n    let values = [action]\n    return call(values[0])",
            "values[0]",
        ),
        (
            "let slot = Slot(body: { 0 })\n    store(slot, action)\n    return slot.body()",
            "action",
        ),
        (
            "let slot = Slot(body: { 0 })\n    let same = install(slot, action)\n    return same() + slot.body()",
            "action",
        ),
    ] {
        let src = exercise(body);
        let out = check_source("stored.finch", &src);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors.iter().any(|error| {
                error.code.is_some_and(|code| code.as_str() == "E0424")
                    && error.primary_span().and_then(|s| src.get(s.range())) == Some(site)
                    && !error.suggestions.is_empty()
            }),
            "{body}\n{errors:#?}"
        );
    }
}

#[test]
fn a_new_literal_at_the_same_site_does_not_rearm_a_stored_callback() {
    let source = r#"
func length(_ s: String) -> Int { s.count }
func main() {
    var saved: [() -> Int] = [{ 0 }]
    for i in 0..<2 {
        let text = f"saved {i}"
        let read = { length(move text) }
        if i == 0 { saved[0] = read }
        print(saved[0]())
    }
}
"#;
    let out = check_source("retained.finch", source);
    let errors = out.diagnostics.diagnostics();
    assert!(
        errors.iter().any(|error| {
            error.code.is_some_and(|code| code.as_str() == "E0424")
                && error.primary_span().and_then(|s| source.get(s.range())) == Some("saved[0]()")
        }),
        "{errors:#?}"
    );
}

#[test]
fn a_new_callback_cannot_escape_a_factory_as_an_ordinary_function() {
    for result in ["return action", "action"] {
        let source = format!(
            r#"
class Item {{ var value: Int }}
func read(_ item: Item) -> Int {{ item.value }}
func main() {{
    let make = {{
        let item = Item(value: 42)
        let action = {{ read(move item) }}
        {result}
    }}
    let callback = make()
    print(callback() + callback())
}}
"#
        );
        let out = check_source("factory.finch", &source);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors.iter().any(|error| {
                error.code.is_some_and(|code| code.as_str() == "E0424")
                    && error.primary_span().and_then(|s| source.get(s.range())) == Some("action")
            }),
            "{errors:#?}"
        );
    }
}

#[test]
fn fixed_storage_preserves_independent_callback_identities() {
    for use_site in [
        "let both = (action, other)\n    return both.0() + both.1()",
        "let values = [action, other]\n    let alias = values\n    return alias[1]() + values[0]()",
        "let slot = Slot(body: { 0 })\n    slot.body = action\n    let first = slot.body()\n    slot.body = other\n    return first + slot.body()",
    ] {
        let source = exercise(&format!(
            "let next = Item(value: 27)\n    let other = {{ read(move next) }}\n    {use_site}"
        ));
        let out = check_source("fixed.finch", source);
        assert!(
            out.is_ok(),
            "{use_site}\n{:#?}",
            out.diagnostics.diagnostics()
        );
    }
}

#[test]
fn selecting_a_slot_or_replacing_it_must_not_forget_a_previous_use() {
    for (use_site, second) in [
        (
            "let both = [action, other]\n    let index = if flag { 0 } else { 1 }\n    return both[index]() + both[1]()",
            "both[1]()",
        ),
        (
            "let slot = Slot(body: { 0 })\n    slot.body = action\n    let old = slot.body\n    let first = old()\n    slot.body = other\n    return first + old()",
            "old()",
        ),
        (
            "let slot = Pair(a: { 0 }, b: { 0 })\n    slot.a = action\n    let first = slot.a()\n    slot.b = other\n    return first + slot.a()",
            "slot.a()",
        ),
    ] {
        let source = format!(
            "class Pair {{ var a: () -> Int\n    var b: () -> Int }}\n{}",
            exercise(&format!(
                "let next = Item(value: 27)\n    let other = {{ read(move next) }}\n    {use_site}"
            ))
        );
        let out = check_source("replaced.finch", &source);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors.iter().any(|error| {
                error.code.is_some_and(|code| code.as_str() == "E0424")
                    && error.primary_span().and_then(|s| source.get(s.range())) == Some(second)
            }),
            "{use_site}\n{errors:#?}"
        );
    }
}
