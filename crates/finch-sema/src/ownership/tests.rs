//! Compare dependency-driven inference with a deliberately simple exhaustive
//! sweep. The order of discovered move sites is observable in diagnostics.

use super::*;
use crate::{PackageInput, SemaConfig, analyze_loaded_package, module_loader, target_env_for};

fn full_sweeps(ctx: &SemaContext, bodies: &[(&HirFunction, WhereEnv)]) -> Summaries {
    let references = References::new(ctx);
    let mut summaries: Summaries = bodies
        .iter()
        .map(|(f, _)| (f.def_id, OwnershipSummary::empty(f.params.len())))
        .collect();
    let witnesses = trait_witnesses(ctx, &mut summaries);
    loop {
        let mut changed = false;
        for (func, env) in bodies {
            let mut discarded = DiagnosticBag::new();
            let mut transfers = Retirements::default();
            let pass = Pass::Diagnose(&mut discarded, &mut transfers);
            let effects = analyze(ctx, &references, func, env, &summaries, pass);
            if let Some(old) = summaries.get_mut(&func.def_id) {
                changed |= old.merge(&effects);
            }
        }
        for &(requirement, method) in &witnesses {
            let implementation = summaries[&method].clone();
            let summary = summaries
                .entry(requirement)
                .or_insert_with(|| OwnershipSummary::empty(implementation.params.len()));
            changed |= summary.merge(&implementation);
        }
        if !changed {
            return summaries;
        }
    }
}

fn compare(source: &str, expected_errors: &[&str]) {
    let mut bag = DiagnosticBag::new();
    let input = PackageInput::single_file("ownership.finch", source);
    let loaded = module_loader::load_package(
        &input,
        target_env_for(SemaConfig::default().target),
        &mut bag,
    );
    let analysis = analyze_loaded_package(&loaded, &mut bag);
    let codes: Vec<_> = bag
        .diagnostics()
        .iter()
        .filter_map(|d| d.code.map(|c| c.as_str()))
        .collect();
    assert_eq!(codes, expected_errors, "{:#?}", bag.diagnostics());

    let ctx = &analysis.ctx;
    let module = &analysis.modules[&ctx.root_module];
    let mut bodies: Vec<_> = module
        .callables()
        .filter(|f| f.body.is_some())
        .map(|f| (f, WhereEnv::for_function(ctx, f)))
        .collect();
    // Vary whether each dependency comes before or after its callers.
    for _ in 0..bodies.len() {
        let expected = full_sweeps(ctx, &bodies);
        let mut actual = Summaries::new();
        infer_summaries(ctx, &References::new(ctx), &bodies, &mut actual);
        assert_eq!(actual, expected);
        bodies.rotate_left(1);
    }
}

#[test]
fn getters_trait_witnesses_and_recursive_forwarders() {
    compare(
        r#"
class Fare { let price: Int }
class Quote {
    let fare: Fare
    var current: Fare { self.fare }
}
func throughGetter(_ quote: Quote) -> Fare { quote.current }

trait Read { func quote(_ fare: Fare) -> Fare }
struct Reader {}
impl Read for Reader {
    func quote(_ fare: Fare) -> Fare { first(fare, false) }
}
func generic<R: Read>(_ reader: R, _ fare: Fare) -> Fare { reader.quote(fare) }
func erased(_ reader: any Read, _ fare: Fare) -> Fare { reader.quote(fare) }

func first(_ fare: Fare, _ repeatOnce: Bool) -> Fare {
    if repeatOnce { return second(fare) }
    return parallel(fare)
}
func second(_ fare: Fare) -> Fare { first(fare, false) }
func parallel(_ fare: Fare) -> Fare {
    par let reply = identity(fare)
    return reply
}
func identity(_ fare: Fare) -> Fare { fare }
"#,
        &[],
    );
}

#[test]
fn changing_aliases_preserve_the_first_required_move_span() {
    compare(
        r#"
class Flight { var remaining: Int }
func dispatch(_ flight: Flight, _ chooseAlias: Bool) -> Int {
    if chooseAlias {
        let alias = forward(flight)
        return read(move alias)
    }
    return read(move flight)
}
func forward(_ flight: Flight) -> Flight { echo(flight) }
func echo(_ flight: Flight) -> Flight { flight }
func read(_ flight: Flight) -> Int { flight.remaining }
func missingMove(_ flight: Flight) -> Int { dispatch(flight, true) }
"#,
        &["E0421"],
    );
}

#[test]
fn function_reference_learns_that_a_collection_callback_can_keep_an_element() {
    compare(
        r#"
import sync
actor Fare {}
func visit(_ fares: [Fare]) { fares.forEach(save) }
func save(_ fare: Fare) { let lock = Mutex(fare) }
"#,
        &[],
    );
}

#[test]
fn imported_getter_preserves_the_move_site_and_does_not_escape_a_borrow() {
    let source = r#"
import model
func dispatch(_ flight: model.Flight, _ chooseAlias: Bool) -> Int {
    if chooseAlias {
        let alias = flight.current
        return read(move alias)
    }
    return read(move flight)
}
func read(_ flight: model.Flight) -> Int { flight.remaining }
func missing(_ flight: model.Flight) -> Int { dispatch(flight, false) }

trait Look { func view(_ flight: model.Flight) }
struct Reader {}
impl Look for Reader { func view(_ flight: model.Flight) {} }
func observe<T: Look>(_ reader: T, _ f: model.Flight) { reader.view(f.current) }
func sendAfterBorrow(_ f: model.Flight) -> Int {
    observe(Reader(), f)
    return read(move f)
}
"#;
    let mut input = PackageInput::single_file("main.finch", source);
    input.modules.insert(
        0,
        crate::ModuleInput {
            name: "model".into(),
            package_name: None,
            files: vec![(
                "model.finch".into(),
                r#"
pub class Flight {
    pub var remaining: Int
    pub var current: Flight { self }
}
"#
                .into(),
            )],
        },
    );
    let out = crate::check_package(&input, SemaConfig::default());
    let diagnostics = out.diagnostics.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let error = &diagnostics[0];
    assert_eq!(error.code.map(|code| code.as_str()), Some("E0421"));
    assert!(
        error.labels.iter().any(
            |label| label.style == finch_diagnostics::LabelStyle::Secondary
                && Some(label.span.start.to_usize()) == source.find("move flight")
        ),
        "{error:#?}"
    );
}

#[test]
fn only_a_complete_private_witness_set_can_prove_a_borrow() {
    let source = r#"
pub class Flight { var remaining: Int }
trait Look { func view(_ f: Flight) }
func observe<T: Look>(_ reader: T, _ f: Flight) { reader.view(f) }
func use<T: Look>(_ reader: T, _ f: Flight) -> Int {
    observe(reader, f)
    return read(move f)
}
func read(_ f: Flight) -> Int { f.remaining }
"#;
    compare(source, &["E0412"]);
    let known = format!(
        "{source}
struct Reader {{}}
impl Look for Reader {{ func view(_ f: Flight) {{}} }}"
    );
    compare(&known, &[]);
    compare(&known.replace("trait Look", "pub trait Look"), &["E0412"]);
    compare(
        &format!(
            "{known}
struct Unknown {{}}
impl Look for Unknown {{}}"
        ),
        &["E0274", "E0412"],
    );
    compare(
        &format!(
            "{known}
class Store {{ var saved: Flight? = nil }}
impl Look for Store {{ func view(_ f: Flight) {{ self.saved = .some(f) }} }}"
        ),
        &["E0412"],
    );
}

#[test]
fn forwarded_move_tracks_the_argument_when_a_helper_reorders_inputs() {
    compare(
        r#"
class Flight { var remaining: Int }
func accepted(_ left: Flight, _ right: Flight) -> Int {
    let result = forward(move left, right)
    return result + right.remaining
}
func missing(_ left: Flight, _ right: Flight) -> Int {
    forward(left, right)
}
func staleAlias(_ left: Flight, _ right: Flight) -> Int {
    let alias = left
    let result = forward(move left, right)
    return result + alias.remaining
}
func forward(_ left: Flight, _ right: Flight) -> Int {
    dispatch(right, move left)
}
func dispatch(_ idle: Flight, _ taken: Flight) -> Int {
    par let seats = read(move taken)
    return seats + idle.remaining
}
func read(_ flight: Flight) -> Int { flight.remaining }
"#,
        &["E0421", "E0410"],
    );
}

#[test]
fn other_effects_can_grow_after_a_move_has_stabilized() {
    use stores::Owner::{Argument, Receiver};

    let mut summary = OwnershipSummary::empty(2);
    summary.params[0].required = Some(Span::DUMMY);
    summary.params[0].stored_in.insert(Receiver);

    let mut next = OwnershipSummary::empty(2);
    next.params[0].stored_in.insert(Argument(1));
    assert!(summary.merge(&next));
    assert!(summary.params[0].may_retain());
    assert_eq!(
        summary.params[0].stored_in,
        BTreeSet::from([Receiver, Argument(1)])
    );
    assert!(!summary.merge(&next));

    next.params[1].invocations = MaxInvocations::ZeroOrOne;
    assert!(summary.merge(&next));
    next.receiver_invocations = MaxInvocations::Many;
    assert!(summary.merge(&next));
    next.shared_result = true;
    assert!(summary.merge(&next));
    assert!(!summary.merge(&OwnershipSummary::empty(2)));
    assert!(!summary.merge(&next));
    assert_eq!(summary.params[0].required, Some(Span::DUMMY));
    assert_eq!(summary.params[1].invocations, MaxInvocations::ZeroOrOne);
    assert_eq!(summary.receiver_invocations, MaxInvocations::Many);
    assert!(summary.shared_result);
}
