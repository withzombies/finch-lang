//! Check the verifier against the actual grant shapes emitted by Finch.
#![allow(clippy::expect_used)]

use finch_abi::symbols;
use finch_mir::{LowerOptions, MirCallee, TerminatorKind, lower_typed_package};
use finch_sema::check_source;

#[test]
fn manual_cleanup_scoped_acquisition_lock_permit_and_turns() {
    let source = r#"
import sync

enum Failure { case refused }
actor Counter { let base: Int }
impl Counter {
    func ping() {}
    func next(_ add: Bool) -> Int {
        if add { return self.base + 1 }
        return self.base
    }
}

func acquire() -> Result<Int, Failure> { .err(.refused) }
func start() -> Void {}
func absent() -> Int? { nil }
func stop() {}

func main() {
    scoped { print(1) } onExit: { stop() }
    scoped(acquire: { start() }) { _ in print(2) } onExit: { _ in stop() }
    scoped(acquire: { "token" }) { _ in print(3) } onExit: { _ in stop() }
    scoped(acquire: { absent() }) { _ in print(4) } onExit: { _ in stop() }
    let result = scoped(acquire: { acquire() }) { value in
        value.unwrapOr(0)
    } onExit: { value in
        if case .ok(_) = value { stop() }
    }
    let first = Mutex(10)
    let second = Mutex(20)
    let old = first.withLock { n in (n + 1, n) }
    let sum = sync.withLocks(first, second) { a, b in ((a, b), a + b) }
    let permit = Semaphore(1)
    let counter = Counter(base: old)
    counter.ping()
    let n = permit.withPermit { counter.next(true) }
    print(result + sum + n)
}
"#;
    let checked = check_source("grants.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    for optimize in [false, true] {
        let options = LowerOptions {
            optimize,
            debug_assertions: !optimize,
            borrow: finch_mir::Borrow::Off,
            test_mode: false,
            holds_changes: false,
        };
        let module = lower_typed_package(&checked.package, &options)
            .expect("valid cleanup lowering")
            .into_module();
        let mut runtime = Vec::new();
        let mut closure_results = Vec::new();
        for function in &module.functions {
            for block in &function.blocks {
                if let Some(TerminatorKind::Call {
                    commits_grant: true,
                    callee,
                    dest,
                    ..
                }) = block.terminator.as_ref().map(|term| &term.kind)
                {
                    match callee {
                        MirCallee::Runtime(name) => runtime.push(name.as_str()),
                        MirCallee::Closure(_) => {
                            let slot = dest.as_ref().expect("explicit acquisition result").local;
                            closure_results.push(function.locals[slot.index()].ty.is_void());
                        }
                        _ => {}
                    }
                }
            }
        }
        for symbol in [
            symbols::RT_ACTOR_ENTER,
            symbols::RT_MUTEX_LOCK,
            symbols::RT_MUTEX_LOCK_MULTI,
            symbols::RT_SEMAPHORE_ACQUIRE,
        ] {
            assert!(runtime.contains(&symbol), "missing {symbol} in {runtime:?}");
        }
        assert!(closure_results.contains(&true) && closure_results.contains(&false));
    }
}
