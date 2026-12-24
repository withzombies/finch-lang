#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_diagnostics::render_plain;
use finch_sema::{DefId, SemaOutput, WellKnown, check_source};

fn assert_ok(src: &str) -> SemaOutput {
    let out = check_source("test.finch", src);
    if !out.is_ok() {
        let mut msg = String::from("expected zero diagnostics, got:\n");
        for d in out.diagnostics.diagnostics() {
            msg.push_str(&render_plain(&out.source_map, d));
            msg.push('\n');
        }
        panic!("{msg}");
    }
    out
}

fn assert_reject(src: &str, needle: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection containing `{needle}`, but source passed cleanly:\n{src}"
    );
    let rendered: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains(needle),
        "expected diagnostic containing `{needle}`, got:\n{rendered}"
    );
}

#[test]
fn tbb_well_known_ids_roundtrip() {
    let cases: &[(u32, WellKnown)] = &[
        (340, WellKnown::ResultOkMethod),
        (341, WellKnown::ResultErrMethod),
        (342, WellKnown::ArrayStreamMethod),
        (343, WellKnown::SetStreamMethod),
        (344, WellKnown::RangeStreamMethod),
        (345, WellKnown::ClosedRangeStreamMethod),
        (346, WellKnown::StreamStreamMethod),
        (347, WellKnown::Pool),
        (348, WellKnown::PoolCtor),
        (349, WellKnown::PoolLimitMethod),
        (350, WellKnown::TasksWithPoolLimit),
        (351, WellKnown::TasksWithPoolHandle),
        (352, WellKnown::Feeder),
        (353, WellKnown::FeederPushMethod),
        (354, WellKnown::FeederPushAllMethod),
        (355, WellKnown::FeederCloseMethod),
        (356, WellKnown::StreamsWorklist),
        (357, WellKnown::StreamsWorklistDedup),
        (358, WellKnown::StreamParMapOrderedMethod),
        (359, WellKnown::ArrayParMapOrderedMethod),
        (360, WellKnown::ArrayParReduceMethod),
        (361, WellKnown::StreamParReduceMethod),
        (362, WellKnown::StreamBatchedMethod),
        (493, WellKnown::StreamBatchedTimedMethod),
    ];
    for &(raw, wk) in cases {
        assert_eq!(wk as u32, raw);
        assert_eq!(WellKnown::from_def_id(DefId(raw)), Some(wk));
    }
    let input = finch_sema::PackageInput::single_file(
        "effects.finch",
        "import tasks\nimport streams\nfunc main() {}",
    );
    let mut bag = finch_sema::DiagnosticBag::new();
    let loaded = finch_sema::module_loader::load_package(
        &input,
        finch_sema::target_env_for(finch_sema::SemaConfig::default().target),
        &mut bag,
    );
    assert!(!bag.has_errors());
    let ctx = finch_sema::collect::SemaContext::new(&loaded);
    let effect = |wk: WellKnown| ctx.exit_summaries[&wk.def_id()].clone();
    assert!(effect(WellKnown::ArrayStreamMethod).audited_safe);
    assert!(effect(WellKnown::SetStreamMethod).audited_safe);
    assert!(effect(WellKnown::RangeStreamMethod).audited_safe);
    assert!(effect(WellKnown::ClosedRangeStreamMethod).audited_safe);
    assert!(effect(WellKnown::StreamStreamMethod).audited_safe);
    assert!(effect(WellKnown::StreamBatchedMethod).can_park);
    assert!(!effect(WellKnown::StreamBatchedMethod).can_spawn);
    assert!(effect(WellKnown::StreamBatchedTimedMethod).can_spawn);
    assert!(effect(WellKnown::TasksWithPoolLimit).can_spawn);
    assert!(effect(WellKnown::TasksWithPoolHandle).can_spawn);
    assert!(effect(WellKnown::StreamsWorklist).can_spawn);
    assert!(effect(WellKnown::StreamsWorklistDedup).can_spawn);
    assert!(effect(WellKnown::StreamParMapOrderedMethod).can_spawn);
    assert!(effect(WellKnown::ArrayParMapOrderedMethod).can_spawn);
    assert!(effect(WellKnown::ArrayParReduceMethod).can_spawn);
    assert!(effect(WellKnown::StreamParReduceMethod).can_spawn);
}

#[test]
fn result_ok_and_err_methods_typecheck() {
    assert_ok(
        r#"
func check(_ r: Result<Int, String>) -> (Int?, String?) {
    let a: Int? = r.ok()
    let b: String? = r.err()
    return (a, b)
}
"#,
    );
}

#[test]
fn stream_bridges_on_collections_ranges_and_streams() {
    assert_ok(
        r#"
func check(_ arr: [Int], _ s: Set<String>) {
    let s1: Stream<Int> = arr.stream()
    let s2: Stream<String> = s.stream()
    let s3: Stream<Int> = (0..<10).stream()
    let s4: Stream<Int> = (0...10).stream()
    let s5: Stream<Int> = s1.stream()
    let _ = s2.toArray()
    let _ = s3.toArray()
    let _ = s4.toArray()
    let _ = s5.toArray()
}

func allowedInOnExit(_ arr: [Int], _ s: Set<String>) {
    scoped {
        ()
    } onExit: {
        let _ = arr.stream()
        let _ = s.stream()
        let _ = (0..<4).stream()
        let _ = (0...4).stream()
        let _ = arr.stream().stream()
    }
}
"#,
    );
}

#[test]
fn tasks_pool_and_with_pool_typecheck_and_local_capture() {
    assert_ok(
        r#"
import tasks

class LocalBox {
    var value: Int
}

func check() -> Int {
    let pool: tasks.Pool = tasks.Pool(limit: 64)
    let lim: Int = pool.limit()
    let local = LocalBox(value: 10)

    let a: Int = tasks.withPool(limit: 16) {
        local.value = local.value + 1
        local.value
    }
    let b: Int = tasks.withPool(pool) {
        local.value = local.value + 2
        local.value
    }
    return lim + a + b
}

func poolIsSend(_ p: tasks.Pool) {
    withScope { scope in
        scope.spawn {
            let _ = p.limit()
        }
    }
}
"#,
    );
}

#[test]
fn tasks_pool_requires_limit_label() {
    assert_reject(
        r#"
import tasks

func bad() {
    let _ = tasks.Pool(64)
}
"#,
        "limit: Int",
    );
}

#[test]
fn streams_worklist_and_dedup_typecheck() {
    assert_ok(
        r#"
import streams

struct Node {
    let key: String
    let depth: Int
}

func check() {
    let s1: Stream<Int> = streams.worklist(seeds: [1, 2]) { item, feeder in
        if item < 4 {
            let _: Bool = feeder.push(item + 1)
            feeder.pushAll([item + 2, item + 3])
        } else {
            feeder.close()
        }
        item * 10
    }
    let s2: Stream<Int> = streams.worklist(seeds: [1], limit: 4) { item, _ in
        item
    }
    let s3: Stream<Int> = streams.worklist(seeds: [1], limit: 4, maxInFlight: 16) { item, _ in
        item
    }
    let s4: Stream<Int> = streams.worklist(
        seeds: [Node(key: "root", depth: 0)],
        dedupBy: { x in x.key }
    ) { item, feeder in
        let _ = feeder.push(Node(key: "child", depth: item.depth + 1))
        item.depth
    }
    let s5: Stream<Int> = streams.worklist(
        seeds: [Node(key: "a", depth: 1)],
        dedupBy: { x in x.key },
        limit: 8,
        maxInFlight: 32
    ) { item, _ in
        item.depth
    }
    let _ = s1.toArray()
    let _ = s2.toArray()
    let _ = s3.toArray()
    let _ = s4.toArray()
    let _ = s5.toArray()
}

func feederIsSendWhenElemIsSend(_ f: streams.Feeder<Int>) {
    withScope { scope in
        scope.spawn {
            let _ = f.push(42)
        }
    }
}
"#,
    );
}

#[test]
fn par_map_variants_par_reduce_and_batched_typecheck() {
    assert_ok(
        r#"
import time
func check(_ arr: [Int]) {
    let s = arr.stream()
    let m0: Stream<Int> = s.parMap { x in x + 1 }
    let m1: Stream<Int> = s.parMap(limit: 4) { x in x + 1 }
    let m2: Stream<Int> = s.parMap(limit: 4, maxInFlight: 16) { x in x + 1 }

    let mo0: Stream<Int> = s.parMapOrdered { x in x * 2 }
    let mo1: Stream<Int> = s.parMapOrdered(limit: 4) { x in x * 2 }
    let mo2: Stream<Int> = s.parMapOrdered(limit: 4, maxInFlight: 16) { x in x * 2 }

    let amo0: [Int] = arr.parMapOrdered { x in x * 3 }
    let amo1: [Int] = arr.parMapOrdered(limit: 4) { x in x * 3 }

    let r0 = arr.parReduce(identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })
    let r1: Int = arr.parReduce(limit: 4, identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })
    let sr0 = s.parReduce(identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })
    let sr1: Int = s.parReduce(limit: 4, identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })

    let b0: Stream<[Int]> = s.batched(size: 8)
    let b1: Stream<[Int]> = s.batched(size: 8, flushAfter: time.Duration.milliseconds(50))

    let _ = m0.toArray()
    let _ = m1.toArray()
    let _ = m2.toArray()
    let _ = mo0.toArray()
    let _ = mo1.toArray()
    let _ = mo2.toArray()
    let _ = amo0.count + amo1.count + r0 + r1 + sr0 + sr1
    let _ = b0.toArray()
    let _ = b1.toArray()
}
"#,
    );
}

#[test]
fn reject_non_send_captures_in_parallel_combinators() {
    // worklist worker capturing non-Send class (with omitted limit/maxInFlight!)
    assert_reject(
        r#"
import streams

class Local { var x: Int }

func bad() {
    let local = Local(x: 1)
    let _ = streams.worklist(seeds: [1]) { item, _ in
        item + local.x
    }
}
"#,
        "across tasks",
    );

    // worklist dedupBy capturing non-Send class
    assert_reject(
        r#"
import streams

class Local { var x: Int }

func bad() {
    let local = Local(x: 1)
    let _ = streams.worklist(seeds: [1], dedupBy: { item in item + local.x }) { item, _ in
        item
    }
}
"#,
        "across tasks",
    );

    // Array.parMapOrdered capturing non-Send class (with omitted limit!)
    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ arr: [Int]) {
    let local = Local(x: 1)
    let _ = arr.parMapOrdered { x in x + local.x }
}
"#,
        "across tasks",
    );

    // Stream.parMapOrdered capturing non-Send class (with omitted limit/maxInFlight!)
    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ s: Stream<Int>) {
    let local = Local(x: 1)
    let _ = s.parMapOrdered { x in x + local.x }
}
"#,
        "across tasks",
    );

    // Array.parReduce fold capturing non-Send class (with omitted limit!)
    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ arr: [Int]) {
    let local = Local(x: 1)
    let _ = arr.parReduce(identity: { 0 }, fold: { acc, x in acc + x + local.x }, merge: { a, b in a + b })
}
"#,
        "across tasks",
    );

    // Stream.parReduce merge capturing non-Send class
    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ s: Stream<Int>) {
    let local = Local(x: 1)
    let _ = s.parReduce(identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b + local.x })
}
"#,
        "across tasks",
    );

    // Feeder<Local> is NOT Send
    assert_reject(
        r#"
import streams

class Local { var x: Int }

func bad(_ f: streams.Feeder<Local>) {
    withScope { scope in
        scope.spawn {
            let _ = f
        }
    }
}
"#,
        "across tasks",
    );
}

#[test]
fn reject_non_send_item_types_in_parallel_combinators() {
    assert_reject(
        r#"
import streams

class Local { var x: Int }

func bad() {
    let _ = streams.worklist(seeds: [Local(x: 1)]) { item, _ in item.x }
}
"#,
        "Send",
    );

    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ arr: [Local]) {
    let _ = arr.parMapOrdered { item in item.x }
}
"#,
        "Send",
    );

    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ s: Stream<Local>) {
    let _ = s.parMapOrdered { item in item.x }
}
"#,
        "Send",
    );

    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ arr: [Local]) {
    let _ = arr.parReduce(identity: { 0 }, fold: { acc, item in acc + item.x }, merge: { a, b in a + b })
}
"#,
        "Send",
    );

    assert_reject(
        r#"
class Local { var x: Int }

func bad(_ s: Stream<Local>) {
    let _ = s.parReduce(identity: { 0 }, fold: { acc, item in acc + item.x }, merge: { a, b in a + b })
}
"#,
        "Send",
    );
}

#[test]
fn reject_parallel_and_pool_and_batched_in_on_exit() {
    assert_reject(
        r#"
import streams

func bad() {
    scoped {
        ()
    } onExit: {
        let _ = streams.worklist(seeds: [1]) { x, _ in x }
    }
}
"#,
        "spawn",
    );

    assert_reject(
        r#"
func bad(_ arr: [Int]) {
    scoped {
        ()
    } onExit: {
        let _ = arr.parMapOrdered { x in x }
    }
}
"#,
        "spawn",
    );

    assert_reject(
        r#"
func bad(_ arr: [Int]) {
    scoped {
        ()
    } onExit: {
        let _ = arr.parReduce(identity: { 0 }, fold: { a, b in a + b }, merge: { a, b in a + b })
    }
}
"#,
        "spawn",
    );

    assert_reject(
        r#"
import tasks

func bad() {
    scoped {
        ()
    } onExit: {
        let _ = tasks.withPool(limit: 4) { 1 }
    }
}
"#,
        "spawn",
    );

    assert_reject(
        r#"
import time
func bad(_ s: Stream<Int>) {
    scoped {
        ()
    } onExit: {
        let _ = s.batched(size: 4, flushAfter: time.Duration.milliseconds(10))
    }
}
"#,
        "park",
    );
}

#[test]
fn auto_import_suggestions_for_pool_and_worklist() {
    assert_reject(
        r#"
func bad() {
    let _ = withPool(limit: 4) { 1 }
}
"#,
        "import tasks",
    );
    assert_reject(
        r#"
func bad() {
    let _ = worklist(seeds: [1]) { x, _ in x }
}
"#,
        "import streams",
    );
    assert_reject(
        r#"
func bad(_ p: Pool) {
    let _ = p
}
"#,
        "import tasks",
    );
    assert_reject(
        r#"
func bad(_ f: Feeder<Int>) {
    let _ = f
}
"#,
        "import streams",
    );
}
