use finch_sema::check_source;

use super::*;
use crate::LowerOptions;
use crate::lower_hir::iteration::cursor_source;

/// The checker gives the same answers through `lookup_assoc_binding`. See the
/// test of this name in `finch-sema/tests/sequence_and_cursor.rs`.
#[test]
#[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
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
    let sema = check_source("traversal.finch", source);
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    let types: Vec<Ty> = sema
        .package
        .modules
        .values()
        .flat_map(|m| m.callables())
        .filter(|f| f.name == "sources")
        .flat_map(|f| f.params.iter().map(|p| p.ty.clone()))
        .collect();
    let ctx = LowerCtx::new(&sema.package, LowerOptions::default());
    let resolve = |ty: &Ty| ctx.resolve_ty(ty, &HashMap::new(), None);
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
    // The checker writes this one as `Iterable.Iter`. Lowering reads the
    // source of either form, so it keeps the trait that was asked for.
    let through_sequence = iter(WellKnown::Sequence, array);
    assert_eq!(cursor_source(&through_sequence), Some(array));
    for cursor in [countdown.clone(), walk] {
        assert_eq!(resolve(&item_projection(cursor)), Ty::Int(IntKind::Int));
    }
}
