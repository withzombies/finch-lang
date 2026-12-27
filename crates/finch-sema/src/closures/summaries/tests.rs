//! Differential checks against the original full table sweeps. Include
//! trace strings in the equality check because diagnostics can print them.

use super::*;
use crate::{
    DiagnosticBag, PackageAnalysis, PackageInput, SemaConfig, analyze_loaded_package,
    module_loader, target_env_for,
};

fn analyze(source: &str) -> (PackageAnalysis, DiagnosticBag) {
    let mut bag = DiagnosticBag::new();
    let input = PackageInput::single_file("callbacks.finch", source);
    let loaded = module_loader::load_package(
        &input,
        target_env_for(SemaConfig::default().target),
        &mut bag,
    );
    let analysis = analyze_loaded_package(&loaded, &mut bag);
    (analysis, bag)
}

fn analyzed(source: &str, expected_errors: &[&str]) -> PackageAnalysis {
    let (mut analysis, bag) = analyze(source);
    let codes: Vec<_> = bag
        .diagnostics()
        .iter()
        .filter_map(|d| d.code.map(|c| c.as_str()))
        .collect();
    assert_eq!(codes, expected_errors, "{:#?}", bag.diagnostics());
    // Keep built-in contracts. User functions start at the bottom again.
    for function in analysis.modules[&analysis.ctx.root_module].callables() {
        analysis
            .ctx
            .callback_summaries
            .insert(function.def_id, initial(function.params.len()));
    }
    analysis
}

fn compare(source: &str, expected_errors: &[&str]) {
    let PackageAnalysis { mut ctx, modules } = analyzed(source, expected_errors);
    let mut bodies: Vec<_> = modules[&ctx.root_module]
        .callables()
        .filter(|f| !f.params.is_empty())
        .filter_map(|f| Some((f, f.body.as_ref()?)))
        .collect();
    let initial = ctx.callback_summaries.clone();
    loop {
        let mut next = ctx.callback_summaries.clone();
        for &(function, body) in &bodies {
            // Force dependency collection even for a body without assignments.
            let effects = Summary::compute(&ctx, function, body, true);
            merge(next.get_mut(&function.def_id).unwrap(), effects);
        }
        if ctx.callback_summaries == next {
            break;
        }
        ctx.callback_summaries = next;
    }
    let expected = std::mem::take(&mut ctx.callback_summaries);
    assert!(!bodies.is_empty());
    for _ in 0..bodies.len() {
        ctx.callback_summaries.clone_from(&initial);
        solve(&mut ctx, &bodies);
        assert_eq!(ctx.callback_summaries, expected);
        bodies.rotate_left(1);
    }
}

#[test]
fn direct_factory_and_overloaded_callbacks() {
    compare(
        r#"
func job(fixed n: Int) -> () -> Void { return { print(n) } }
func job(callback work: () -> Void) -> () -> Void { work }
func run(here work: () -> Void) { work() }
func run(across work: () -> Void) {
    withScope { scope in scope.spawn(work) }
}
func dispatch(_ work: () -> Void, _ flag: Bool) {
    let alias = work
    if flag { run(here: alias) } else { run(across: alias) }
}
func submit(_ n: Int) {
    let work = job(fixed: n)
    dispatch(work, true)
}
"#,
        &[],
    );
}

#[test]
fn mutual_recursion_aliases_and_exit_callbacks() {
    compare(
        r#"
func first(_ work: () -> Void, _ stop: Bool) {
    if stop { withScope { scope in scope.spawn(work) } }
    else { second(work) }
}
func second(_ work: () -> Void) {
    let copy = work
    first(copy, true)
}
func cleanup(_ work: () -> Void) {
    scoped({ print(1) }, onExit: work)
}
func both(_ work: () -> Void) {
    second(work)
    first(work, true)
    second(work)
}
"#,
        // The exit callback remains unverified at this site.
        &["E0432"],
    );
}

#[test]
fn optional_and_indirect_dispatch_follow_resolved_dependencies() {
    compare(
        r#"
func relay(_ job: () -> Void) {
    let run = launch
    let alias = run
    let local: (() -> Void) -> Void = { work in alias(work) }
    local(job)
}
class Dispatcher { let label: Int = 0 }
impl Dispatcher {
    func run(_ job: () -> Void) { relay(job) }
}
func forward(_ job: () -> Void) {
    let dispatcher: Dispatcher? = .some(Dispatcher())
    var items = [good()]
    for i in 0..<2 {
        _ = dispatcher?.run(items[0])
        items[0] = job
    }
}
func good() -> () -> Void { return { print(42) } }
func launch(_ work: () -> Void) { withScope { scope in scope.spawn(work) } }
"#,
        &[],
    );
}

#[test]
fn a_chain_visits_each_body_at_most_twice() {
    let count = 256;
    let mut source = String::new();
    for i in 0..count {
        source.push_str(&format!(
            "func step{i}(_ job: () -> Void) {{ step{}(job) }}\n",
            i + 1
        ));
    }
    source.push_str(&format!(
        "func step{count}(_ job: () -> Void) {{ withScope {{ scope in scope.spawn(job) }} }}\n"
    ));
    let PackageAnalysis { mut ctx, modules } = analyzed(&source, &[]);
    let bodies: Vec<_> = modules[&ctx.root_module]
        .callables()
        .filter_map(|f| Some((f, f.body.as_ref()?)))
        .collect();
    let visits = solve(&mut ctx, &bodies);
    assert_eq!(bodies.len(), count + 1);
    assert!(visits <= 2 * bodies.len(), "visited {visits} bodies");
    let first = bodies.iter().find(|(f, _)| f.name == "step0").unwrap();
    let contract = &ctx.callback_summaries[&first.0.def_id][0];
    assert!(contract.crosses_task && contract.required_sharing == ShareRequirement::Value);
}

#[test]
fn reverse_loop_forwards_a_callback_once_per_edge() {
    let count = 256;
    let mut source = String::from(
        r#"
func good() -> () -> Void { return { print(42) } }
func bad() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}
func launch(_ job: () -> Void) { withScope { scope in scope.spawn(job) } }
func forward(_ source: () -> Void) {
"#,
    );
    for i in 0..count {
        source.push_str(&format!("    var slot{i} = good()\n"));
    }
    source.push_str(&format!(
        "    for i in 0..<{} {{\n        launch(slot0)\n",
        count + 1
    ));
    for i in 0..count - 1 {
        source.push_str(&format!("        slot{i} = slot{}\n", i + 1));
    }
    source.push_str(&format!(
        "        slot{} = source\n    }}\n}}\nfunc main() {{ forward(bad()) }}\n",
        count - 1
    ));

    // Check the actual capture at the call site. A separate conservative
    // diagnostic about the mutable slot inside forward is not sufficient.
    let (PackageAnalysis { ctx, modules }, bag) = analyze(&source);
    assert!(
        bag.diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|code| code.as_str() == "E0421")
                && d.message.contains("captures mutable")
                && d.message.contains("var hits")),
        "{:#?}",
        bag.diagnostics()
    );
    let f = modules[&ctx.root_module]
        .callables()
        .find(|f| f.name == "forward")
        .unwrap();
    let body = f.body.as_ref().unwrap();
    let where_env = WhereEnv::for_function(&ctx, f);
    let calls = CallTargets::collect(&ctx, f, body, &where_env);
    let receives = Receives {
        receiver: None,
        params: &f.params,
    };
    let (effects, visits) =
        Summary::for_params(&ctx, &where_env, &f.name, receives, body, &calls, true);
    assert_eq!(visits, count);
    assert!(effects[0].crosses_task);
    assert_eq!(effects[0].required_sharing, ShareRequirement::Value);
}

#[test]
fn following_an_assignment_cycle_counts_the_single_call_once() {
    let source = r#"
func run(_ source: () -> Void, _ swap: Bool) {
    var first: () -> Void = { print(42) }
    var second = source
    if swap {
        first = second
        second = first
    }
    first()
}
"#;
    let (PackageAnalysis { ctx, modules }, bag) = analyze(source);
    assert!(bag.diagnostics().is_empty(), "{:#?}", bag.diagnostics());
    let f = modules[&ctx.root_module]
        .callables()
        .find(|f| f.name == "run")
        .unwrap();
    let effects = &ctx.callback_summaries[&f.def_id];
    assert_eq!(effects[0].max_invocations, MaxInvocations::ZeroOrOne);
    assert_eq!(effects[1].max_invocations, MaxInvocations::Zero);
}

/// `item_type` and a `for` loop agree on the items of each kind of source.
#[test]
fn the_elements_of_a_source_are_those_of_a_loop_over_it() {
    let source = r#"
class Countdown { var left: Int }
impl Cursor for Countdown { func next() -> Int? { nil } }
struct Numbers { let start: Int }
impl Sequence for Numbers { func iter() -> Countdown { Countdown(left: self.start) } }
class Feed { let start: Int }
impl Iterable for Feed {
    func cursor(in scope: Scope) -> Countdown { Countdown(left: self.start) }
}
enum Choice {
    case one
    case many(count: Int)
}
impl Sequence for Choice { func iter() -> Countdown { Countdown(left: 1) } }
class Queue { var left: Int }
impl Cursor for Queue { func next() -> (() -> Void)? { nil } }
struct Jobs { let count: Int }
impl Sequence for Jobs { func iter() -> Queue { Queue(left: self.count) } }
struct Relay<S: Sequence> { let source: S }
impl<S: Sequence> Sequence for Relay<S> { func iter() -> S.Iter { self.source.iter() } }
struct Plain { let start: Int }
func sources(
    _ a: [Int], _ b: String, _ c: [String: Int], _ d: Set<Int>, _ e: Range<Int>,
    _ f: Countdown, _ g: Numbers, _ h: Feed, _ i: Choice, _ j: Jobs, _ k: Relay<[Int]>,
    _ l: Plain
) {}
"#;
    let (PackageAnalysis { ctx, modules }, bag) = analyze(source);
    assert!(bag.diagnostics().is_empty(), "{:#?}", bag.diagnostics());
    let f = modules[&ctx.root_module]
        .callables()
        .find(|f| f.name == "sources")
        .unwrap();
    let env = WhereEnv::for_function(&ctx, f);
    let items: Vec<_> = f
        .params
        .iter()
        .map(|p| {
            let item = crate::closures::calls::item_type(&ctx, &p.ty);
            let walked = crate::traits::iteration_types(&ctx, &env, &p.ty);
            assert_eq!(item, walked.map(|(_, item)| item), "{:?}", p.ty);
            item.map_or("none".to_owned(), |item| ctx.display_ty(&item))
        })
        .collect();
    let expected = [
        "Int",
        "String",
        "(String, Int)",
        "Int",
        "Int",
        "Int",
        "Int",
        "Int",
        "Int",
        "() -> Void",
        "Int",
        "none",
    ];
    assert_eq!(items, expected);
}
