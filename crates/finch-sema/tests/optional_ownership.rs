//! Optional calls evaluate the receiver unconditionally, then either skip
//! the whole argument list or perform all its ownership effects.

use finch_sema::check_source;

fn check(source: &str, expected_error: Option<&str>) {
    let output = check_source("optional.finch", source);
    let diagnostics = output.diagnostics.diagnostics();
    let valid = match expected_error {
        None => output.is_ok(),
        Some(code) => {
            output.diagnostics.error_count() == 1
                && diagnostics.iter().any(|d| {
                    d.code.is_some_and(|c| c.as_str() == code) && d.primary_span().is_some()
                })
        }
    };
    assert!(
        valid,
        "expected {expected_error:?}\n{source}\n{diagnostics:#?}"
    );
}

#[test]
fn a_skipped_argument_is_not_a_guaranteed_join() {
    let source = r#"
struct Meter { let value: Int }
impl Meter {
    func next() -> Meter? { .some(self) }
    func record(_ n: Int) -> Int { self.value + n }
}
func sample(_ count: Atomic<Int>) -> Int { count.read() }
func meterFor(_ value: Int) -> Meter? { .some(Meter(value: value)) }
func run(_ meter: Meter?) {
    let count = Atomic(0)
    par let reading = sample(count)
    _ = meter?.next()?.record(reading)
    _ = sample(move count)
}
"#;
    check(source, Some("E0412"));
    // Moving the read to the receiver guarantees a join even on nil.
    let joined = source.replace(
        "meter?.next()?.record(reading)",
        "meterFor(reading)?.next()?.record(1)",
    );
    check(&joined, None);
}

#[test]
fn a_possible_transfer_invalidates_every_alias() {
    let source = r#"
class Parcel { var id: Int }
struct Desk {}
impl Desk {
    func open() -> Desk? { .some(self) }
    func accept(_ parcel: Parcel) -> Int { parcel.id }
}
func route(_ desk: Desk?) {
    let parcel = Parcel(id: 7)
    let alias = parcel
    _ = desk?.open()?.accept(move parcel)
    print(alias.id)
}
"#;
    check(source, Some("E0410"));
    check(&source.replace("move parcel", "parcel"), None);
}
