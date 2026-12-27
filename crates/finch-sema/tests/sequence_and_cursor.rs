//! The standard iteration hierarchy is keyed by prelude declaration IDs.

use finch_diagnostics::render_plain;
use finch_sema::assoc::WhereEnv;
use finch_sema::module_loader::load_package;
use finch_sema::traits::{item_projection, iter_projection};
use finch_sema::{
    DiagnosticBag, IntKind, PackageAnalysis, PackageInput, SemaConfig, SemaOutput, Ty, WellKnown,
    analyze_loaded_package, check_source, target_env_for,
};

fn check(src: &str, expect: Option<&str>) -> SemaOutput {
    let out = check_source("traversal.finch", src);
    let rendered: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect();
    assert!(
        match expect {
            Some(reason) => !out.is_ok() && rendered.contains(reason),
            None => out.is_ok(),
        },
        "expected {expect:?}\n{src}\n{rendered}"
    );
    out
}

const COUNTDOWN: &str = r#"
class Countdown { var left: Int }
impl Cursor for Countdown {
    func next() -> Int? {
        if self.left <= 0 { return nil }
        self.left -= 1
        return .some(self.left + 1)
    }
}
struct Numbers { let start: Int }
impl Sequence for Numbers {
    func iter() -> Countdown { Countdown(left: self.start) }
}
"#;

#[test]
fn generic_cursor_sequence_and_iterable_bounds() {
    check(
        &format!(
            r#"{COUNTDOWN}
func first<S: Iterable>(_ source: S) -> S.Item? {{
    for item in source {{ return .some(item) }}
    return nil
}}
func take<S: Sequence>(_ items: S, count: Int) -> [S.Item] {{
    let it = items.iter()
    var result: [S.Item] = []
    while result.count < count {{
        guard let item = it.next() else {{ break }}
        result = result.appending(item)
    }}
    return result
}}
func next<C: Cursor>(_ source: C) -> C.Item? {{
    let same: C = source.iter()
    return same.next()
}}
func generic<S: Iterable>(_ source: S) -> S.Iter.Item? {{
    withScope {{ scope in
        let it = source.cursor(in: scope)
        return it.next()
    }}
}}
func read<S: Sequence>(_ source: S) -> S.Item? {{
    source.withCursor {{ it in first(it) }}
}}
func main() {{
    let items = [10, 20, 30, 40]
    let it = items.iter()
    let alias = it.iter()
    print(next(it).unwrapOr(0))
    for n in alias {{ print(n)
                     break }}
    print(first(it).unwrapOr(0))
    let remaining: [Int] = take(it, count: 2)
    precondition(remaining == [40])
    precondition(first(items) == .some(10))
    precondition(generic(items) == .some(10))
    let nums = Numbers(start: 3)
    precondition(nums.iter().next() == .some(3))
    precondition(read(nums) == .some(3))
    precondition(first(nums) == .some(3))
    precondition(take(nums, count: 1) == [3])
}}
"#
        ),
        None,
    );
}

#[test]
fn nominal_cursor_type_arguments_substitute_at_method_selection() {
    check(
        r#"
import iter
struct InputFiles { let paths: [String] }
impl Sequence for InputFiles {
    func iter() -> iter.PullSource<String> {
        let all = iter.pullFromArray(self.paths)
        return iter.pullFilter(all) { name in !name.hasPrefix(".") }
    }
}
func firstName<S: Iterable>(_ source: S) -> String? where S.Item == String {
    for name in source { return .some(name) }
    return nil
}
func main() {
    let files = InputFiles(paths: [".notes", "readme.md", "input.txt"])
    let cursor = files.iter()
    precondition(cursor.next() == .some("readme.md"))
    precondition(firstName(cursor) == .some("input.txt"))
    let saved: String? = iter.pullFromArray(["abc"]).next()
    print(saved.unwrapOr(""))
}
"#,
        None,
    );
}

#[test]
fn streams_need_scope_and_every_cursor_stays_task_local() {
    check(
        r#"
func main() {
    let buffered = [10, 20, 30].stream().buffer(capacity: 1)
    let result = buffered.withCursor { it in
        for item in it { print(item)
                         break }
        return it.next()
    }
    precondition(result == .some(20))
}
"#,
        None,
    );
    for (body, reason) in [
        ("let it = [1].stream().iter()", "traversal scope"),
        ("let it = [1].cursor()", "iter()"),
        (
            "let it = [1].iter()\n par let x = it.next()",
            "across tasks",
        ),
        (
            "let it = Countdown(left: 1)\n par let x = advance(move it)",
            "cannot change tasks",
        ),
    ] {
        check(
            &format!(
                "{COUNTDOWN}func advance(_ c: Countdown) -> Int? {{ c.next() }}\nfunc main() {{ {body} }}"
            ),
            Some(reason),
        );
    }
    for (bound, method) in [
        ("Iterable", "iter()"),
        ("Iterable", "next()"),
        ("Sequence", "next()"),
    ] {
        check(
            &format!("func bad<T: {bound}>(_ x: T) {{ let _ = x.{method} }}"),
            Some(method.split('(').next().unwrap_or_default()),
        );
    }
}

#[test]
fn reject_conflicting_methods_and_ambiguous_item_types() {
    for decl in [
        "impl Countdown { func iter() -> Countdown { Countdown(left: 1) } }",
        "impl Sequence for Countdown { func iter() -> Countdown { self } }",
        "impl Iterable for Numbers { func cursor(in scope: Scope) -> Countdown { Countdown(left: 1) } }",
    ] {
        check(
            &format!("{COUNTDOWN}{decl}"),
            Some("conflicting iteration method"),
        );
    }
    check(
        r#"
trait Other { associatedtype Item }
func bad<S: Iterable & Other>(_ items: S) -> S.Item? { nil }
"#,
        Some("S.Iter.Item"),
    );
    check(
        r#"
trait Other { associatedtype Item }
func ok<S: Iterable & Other>(_ items: S) -> S.Iter.Item? { nil }
"#,
        None,
    );
}

#[test]
fn standard_collection_and_string_views_open_cursors() {
    check(
        r#"
func main() {
    let keys = Set.from([1, 2, 3])
    let number: Int? = keys.iter().next()
    let entry: (String, Int)? = ["a": 1].iter().next()
    let cluster: String? = "a😎".iter().next()
    let byte: UInt8? = "a😎".utf8.iter().next()
    let scalar: UnicodeScalar? = "a😎".scalars.iter().next()
    let open: Int? = (1..<4).iter().next()
    let closed: Int? = (1...4).iter().next()
    let items: [Int?] = [nil, .some(1)]
    let element: Int?? = items.iter().next()
}
"#,
        None,
    );
}

#[test]
fn borrowed_cursors_cannot_escape_via_data_callbacks_or_helpers() {
    let src = format!(
        "{COUNTDOWN}\n{}",
        r#"
class Store { var saved: Countdown? = nil }
struct Wrapped { let item: Countdown }
func echo(_ it: Countdown) -> Countdown { it }
func stash(_ box: Store, _ it: Countdown) { box.saved = .some(it) }
func read(_ it: Countdown) -> Int? { it.next() }
func run() {
    let numbers = Numbers(start: 2)
    let box = Store()
"#
    );
    for body in [
        "let out = numbers.withCursor { it in it }",
        "let out = numbers.withCursor { it in return it.iter() }",
        "let out = numbers.withCursor { it in [it] }",
        "let out = numbers.withCursor { it in Wrapped(item: it).copy() }",
        "let out = numbers.withCursor { it in echo(it) }",
        "let out = numbers.withCursor(echo)",
        "let out = numbers.withCursor { it in { it.next() } }",
        "numbers.withCursor { it in box.saved = .some(it) }",
        "numbers.withCursor { it in let alias = box\n alias.saved = .some(it) }",
        "numbers.withCursor { it in stash(box, it) }",
        "var saved: Countdown? = nil\n numbers.withCursor { it in saved = .some(it) }",
        "let out = withScope { scope in numbers.cursor(in: scope) }",
    ] {
        check(&format!("{src}{body}\n}}"), Some("borrowed cursor"));
    }
    check(
        &format!("{src}let item = numbers.withCursor(read)\nprint(item.unwrapOr(0))\n}}"),
        None,
    );
    check(
        &format!(
            "{src}let item = numbers.withCursor {{ it in let alias = it.iter()\n return alias.next() }}\nprint(item.unwrapOr(0))\n}}"
        ),
        None,
    );
    check(
        &format!(
            "{src}let item = numbers.withCursor {{ it in it.withCursor {{ sub in sub.next() }} }}\nprint(item.unwrapOr(0))\n}}"
        ),
        None,
    );
}

#[test]
fn mapped_errors_keep_only_the_loans_their_payload_can_hold() {
    // The same helper can store a diagnostic about a traversal. Storing
    // the cursor in that diagnostic must still reject the caller.
    let source = format!(
        "{COUNTDOWN}{}",
        r#"
struct Detail { let value: String }
enum Problem { case message(Detail) }
class Log { var issue: Problem? = nil }
func record(_ input: Countdown, _ log: Log) {
    let value: Result<Int, Countdown> = .err(input)
    let mapped = value.mapError { c in Problem.message(Detail(value: "failed")) }
    if case let .err(problem) = mapped { log.issue = .some(problem) }
}
func run() {
    let log = Log()
    Numbers(start: 1).withCursor { cursor in record(cursor, log) }
}
"#
    );
    check(&source, None);
    let storing = source
        .replace("value: String", "value: Countdown")
        .replace("\"failed\"", "c");
    reject_cursor_at(&storing, "cursor");
}

#[test]
fn repeated_wrappers_preserve_the_cursor_loan_but_can_return_items() {
    let source = r#"
struct Box<T> { let value: T }
func run() {
    let kept = [1].withCursor { it in Box(value: Box(value: it.next())) }
    print(kept.value.value.unwrapOr(-1))
}
"#;
    check(source, None);
    let storing = source
        .replace("it.next()", "it")
        .replace("value.unwrapOr", "value.next().unwrapOr");
    reject_cursor_at(&storing, "Box(value: Box(value: it))");
}

fn reject_cursor_at(source: &str, expression: &str) {
    let out = check(source, Some("borrowed cursor"));
    let diagnostics = out.diagnostics.diagnostics();
    assert_eq!(out.diagnostics.error_count(), 1, "{diagnostics:?}");
    assert!(
        diagnostics.iter().any(|d| {
            d.code.is_some_and(|code| code.as_str() == "E0444")
                && d.primary_span().and_then(|s| source.get(s.range())) == Some(expression)
        }),
        "{diagnostics:?}"
    );
}

#[test]
fn iterable_factory_cannot_keep_the_cursor_it_hands_out() {
    check(
        &format!(
            r#"{COUNTDOWN}
class BadSource {{ var cache: Countdown? = nil }}
impl Iterable for BadSource {{
    func cursor(in scope: Scope) -> Countdown {{
        let c = Countdown(left: 3)
        self.cache = .some(c)
        return c
    }}
}}
"#
        ),
        Some("cannot retain the cursor"),
    );
}

#[test]
fn same_item_projection_used_in_where_constraints_and_closures() {
    let prefix = r#"
func firstText<S: Iterable>(_ source: S) -> String? where S.Item == String {
    for text in source { return .some(text) }
    return nil
}
func firstMatch<S: Iterable>(_ source: S, _ test: (S.Item) -> Bool) -> S.Iter.Item? {
    for item in source { if test(item) { return .some(item) } }
    return nil
}
"#;
    check(
        &format!(
            r#"{prefix}
func use() {{
    let result: String? = firstText(["a"])
    let number: Int? = firstMatch([1,2]) {{ n in n > 1 }}
    let other: String? = firstMatch(["a","ab"]) {{ s in s.count > 1 }}
}}
"#
        ),
        None,
    );
    check(
        &format!("{prefix}func bad() {{ let _ = firstText([1,2]) }}"),
        Some("String"),
    );
}

#[test]
fn stream_recipe_retains_task_local_cursor_evidence() {
    check(
        r#"
import ranges
func relay(_ input: Stream<Int>) -> Stream<Int> { input.take(2) }
func consume(_ input: Stream<Int>) -> [Int] { input.buffer(capacity: 1).toArray() }
func main() {
    let it = [1, 2].iter()
    let stream = ranges.stream(it)
    let alias = relay(stream)
    let values = consume(alias)
    print(values.count)
}
"#,
        Some("a stream with a task-local source"),
    );
    check(
        r#"
import ranges
func main() {
    var count = 0
    let input = [1,2].stream().map { x in count += 1
        return x
    }
    let result = input.take(1).buffer(capacity: 1).toArray()
    print(result.count)
}
"#,
        Some("a stream with a task-local source"),
    );
    check(
        r#"
import ranges
func main() {
    let items = [1, 2]
    let result = ranges.stream(items).take(1).buffer(capacity: 1).toArray()
    print(result.count)
}
"#,
        None,
    );
}

#[test]
fn iterable_may_return_a_new_cursor_owning_its_private_capture() {
    check(
        r#"
import iter
struct Files { let paths: [String] }
impl Files {
    func filtered() -> iter.PullSource<String> {
        let input = iter.pullFromArray(self.paths)
        return iter.pullFilter(input) { name in !name.hasPrefix(".") }
    }
}
impl Iterable for Files {
    func cursor(in scope: Scope) -> iter.PullSource<String> {
        return self.filtered()
    }
}
func main() {
    for item in Files(paths: [".hidden", "first"]) { print(item) }
}
"#,
        None,
    );

    check(
        &format!(
            r#"{COUNTDOWN}
class BadSource {{ var cache: Countdown? = nil }}
func save(_ source: BadSource, _ cursor: Countdown) {{
    source.cache = .some(cursor)
}}
impl Iterable for BadSource {{
    func cursor(in scope: Scope) -> Countdown {{
        let c = Countdown(left: 3)
        save(self, c)
        return c
    }}
}}
"#
        ),
        Some("cannot retain the cursor"),
    );
}

/// The one error of `source`, with its code and the text it points at.
fn rejected_at(source: &str, code: &str, at: &str, message: &str) {
    let out = check_source("traversal.finch", source);
    let found: Vec<_> = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            (
                d.code.map(|c| c.as_str().to_owned()),
                d.primary_span().and_then(|s| source.get(s.range())),
                d.message.contains(message),
            )
        })
        .collect();
    assert_eq!(
        found,
        [(Some(code.to_owned()), Some(at), true)],
        "{source}\n{:?}",
        out.diagnostics.diagnostics()
    );
}

/// A type's own method conflicts with a standard one only if it has the
/// name and the labels of the prelude's declaration (E0279).
#[test]
fn only_the_shape_of_a_standard_iteration_method_conflicts() {
    check(
        &format!(
            r#"{COUNTDOWN}
impl Countdown {{
    func iter(from start: Int) -> Countdown {{ self }}
    static func iter() -> Int {{ 0 }}
}}
impl Numbers {{
    func cursor() -> Countdown {{ Countdown(left: self.start) }}
    func cursor(at start: Int) -> Countdown {{ Countdown(left: start) }}
    func withCursor(body: Int) -> Int {{ body }}
}}
struct Plain {{ let start: Int }}
impl Plain {{
    func iter() -> Int {{ self.start }}
    func withCursor(_ body: (Int) -> Int) -> Int {{ body(self.start) }}
}}
func main() {{
    let numbers = Numbers(start: 2)
    precondition(numbers.cursor().next() == .some(2))
    precondition(numbers.withCursor(body: 3) == 3)
    precondition(Plain(start: 4).withCursor {{ n in n + 1 }} == 5)
}}
"#
        ),
        None,
    );
    for (decl, at, reason) in [
        (
            "impl Countdown { func iter() -> Countdown { self } }",
            "iter",
            "a cursor's `iter()` returns the same cursor",
        ),
        (
            "impl Numbers { func cursor(in scope: Scope) -> Countdown { Countdown(left: 1) } }",
            "cursor",
            "a sequence's `cursor(in:)` already forwards to `iter()`",
        ),
        (
            "impl Numbers { func withCursor(_ body: (Countdown) -> Int) -> Int { 0 } }",
            "withCursor",
            "the standard `withCursor` method owns and drains the traversal",
        ),
    ] {
        let source = format!("{COUNTDOWN}{decl}\n");
        let out = check_source("traversal.finch", &source);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{decl}\n{errors:?}");
        let error = &errors[0];
        assert_eq!(error.code.map(|c| c.as_str()), Some("E0279"), "{error:?}");
        assert!(
            error.message.starts_with("conflicting iteration method `"),
            "{error:?}"
        );
        let said = |l: &finch_diagnostics::Label| l.message.as_deref() == Some(reason);
        assert!(error.labels.iter().any(said), "{error:?}");
        // The declaration, which starts after the fixture.
        let place = error.primary_span().map(|s| s.range()).unwrap_or_default();
        assert!(place.start >= COUNTDOWN.len(), "{error:?}");
        assert!(source[place].contains(at), "{error:?}");
    }
}

/// `cursor()`, `iter()`, `view()` and `reversed()` on a source that cannot
/// walk that way get the advice for a traversal, also when the type has the
/// name with other labels. `ranges` still supplies `reversed()` of a range.
#[test]
fn a_traversal_asked_for_in_the_wrong_way_gets_its_own_advice() {
    check(
        r#"
import ranges
func main() {
    var seen: [Int] = []
    for n in (1...3).reversed() { seen = seen.appending(n) }
    precondition(seen == [3, 2, 1])
    precondition([1, 2].view().toArray() == [1, 2])
}
"#,
        None,
    );
    rejected_at(
        "func main() {\n    let it = [1, 2].cursor()\n}\n",
        "E0236",
        "[1, 2].cursor()",
        "missing required argument `in:` in call to `cursor(in:)` on `[Int]`",
    );
    rejected_at(
        "func main() {\n    let back = (1...3).reversed()\n}\n",
        "E0236",
        "(1...3).reversed()",
        "`ClosedRange<Int>` cannot start at the end",
    );
    let source = format!(
        r#"{COUNTDOWN}
struct Feed {{ let start: Int }}
impl Iterable for Feed {{
    func cursor(in scope: Scope) -> Countdown {{ Countdown(left: self.start) }}
}}
impl Feed {{ func iter(from start: Int) -> Countdown {{ Countdown(left: start) }} }}
func main() {{
    let it = Feed(start: 1).iter()
}}
"#
    );
    rejected_at(
        &source,
        "E0236",
        "Feed(start: 1).iter()",
        "`Feed` needs a traversal scope and has no `iter()` method",
    );
}

/// `Iterable.Iter` and `Sequence.Iter` are one cursor, and a cursor is its own.
/// `each_iteration_trait_names_the_same_cursor` in `finch-mir` asks the same of
/// `LowerCtx::project`, in `src/lower_hir/types/tests.rs`.
#[test]
fn each_iteration_trait_names_the_same_cursor() {
    let source = r#"
class Countdown { var left: Int }
impl Cursor for Countdown { func next() -> Int? { nil } }
struct Numbers { let start: Int }
impl Sequence for Numbers { func iter() -> Countdown { Countdown(left: self.start) } }
struct Feed { let start: Int }
impl Iterable for Feed {
    func cursor(in scope: Scope) -> Countdown { Countdown(left: self.start) }
}
struct Relay<S: Sequence> { let source: S }
impl<S: Sequence> Sequence for Relay<S> { func iter() -> S.Iter { self.source.iter() } }
func sources(_ a: Countdown, _ b: Numbers, _ c: Relay<Numbers>, _ d: Feed, _ e: [Int]) {}
func main() {}
"#;
    let input = PackageInput::single_file("traversal.finch", source);
    let mut bag = DiagnosticBag::new();
    let target = target_env_for(SemaConfig::default().target);
    let loaded = load_package(&input, target, &mut bag);
    let PackageAnalysis { ctx, modules } = analyze_loaded_package(&loaded, &mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    let types: Vec<Ty> = modules[&ctx.root_module]
        .callables()
        .filter(|f| f.name == "sources")
        .flat_map(|f| f.params.iter().map(|p| p.ty.clone()))
        .collect();
    let resolve = |ty: &Ty| WhereEnv::default().normalize(&ctx, ty);
    let [countdown, numbers, relay, feed, array] = &types[..] else {
        panic!("{types:?}");
    };
    let iter = |of: WellKnown, base: &Ty| {
        resolve(&Ty::AssocProj {
            base: Box::new(base.clone()),
            trait_def: of.def_id(),
            assoc_name: "Iter".into(),
        })
    };
    for source in [countdown, numbers, relay] {
        assert_eq!(&iter(WellKnown::Iterable, source), countdown, "{source:?}");
        assert_eq!(&iter(WellKnown::Sequence, source), countdown, "{source:?}");
    }
    assert_eq!(&iter(WellKnown::Iterable, feed), countdown);
    let walk = iter_projection(array.clone());
    assert_eq!(iter(WellKnown::Iterable, array), walk);
    assert_eq!(iter(WellKnown::Sequence, array), walk);
    for cursor in [countdown.clone(), walk] {
        assert_eq!(resolve(&item_projection(cursor)), Ty::Int(IntKind::Int));
    }
}
