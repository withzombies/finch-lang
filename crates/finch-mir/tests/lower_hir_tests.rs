//! Comprehensive end-to-end TDD integration tests for HIR -> Monomorphized MIR lowering
//! (`finch_sema::check_source` / `check_package` -> `finch_mir::lower_typed_package` -> `verify_module`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use finch_mir::{LowerOptions, MirModule, format_module, lower_typed_package, verify_module};
use finch_sema::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ModuleInput, PackageInput,
    SemaConfig, Ty, check_package, check_source,
};

fn lower_ok(source: &str) -> (MirModule, String) {
    lower_with_opts(source, LowerOptions::default())
}

fn lower_with_opts(source: &str, opts: LowerOptions) -> (MirModule, String) {
    let sema = check_source("test.finch", source);
    assert!(
        sema.is_ok(),
        "expected valid Finch program, got sema diagnostics:\n{:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &opts)
        .unwrap_or_else(|bag| panic!("HIR -> MIR lowering failed:\n{:?}", bag.diagnostics()));
    verify_module(&module).unwrap_or_else(|errs| {
        panic!(
            "MIR verification failed:\n{errs:#?}\n\nMIR:\n{}",
            format_module(&module)
        )
    });
    let dump = format_module(&module);
    (module, dump)
}

// ---------------------------------------------------------------------------
// 1. Milestone 1 & Core Arithmetic
// ---------------------------------------------------------------------------

#[test]
fn t01_hello_42_milestone1_lowers_and_verifies() {
    let src = r#"
func add(_ a: Int, _ b: Int) -> Int {
    a + b
}

func main() {
    let answer = add(19, 23)
    print(answer)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(m.entry_fn.is_some(), "entry_fn must be set for main");
    assert!(
        dump.contains("fn finch_main("),
        "expected finch_main:\n{dump}"
    );
    assert!(
        dump.contains("rt_print_i64"),
        "expected rt_print_i64:\n{dump}"
    );
}

#[test]
fn t02_checked_and_wrapping_arithmetic_and_numeric_casts() {
    let src = r#"
func math(_ a: Int, _ b: Int) -> Int {
    let c1 = a + b
    let c2 = c1 - b
    let c3 = c2 * 2
    let c4 = c3 / 2
    let c5 = c4 % 7
    let w1 = a &+ b
    let w2 = w1 &- b
    let w3 = w2 &* 3
    return w3 + c5
}

func main() {
    print(math(10, 5))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(dump.contains("&+"), "expected wrapping add:\n{dump}");
    assert!(dump.contains("&-"), "expected wrapping sub:\n{dump}");
    assert!(dump.contains("&*"), "expected wrapping mul:\n{dump}");
}

#[test]
fn t03_checked_and_saturating_int_methods_never_trap_on_overflow() {
    let src = r#"
func main() {
    let a = 100.checkedAdd(200)
    let b = 100.checkedSubtract(50)
    let c = 100.checkedMultiply(3)
    let d = 100.saturatingAdd(200)
    let e = 100.saturatingSubtract(50)
    let f = (-100).saturatingMultiply(-1)
    print(d + e + f)
    if let x = a { print(x) }
    if let y = b { print(y) }
    if let z = c { print(z) }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("Optional<Int>"),
        "expected Optional<Int>:\n{dump}"
    );
    assert!(
        dump.contains("&+"),
        "expected wrapping add inside checked/sat:\n{dump}"
    );
    assert!(
        dump.contains("&*"),
        "expected wrapping mul inside checked/sat:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 2. Structs, Copy Snapshots, Explicit Inits, Computed Properties
// ---------------------------------------------------------------------------

#[test]
fn t04_struct_memberwise_init_defaults_and_copy_snapshot_order() {
    let src = r#"
struct Point {
    let x: Int
    let y: Int = 10
}

func main() {
    var p = Point(x: 3)
    p = p.copy(x: p.y, y: p.x)
    print(p.x + p.y)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.structs.iter().any(|s| s.name == "Point"),
        "expected Point struct def"
    );
    assert!(
        dump.contains("copy_snap"),
        "expected copy receiver snapshot temp:\n{dump}"
    );
}

#[test]
fn t05_explicit_struct_and_class_init_with_field_defaults() {
    let src = r#"
struct Counter {
    let start: Int = 1
    let step: Int
}

impl Counter {
    init(step: Int) {
        self.step = step
    }
    func next() -> Int {
        self.start + self.step
    }
}

class Boxed {
    var value: Int = 5
    var tag: String
}

impl Boxed {
    init(tag: String) {
        self.tag = tag
    }
}

func main() {
    let c = Counter(step: 4)
    let b = Boxed(tag: "ok")
    b.value = c.next()
    print(b.value)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(m.structs.iter().any(|s| s.name == "Counter"));
    assert!(m.classes.iter().any(|c| c.name == "Boxed"));
    assert!(
        dump.contains("AllocClass"),
        "expected AllocClass for Boxed:\n{dump}"
    );
}

#[test]
fn t06_computed_properties_on_struct_and_class() {
    let src = r#"
struct Rect {
    let w: Int
    let h: Int
    var area: Int {
        self.w * self.h
    }
}

func main() {
    let r = Rect(w: 6, h: 7)
    print(r.area)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("get_area"),
        "expected computed prop getter:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 3. Generics, Traits, Default Bodies, Associated Types, Existentials
// ---------------------------------------------------------------------------

#[test]
fn t07_generic_functions_and_generic_structs_monomorphize_per_instantiation() {
    let src = r#"
struct Pair<A, B> {
    let first: A
    let second: B
}

func identity<T>(_ x: T) -> T {
    x
}

func main() {
    let p1 = Pair<Int, Bool>(first: identity(10), second: identity(true))
    let p2 = Pair<String, Int>(first: identity("hi"), second: identity(20))
    print(p1.first + p2.second)
}
"#;
    let (m, dump) = lower_ok(src);
    let pair_defs: Vec<_> = m
        .structs
        .iter()
        .filter(|s| s.name.starts_with("Pair<"))
        .collect();
    assert!(
        pair_defs.len() >= 2,
        "expected 2 monomorphized Pair<...> defs, got {pair_defs:?}\n{dump}"
    );
}

#[test]
fn t08_handwritten_trait_impl_default_body_and_associated_type() {
    let src = r#"
trait Describable {
    func label() -> String
    func tagged() -> String {
        "[" + self.label() + "]"
    }
}

struct Item {
    let name: String
}

impl Describable for Item {
    func label() -> String {
        self.name
    }
}

func show<T: Describable>(_ x: T) -> String {
    x.tagged()
}

func main() {
    let s = show(Item(name: "apple"))
    print(s)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("tagged"),
        "expected default trait method `tagged`:\n{dump}"
    );
    assert!(
        dump.contains("label"),
        "expected impl method `label`:\n{dump}"
    );
}

#[test]
fn t09_synthesized_equatable_hashable_debug_on_struct_and_enum() {
    let src = r#"
struct User: Equatable, Hashable, Debug {
    let id: Int
    let name: String
}

enum Status: Equatable, Debug {
    case ready
    case code(Int)
}

func main() {
    let a = User(id: 1, name: "Ada")
    let b = User(id: 1, name: "Ada")
    let eq = a == b
    print(eq)
    print(a.debugDescription())
    let s1 = Status.code(200)
    let s2 = Status.ready
    print(s1 == s2)
    print(s1.debugDescription())
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("synth$User$Equatable"),
        "expected synth Equatable:\n{dump}"
    );
    assert!(
        dump.contains("synth$User$Debug"),
        "expected synth Debug:\n{dump}"
    );
    assert!(
        dump.contains("synth$Status$Debug"),
        "expected synth Status Debug:\n{dump}"
    );
}

#[test]
fn t10_synthesized_encode_decode_json_codecs() {
    let src = r#"
import json
import codec

struct Config: Encode, Decode {
    let host: String
    let port: Int
}

func main() {
    let cfg = Config(host: "localhost", port: 8080)
    let j = json.encode(cfg)
    let q = json.quote("hello")
    let t = codec.encodeWithJsonWriter(cfg)
    let n = json.decodeInt("42")
    let nested: Int?? = nil
    let j2 = json.encode(nested)
    print(q)
    match j {
        case .ok(let s) => print(s)
        case .err(_) => print("err")
    }
    match t {
        case .ok(let s) => print(s)
        case .err(_) => print("err")
    }
    match n {
        case .ok(let v) => print(v)
        case .err(_) => print("err")
    }
    match j2 {
        case .ok(let s) => print(s)
        case .err(_) => print("ambiguous")
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_codec_enc_new") && dump.contains("rt_codec_parse_json"),
        "expected trait-dispatched JSON runtime codec calls:\n{dump}"
    );
    assert!(
        dump.contains("ambiguousNull"),
        "expected nested optional ambiguousNull handling:\n{dump}"
    );
}

#[test]
fn t11_existential_boxing_and_witness_table_dispatch() {
    let src = r#"
trait Greeter {
    func greet() -> String
}

struct Robot {
    let id: Int
}

impl Greeter for Robot {
    func greet() -> String {
        "beep"
    }
}

func run(_ g: any Greeter) -> String {
    g.greet()
}

func main() {
    let g: any Greeter = Robot(id: 7)
    print(run(g))
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        !m.witness_tables.is_empty(),
        "expected WitnessTableDef for Robot: Greeter:\n{dump}"
    );
    assert!(
        dump.contains("BoxExistential"),
        "expected BoxExistential:\n{dump}"
    );
    assert!(dump.contains("witness"), "expected witness call:\n{dump}");
}

// ---------------------------------------------------------------------------
// 4. Classes, Drop, Weak Var, Cycles
// ---------------------------------------------------------------------------

#[test]
fn t12_class_drop_weak_var_and_cycle_flags() {
    let src = r#"
class Resource {
    var active: Bool
}

impl Drop for Resource {
    func drop() {
        self.active = false
    }
}

class Node {
    var next: Node?
    weak var parent: Node?
}

func main() {
    let r = Resource(active: true)
    let a = Node(next: nil, parent: nil)
    let b = Node(next: .some(a), parent: .some(a))
    a.next = .some(b)
    if let p = b.parent {
        let _ = p
    }
    let _ = r
}
"#;
    let (m, dump) = lower_ok(src);
    let res_cls = m
        .classes
        .iter()
        .find(|c| c.name == "Resource")
        .expect("Resource class");
    assert!(res_cls.has_drop, "Resource must have has_drop=true");
    assert!(
        res_cls.drop_fn.is_some(),
        "Resource must link Drop.drop FuncId"
    );

    let node_cls = m
        .classes
        .iter()
        .find(|c| c.name == "Node")
        .expect("Node class");
    assert!(node_cls.can_cycle, "Node must have can_cycle=true");
    assert!(
        node_cls
            .fields
            .iter()
            .any(|f| f.name == "parent" && f.is_weak),
        "Node.parent must be weak"
    );
    assert!(
        dump.contains("WeakLoad"),
        "expected WeakLoad for weak read:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 5. Control Flow, Tuple Swap, Pattern Matching
// ---------------------------------------------------------------------------

#[test]
fn t13_if_guard_while_break_continue() {
    let src = r#"
func countUp(_ limit: Int?) -> Int {
    guard let n = limit else {
        return 0
    }
    var i = 0
    var sum = 0
    while i < n {
        i += 1
        if i == 3 {
            continue
        }
        if i > 6 {
            break
        }
        sum += i
    }
    return sum
}

func main() {
    print(countUp(.some(10)))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("PollCheck;"),
        "while loop must emit PollCheck:\n{dump}"
    );
}

#[test]
fn t14_tuple_destructuring_swap_and_compound_assignments() {
    let src = r#"
func swapTest(_ x: Int, _ y: Int) -> Int {
    var (a, b) = (x, y)
    (a, b) = (b, a)
    a += 10
    b -= 2
    return a * 100 + b
}

func main() {
    print(swapTest(3, 7))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("swap_rhs"),
        "expected tuple swap temp:\n{dump}"
    );
}

#[test]
fn t15_nested_pattern_matching_with_guards_and_or_patterns() {
    let src = r#"
enum Packet {
    case ping
    case data(Int, String)
    case err(Int)
}

func classify(_ p: Packet) -> Int {
    match p {
        case .ping => 0
        case .data(let n, _) if n > 10 => n
        case .data(let n, _) => n + 1
        case .err(1) | .err(2) => -1
        case .err(let code) => -code
    }
}

func main() {
    print(classify(.data(15, "hi")))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("Discriminant("),
        "expected Discriminant:\n{dump}"
    );
    assert!(dump.contains("switchInt"), "expected switchInt:\n{dump}");
}

#[test]
fn t16_never_zero_variant_enum_in_result() {
    let src = r#"
func infallible() -> Result<Int, Never> {
    .ok(42)
}

func main() {
    let ans: Result<Int, Never> = infallible()
    print(ans.unwrapOr(0))
}
"#;
    let (m, _) = lower_ok(src);
    let never_def = m.enums.iter().find(|e| e.name == "Never");
    assert!(never_def.is_some(), "expected Never enum def in MirModule");
    assert!(
        never_def.unwrap().variants.is_empty(),
        "Never must have 0 variants"
    );
}

// ---------------------------------------------------------------------------
// 6. Optionals (`?.`, `??`, `!`) & Result (`?`, combinators)
// ---------------------------------------------------------------------------

#[test]
fn t17_optional_chaining_lazy_coalesce_and_force_unwrap() {
    let src = r#"
struct Profile {
    let bio: String?
    let age: Int
}

func fallback() -> Int {
    99
}

func main() {
    let p: Profile? = .some(Profile(bio: .some("hello"), age: 30))
    let ageOpt: Int? = p?.age
    let bioOpt: String? = p?.bio
    let age = ageOpt ?? fallback()
    let bio = bioOpt!
    print(age)
    print(bio)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("opt_field"),
        "expected optional chain field lowering:\n{dump}"
    );
    assert!(
        dump.contains("coal_res"),
        "expected lazy ?? lowering:\n{dump}"
    );
    assert!(
        dump.contains("force unwrap of nil"),
        "expected ! force-unwrap trap:\n{dump}"
    );
}

#[test]
fn t18_result_propagate_and_combinators_plus_optional_combinators() {
    let src = r#"
enum MyErr {
    case bad
}

func parse(_ x: Int) -> Result<Int, MyErr> {
    if x < 0 {
        return .err(.bad)
    }
    return .ok(x * 2)
}

func pipeline(_ x: Int) -> Result<Int, MyErr> {
    let a = parse(x)?
    let b = parse(a)?
    return .ok(b + 1)
}

func main() {
    let r = pipeline(5)
        .map { v in v + 10 }
        .andThen { v in parse(v) }
        .unwrapOr(0)
    print(r)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("try_res"),
        "expected ? propagation lowering:\n{dump}"
    );
    assert!(
        dump.contains("res_comb"),
        "expected Result combinator lowering:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 7. Closures (Snapshot, SharedMutableBox, FuncRef & Bound Methods)
// ---------------------------------------------------------------------------

#[test]
fn t19_closures_shared_mutable_box_and_snapshot_captures() {
    let src = r#"
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}

func main() {
    let next = makeCounter()
    let alias = next
    print(next())
    print(alias())
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.classes.iter().any(|c| c.name == "MutableBox"),
        "expected MutableBox class for shared mutable var:\n{dump}"
    );
    assert!(
        dump.contains("AllocClosure"),
        "expected AllocClosure:\n{dump}"
    );
}

#[test]
fn t20_func_ref_and_bound_method_values() {
    let src = r#"
func double(_ x: Int) -> Int {
    x * 2
}

struct Adder {
    let base: Int
}

impl Adder {
    func add(_ x: Int) -> Int {
        self.base + x
    }
}

func apply(_ f: (Int) -> Int, _ v: Int) -> Int {
    f(v)
}

func main() {
    let f = double
    let a = Adder(base: 10)
    let g = a.add
    print(apply(f, 5) + apply(g, 7))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("fnref_wrap"),
        "expected FuncRef wrapper:\n{dump}"
    );
    assert!(
        dump.contains("bound_"),
        "expected bound method wrapper:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 8. For Loops & Cursor SROA (`Range`, `ClosedRange`, `Array`, `String`, Custom `Iterable`)
// ---------------------------------------------------------------------------

#[test]
fn t21_for_range_sroa_eliminates_cursor_alloc_and_preserves_poll() {
    let src = r#"
func sumRange(_ n: Int) -> Int {
    var total = 0
    for i in 0..<n {
        total += i
    }
    for j in 1...5 {
        total += j
    }
    return total
}

func main() {
    print(sumRange(10))
}
"#;
    let (_, opt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: true,
            ..LowerOptions::default()
        },
    );
    assert!(
        !opt_dump.contains("AllocClass RangeCursor")
            && !opt_dump.contains("AllocClass ClosedRangeCursor"),
        "SROA must eliminate RangeCursor heap allocation:\n{opt_dump}"
    );
    assert!(
        !opt_dump.contains("rt_scope_begin"),
        "SROA must elide unused traversal scope:\n{opt_dump}"
    );
    assert!(
        opt_dump.contains("PollCheck;"),
        "back-edge PollCheck must be preserved:\n{opt_dump}"
    );

    // Without optimization, RangeCursor AllocClass remains (baseline path) and
    // `rt_scope_begin` passes its 1-arg `const null` parent pointer matching `finch-rt`.
    let (_, unopt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        unopt_dump.contains("AllocClass RangeCursor"),
        "unoptimized path should keep RangeCursor AllocClass:\n{unopt_dump}"
    );
    assert!(
        unopt_dump.contains("rt_scope_begin(const null)"),
        "unoptimized range loop must pass 1-arg parent pointer to rt_scope_begin:\n{unopt_dump}"
    );
    assert!(
        !unopt_dump.contains("rt_scope_begin()"),
        "rt_scope_begin must never be called with 0 args:\n{unopt_dump}"
    );
}

#[test]
fn t22_for_array_sroa_eliminates_cursor_alloc_and_preserves_snapshot_arc() {
    let src = r#"
func sumArray(_ items: [Int]) -> Int {
    var total = 0
    for x in items {
        total += x
    }
    return total
}

func main() {
    let nums = [1, 2, 3, 4]
    print(sumArray(nums))
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        !dump.contains("AllocClass ArrayCursor"),
        "SROA must eliminate ArrayCursor heap allocation:\n{dump}"
    );
    assert!(
        dump.contains("PollCheck;"),
        "Array loop must preserve back-edge PollCheck:\n{dump}"
    );
    assert!(
        dump.contains("RcDec("),
        "Array snapshot ARC release must be preserved:\n{dump}"
    );

    let (_, unopt_dump) = lower_with_opts(
        src,
        LowerOptions {
            optimize: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        unopt_dump.contains("rt_scope_begin(const null)"),
        "unoptimized array loop must pass 1-arg parent pointer to rt_scope_begin:\n{unopt_dump}"
    );
    assert!(
        !unopt_dump.contains("rt_scope_begin()"),
        "rt_scope_begin must never be called with 0 args:\n{unopt_dump}"
    );
}

#[test]
fn t23_for_string_graphemes_and_custom_iterable_cursor() {
    let src = r#"
class StepCursor {
    var cur: Int
    let limit: Int
}

impl Cursor for StepCursor {
    func next() -> Int? {
        if self.cur >= self.limit {
            return nil
        }
        let v = self.cur
        self.cur += 1
        return .some(v)
    }
}

struct CounterSeq {
    let limit: Int
}

impl Iterable for CounterSeq {
    func cursor(in scope: Scope) -> StepCursor {
        StepCursor(cur: 0, limit: self.limit)
    }
}

func main() {
    var clusters = 0
    for ch in "hello" {
        let _ = ch
        clusters += 1
    }
    var sum = 0
    for n in CounterSeq(limit: 4) {
        sum += n
    }
    print(clusters + sum)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_string_cluster_count"),
        "String for-loop must iterate grapheme clusters:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "Custom Iterable for-loop must drain traversal scope:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 9. Concurrency: `par let`, `par let ...?`, `withScope`, `scoped`, indirect `scoped`
// ---------------------------------------------------------------------------

#[test]
fn t24_par_let_plain_and_propagating_with_immediate_signal_err() {
    let src = r#"
enum FetchErr {
    case failed
}

func fetchA(_ x: Int) -> Result<Int, FetchErr> {
    .ok(x + 1)
}

func fetchB(_ y: Int) -> Int {
    y * 2
}

func load(_ n: Int) -> Result<Int, FetchErr> {
    par let a = fetchA(n)?
    par let b = fetchB(n)
    return .ok(a + b)
}

func main() {
    match load(10) {
        case .ok(let v) => print(v)
        case .err(_) => print(-1)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("par_thunk_"),
        "expected par let child thunk:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_signal_err"),
        "par let ...? must signal err inside child thunk:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected rt_scope_spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_task_join"),
        "expected lazy rt_task_join:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected scope drain:\n{dump}"
    );
}

#[test]
fn t25_with_scope_and_spawn_drains_children() {
    let src = r#"
func main() {
    let v: Int = withScope { scope in
        scope.spawn {
            print(1)
        }
        return 2
    }
    print(v)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_scope_begin"),
        "expected rt_scope_begin:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected rt_scope_spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_cancel"),
        "expected rt_scope_cancel:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected rt_scope_drain:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_end"),
        "expected rt_scope_end:\n{dump}"
    );
}

#[test]
fn t26_scoped_direct_acquire_and_indirect_funcref_arm_before_poll() {
    let src = r#"
func acquireToken() -> Int {
    42
}

func releaseToken(_ tok: Int) {
    let _ = tok
}

func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ print(1) }, { releaseToken(1) })
}

func main() {
    let a = scoped {
        10
    } onExit: {
        releaseToken(0)
    }

    let b = scoped(acquire: { acquireToken() }) { tok in
        tok + 1
    } onExit: { tok in
        releaseToken(tok)
    }

    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
    print(a + b)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        dump.contains("ArmExitAction("),
        "expected ArmExitAction:\n{dump}"
    );
    assert!(
        dump.contains("ConsumeExitAction("),
        "expected ConsumeExitAction:\n{dump}"
    );
    assert!(
        dump.contains("SetCancelMask(true)"),
        "expected masked onExit:\n{dump}"
    );
    assert!(
        dump.contains("$scoped_indirect_"),
        "indirect scoped FuncRef must keep scoped cleanup on its callable entry:\n{dump}"
    );
    // Every `MirCallee::Closure` call (including masked `onExit:` and `$scoped_indirect_*`)
    // MUST carry `err.is_some() || cancel.is_some()` so Cranelift emits `FuncAbiMode::ThreeExit`!
    for func in &m.functions {
        for blk in &func.blocks {
            if let Some(term) = &blk.terminator
                && let finch_mir::TerminatorKind::Call {
                    callee: finch_mir::MirCallee::Closure(_),
                    err,
                    cancel,
                    ..
                } = &term.kind
            {
                assert!(
                    err.is_some() || cancel.is_some(),
                    "Closure call in `{}` at {} must use ThreeExit ABI (err or cancel edge required):\n{dump}",
                    func.symbol,
                    blk.id
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 10. `assert` (debug_assertions on/off), `precondition`, `@Test` + `#expect`
// ---------------------------------------------------------------------------

#[test]
fn t27_assert_evaluates_arg_even_when_debug_assertions_disabled() {
    let src = r#"
func checkFlag() -> Bool {
    print(1)
    return true
}

func main() {
    assert(checkFlag())
    precondition(true)
}
"#;
    let (_, dbg_dump) = lower_with_opts(
        src,
        LowerOptions {
            debug_assertions: true,
            ..LowerOptions::default()
        },
    );
    assert!(
        dbg_dump.contains("rt_assert_fail"),
        "debug mode must emit rt_assert_fail:\n{dbg_dump}"
    );
    assert!(
        dbg_dump.contains("rt_precondition_fail"),
        "precondition must always emit rt_precondition_fail:\n{dbg_dump}"
    );

    let (_, rel_dump) = lower_with_opts(
        src,
        LowerOptions {
            debug_assertions: false,
            ..LowerOptions::default()
        },
    );
    assert!(
        !rel_dump.contains("rt_assert_fail"),
        "release mode must omit rt_assert_fail:\n{rel_dump}"
    );
    assert!(
        rel_dump.contains("checkFlag"),
        "assert must STILL evaluate its argument in release mode:\n{rel_dump}"
    );
    assert!(
        rel_dump.contains("rt_precondition_fail"),
        "precondition must still check in release mode:\n{rel_dump}"
    );
}

#[test]
fn t28_test_mode_generates_finch_main_harness_with_expect() {
    let src = r#"
@Test
func testAddition() {
    let x = 2 + 2
    #expect(x == 4)
}

@Test
func testStrings() {
    let s = "hi" + "!"
    #expect(s == "hi!")
}
"#;
    let (m, dump) = lower_with_opts(
        src,
        LowerOptions {
            test_mode: true,
            ..LowerOptions::default()
        },
    );
    assert!(m.entry_fn.is_some(), "test harness must set entry_fn");
    assert!(
        dump.contains("fn finch_main("),
        "expected synthesized finch_main:\n{dump}"
    );
    assert!(
        dump.contains("testAddition"),
        "harness must call testAddition:\n{dump}"
    );
    assert!(
        dump.contains("testStrings"),
        "harness must call testStrings:\n{dump}"
    );
    assert!(
        dump.contains("rt_assert_fail"),
        "#expect must call rt_assert_fail:\n{dump}"
    );
    assert!(
        dump.contains("#expect(x == 4)"),
        "#expect must embed source text:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 11. Module State (`Atomic`, `Service`), Strings, Collections, Sync, Tasks
// ---------------------------------------------------------------------------

#[test]
fn t29_module_let_atomic_and_service() {
    let src = r#"
import sync

let hits = Atomic(0)
let limit = 100

func main() {
    let n1 = hits.add(1)
    let prev = hits.fetchAdd(2)
    let cur = hits.read()
    print(n1 + prev + cur + limit)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_atomic_new"),
        "expected rt_atomic_new:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_add"),
        "expected rt_atomic_add:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_fetch_add"),
        "expected rt_atomic_fetch_add:\n{dump}"
    );
    assert!(
        dump.contains("rt_atomic_read"),
        "expected rt_atomic_read:\n{dump}"
    );
}

#[test]
fn t30_string_interpolation_utf8_clusters_normalize_slice() {
    let src = r#"
func main() {
    let name = "Finch"
    let n = 42
    let msg = "Hello, \(name)! answer=\(n)"
    let c = msg.count
    let b = msg.utf8.count
    let p = msg.prefix(5)
    let norm = msg.normalized(.nfc)
    let sl = msg.slice(utf8: 0..<5)
    print(c + b)
    print(p)
    print(norm)
    if let s = sl {
        print(s)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_string_from_i64"),
        "expected interpolation i64 conv:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_concat"),
        "expected string concat:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_cluster_count"),
        "expected cluster count:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_byte_len"),
        "expected utf8 byte len:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_prefix"),
        "expected prefix:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_normalize"),
        "expected normalize:\n{dump}"
    );
    assert!(
        dump.contains("rt_string_slice_utf8"),
        "expected slice_utf8:\n{dump}"
    );
}

#[test]
fn t31_array_dict_set_operations_and_par_map() {
    let src = r#"
func main() {
    var nums = [1, 2, 3]
    nums[0] = 10
    let more = nums.appending(4)
    let doubled = more.map { x in x * 2 }
    let has4 = doubled.contains(4)
    let hasBig = doubled.contains(where: { x in x > 10 })
    let mapped = nums.parMap(limit: 2) { x in x + 1 }
    var dict: [String: Int] = ["a": 1]
    dict["b"] = 2
    let dict2 = dict.removing("a")
    print(doubled.count + mapped.count + dict2.count)
    print(has4)
    print(hasBig)
}
"#;
    let (m, dump) = lower_ok(src);
    // Array subscript writes lower to `Place::index` assignment so `finch-codegen` passes
    // `&val_tmp` to `rt_array_set` and handles CoW write-back safely!
    let has_index_assign = m.functions.iter().any(|f| {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| {
                matches!(
                    &s.kind,
                    finch_mir::StatementKind::Assign { dest, .. }
                        if dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::Index(_)))
                )
            })
        })
    });
    assert!(
        has_index_assign,
        "expected Place::index assignment for `nums[0] = 10`:\n{dump}"
    );
    assert!(
        !dump.contains("runtime::rt_array_set("),
        "must not emit raw scalar call to rt_array_set:\n{dump}"
    );
    assert!(
        dump.contains("rt_array_push"),
        "expected rt_array_push:\n{dump}"
    );
    assert!(
        dump.contains("rt_dict_insert"),
        "expected rt_dict_insert:\n{dump}"
    );
    assert!(
        dump.contains("rt_dict_remove"),
        "expected rt_dict_remove:\n{dump}"
    );
    assert!(
        dump.contains("rt_array_par_map"),
        "parMap must lower to rt_array_par_map:\n{dump}"
    );
}

#[test]
fn t32_mutex_with_locks_and_semaphore() {
    let src = r#"
import sync

func main() {
    let m1 = Mutex(10)
    let v = m1.read()
    let old = m1.update { x in x + 1 }
    let reply = m1.withLock { x in (x + 2, x) }
    let sem = Semaphore(2)
    let got = sem.withPermit { 7 }
    let attempt = sem.tryAcquire()
    match attempt {
        case .granted => sem.release()
        case .busy => print(0)
    }
    print(v + old + reply + got)
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_mutex_lock"),
        "expected rt_mutex_lock:\n{dump}"
    );
    assert!(
        dump.contains("rt_mutex_unlock"),
        "expected rt_mutex_unlock:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_acquire"),
        "expected rt_semaphore_acquire:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_try_acquire"),
        "expected rt_semaphore_try_acquire:\n{dump}"
    );
    assert!(
        dump.contains("rt_semaphore_release"),
        "expected rt_semaphore_release:\n{dump}"
    );
    assert!(
        dump.contains("ArmExitAction("),
        "mutex/semaphore must arm scoped exit action:\n{dump}"
    );
}

#[test]
fn t33_tasks_sleep_yield_and_with_timeout() {
    let src = r#"
import tasks

enum WorkErr {
    case boom
}

func work() -> Result<Int, WorkErr> {
    tasks.sleep(milliseconds: 5)
    return .ok(123)
}

func main() {
    let res = tasks.withTimeout(milliseconds: 100) {
        work()
    }
    match res {
        case .ok(let v) => print(v)
        case .err(_) => print(0)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_sleep_ms"),
        "expected rt_sleep_ms:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_with_timeout"),
        "expected rt_scope_with_timeout:\n{dump}"
    );
}

// ---------------------------------------------------------------------------
// 12. Multi-Module Packages & External Rust FFI Calls
// ---------------------------------------------------------------------------

#[test]
fn t34_multi_module_package_lowering() {
    let input = PackageInput {
        package_name: "multi_app".to_string(),
        root_module_name: "app".to_string(),
        modules: vec![
            ModuleInput {
                name: "math".to_string(),
                package_name: None,
                files: vec![(
                    "math/ops.finch".to_string(),
                    r#"
pub struct Vec2 {
    pub let x: Int
    pub let y: Int
}

pub func dot(_ a: Vec2, _ b: Vec2) -> Int {
    a.x * b.x + a.y * b.y
}
"#
                    .to_string(),
                )],
            },
            ModuleInput {
                name: "app".to_string(),
                package_name: None,
                files: vec![(
                    "app/main.finch".to_string(),
                    r#"
import math

func main() {
    let a = math.Vec2(x: 2, y: 3)
    let b = math.Vec2(x: 4, y: 5)
    print(math.dot(a, b))
}
"#
                    .to_string(),
                )],
            },
        ],
        external_modules: Vec::new(),
    };

    let sema = check_package(&input, SemaConfig::default());
    assert!(
        sema.is_ok(),
        "sema errors: {:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect("multi-module lowering must succeed");
    verify_module(&module).expect("multi-module MIR must verify");
    let dump = format_module(&module);
    assert!(
        dump.contains("fn finch_main("),
        "expected finch_main:\n{dump}"
    );
    assert!(dump.contains("dot"), "expected imported math.dot:\n{dump}");
}

#[test]
fn t35_external_rust_ffi_call_with_buffer_pinning() {
    let input = PackageInput {
        package_name: "ffi_app".to_string(),
        root_module_name: "app".to_string(),
        modules: vec![ModuleInput {
            name: "app".to_string(),
            package_name: None,
            files: vec![(
                "app/main.finch".to_string(),
                r#"
import stats

func main() {
    let n = stats.hashLen("payload")
    print(n)
}
"#
                .to_string(),
            )],
        }],
        external_modules: vec![ExternalModuleSummary {
            package_name: "stats".to_string(),
            module_name: "stats".to_string(),
            is_rust_binding: true,
            types: Vec::new(),
            traits: Vec::new(),
            unselected_hints: Vec::new(),
            functions: vec![ExternalFuncSummary {
                name: "hashLen".to_string(),
                owner_type: None,
                is_static: false,
                params: vec![ExternalParamSummary {
                    external_label: None,
                    internal_name: "s".to_string(),
                    ty: Ty::String,
                    is_sending: false,
                    has_default: false,
                }],
                ret_ty: Ty::int(),
                ret_sending: false,
                c_symbol: Some("finch_ffi_stats_hash_len".to_string()),
                is_blocking: false,
                is_audited_exit_safe: true,
                callback_summaries: Vec::new(),
                exit_summary: None,
            }],
        }],
    };

    let sema = check_package(&input, SemaConfig::default());
    assert!(
        sema.is_ok(),
        "sema errors: {:?}",
        sema.diagnostics.diagnostics()
    );
    let module = lower_typed_package(&sema.package, &LowerOptions::default())
        .expect("FFI lowering must succeed");
    verify_module(&module).expect("FFI MIR must verify");
    let dump = format_module(&module);
    assert!(
        dump.contains("finch_ffi_stats_hash_len"),
        "expected foreign C symbol:\n{dump}"
    );
    assert!(
        dump.contains("rt_buffer_borrow_pin"),
        "expected buffer pin before FFI:\n{dump}"
    );
    assert!(
        dump.contains("rt_buffer_borrow_unpin"),
        "expected buffer unpin after FFI:\n{dump}"
    );
}

#[test]
fn t36_service_serve_and_call_with_handoff() {
    let src = r#"
import sync

class CounterState {
    var value: Int
}

let counter = Service<CounterState>()

func initCounter() -> Result<CounterState, Never> {
    .ok(CounterState(value: 10))
}

func runService(_ scope: Scope) -> Result<Void, StartupError<Never>> {
    scope.serve(counter) { initCounter() }?
    let reply: Result<Int, ServiceError> = counter.call { state in
        state.value
    }
    match reply {
        case .ok(let v) => print(v)
        case .err(_) => print(-1)
    }
    return .ok(())
}

func main() {
    let _: Result<Void, StartupError<Never>> = withScope { scope in
        runService(scope)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_service_new"),
        "expected rt_service_new:\n{dump}"
    );
    assert!(
        dump.contains("rt_service_serve"),
        "expected rt_service_serve:\n{dump}"
    );
    assert!(
        dump.contains("rt_service_call"),
        "expected rt_service_call:\n{dump}"
    );
}

#[test]
fn t37_optional_chain_method_call_and_short_circuit_logic() {
    let src = r#"
struct Greeter {
    let prefix: String
}

impl Greeter {
    func greet(_ who: String) -> String {
        self.prefix + who
    }
}

func sideEffect() -> String {
    print(99)
    return "world"
}

func main() {
    let g: Greeter? = nil
    let msg: String? = g?.greet(sideEffect())
    let ok = false && (1 == 1)
    let ok2 = true || (1 == 2)
    print(ok)
    print(ok2)
    if let s = msg {
        print(s)
    }
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("opt_call_res"),
        "expected optional chain call:\n{dump}"
    );
    assert!(
        dump.contains("logic"),
        "expected short-circuit &&/||:\n{dump}"
    );
}

#[test]
fn t38_par_let_captured_by_closure_forces_join_before_escape() {
    let src = r#"
func compute(_ x: Int) -> Int {
    x * 3
}

func makeReader(_ x: Int) -> () -> Int {
    par let val = compute(x)
    return {
        val
    }
}

func main() {
    let f = makeReader(14)
    print(f())
}
"#;
    let (_, dump) = lower_ok(src);
    assert!(
        dump.contains("rt_scope_spawn"),
        "expected par let spawn:\n{dump}"
    );
    assert!(
        dump.contains("rt_task_join"),
        "expected forced par let join:\n{dump}"
    );
    assert!(
        dump.contains("AllocClosure"),
        "expected closure allocation:\n{dump}"
    );
    assert!(
        dump.contains("rt_scope_drain"),
        "expected scope drain before return:\n{dump}"
    );
}

#[test]
fn t39_library_module_without_main_lowers_all_concrete_functions() {
    let src = r#"
pub func square(_ x: Int) -> Int {
    x * x
}

pub func cube(_ x: Int) -> Int {
    x * square(x)
}
"#;
    let (m, dump) = lower_ok(src);
    assert!(
        m.entry_fn.is_none(),
        "library without main has entry_fn=None"
    );
    assert!(dump.contains("square"), "expected square:\n{dump}");
    assert!(dump.contains("cube"), "expected cube:\n{dump}");
}

#[test]
fn t40_projected_class_array_index_assign_and_closure_abi_invariant() {
    let src = r#"
class Bucket {
    var items: [String]
}

func main() {
    let b = Bucket(items: ["a", "b"])
    b.items[0] = "updated"
    print(b.items[0])
}
"#;
    let (m, dump) = lower_ok(src);
    let has_class_index_assign = m.functions.iter().any(|f| {
        f.blocks.iter().any(|blk| {
            blk.statements.iter().any(|s| {
                matches!(
                    &s.kind,
                    finch_mir::StatementKind::Assign { dest, .. }
                        if dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::ClassField(_)))
                            && dest.projections.iter().any(|p| matches!(p, finch_mir::Projection::Index(_)))
                )
            })
        })
    });
    assert!(
        has_class_index_assign,
        "expected ClassField + Index place assignment for `b.items[0] = \"updated\"`:\n{dump}"
    );
    assert!(
        !dump.contains("runtime::rt_array_set("),
        "projected array index write must not call raw rt_array_set:\n{dump}"
    );
}

#[test]
fn t41_rt_batt_intrinsics_lower_to_exact_runtime_symbols() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "stdlib/crypto/crypto.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let r1 = __rt_random_bytes(16)
    let r2 = __rt_hash_hmac(0, b, b)
    let r3 = __rt_hkdf_sha256(b, b, b, 32)
    let r4 = __rt_aead_seal(0, b, b, b, b)
    let r5 = __rt_aead_open(0, b, b, b, r4)
    let r6 = __rt_ed25519_pubkey(b)
    let r7 = __rt_ed25519_sign(b, b)
    let v1 = __rt_ed25519_verify(r6, b, r7)
    let r8 = __rt_x25519_pubkey(b)
    let r9 = __rt_x25519_dh(b, r8)
    let r10 = __rt_argon2id_hash(b, b, 1024, 1, 1)
    let v2 = __rt_argon2id_verify(b, "phc")
    let _ = (r1, r2, r3, r5, r9, r10, v1, v2)
}
"#,
            &[
                "runtime::rt_batt_crypto_random_bytes",
                "runtime::rt_batt_hash_hmac",
                "runtime::rt_batt_crypto_hkdf_sha256",
                "runtime::rt_batt_crypto_aead_seal",
                "runtime::rt_batt_crypto_aead_open",
                "runtime::rt_batt_crypto_ed25519_pubkey",
                "runtime::rt_batt_crypto_ed25519_sign",
                "runtime::rt_batt_crypto_ed25519_verify",
                "runtime::rt_batt_crypto_x25519_pubkey",
                "runtime::rt_batt_crypto_x25519_dh",
                "runtime::rt_batt_crypto_argon2id_hash",
                "runtime::rt_batt_crypto_argon2id_verify",
            ],
        ),
        (
            "stdlib/hash/hash.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let d = __rt_hash_digest(0, b)
    let m = __rt_hash_hmac(0, d, b)
    let _ = m
}
"#,
            &["runtime::rt_batt_hash_digest", "runtime::rt_batt_hash_hmac"],
        ),
        (
            "stdlib/compress/compress.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let c = __rt_compress(0, 6, b)
    let u = __rt_decompress(0, 1024, c)
    let _ = u
}
"#,
            &["runtime::rt_batt_compress", "runtime::rt_batt_decompress"],
        ),
        (
            "stdlib/regex/regex.finch",
            r#"
func main() {
    let v = __rt_regex_validate("[a-z]+", 0)
    let m = __rt_regex_is_match("[a-z]+", 0, "abc")
    let fa = __rt_regex_find_all("[a-z]+", 0, "abc", 10)
    let cap = __rt_regex_captures("([a-z]+)", 0, "abc")
    let rep = __rt_regex_replace("[a-z]+", 0, "abc", "X", 0)
    let sp = __rt_regex_split(",", 0, "a,b", 0)
    let _ = (v, m, fa, cap, rep, sp)
}
"#,
            &[
                "runtime::rt_batt_regex_validate",
                "runtime::rt_batt_regex_is_match",
                "runtime::rt_batt_regex_find_all",
                "runtime::rt_batt_regex_captures",
                "runtime::rt_batt_regex_replace",
                "runtime::rt_batt_regex_split",
            ],
        ),
        (
            "stdlib/fs/fs.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let r = __rt_fs_op(1, "/tmp/a", "", b, 0)
    let _ = r
}
"#,
            &["runtime::rt_batt_fs_op"],
        ),
        (
            "stdlib/tempfile/tempfile.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let r = __rt_fs_op(14, "", "tmp-", b, 0)
    let _ = r
}
"#,
            &["runtime::rt_batt_fs_op"],
        ),
        (
            "stdlib/watch/watch.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let r = __rt_watch_poll(b, 50)
    let _ = r
}
"#,
            &["runtime::rt_batt_watch_poll"],
        ),
        (
            "stdlib/datetime/datetime.finch",
            r#"
func main() {
    let now = __rt_datetime_now_utc()
    let tz = __rt_datetime_tz_info(0, "UTC")
    let _ = (now, tz)
}
"#,
            &[
                "runtime::rt_batt_datetime_now_utc",
                "runtime::rt_batt_datetime_tz_info",
            ],
        ),
        (
            "stdlib/sqlite/sqlite.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let o = __rt_sqlite_open(":memory:", 2)
    let q = __rt_sqlite_query(1, "SELECT 1", b)
    let c = __rt_sqlite_close(1)
    let _ = (o, q, c)
}
"#,
            &[
                "runtime::rt_batt_sqlite_open",
                "runtime::rt_batt_sqlite_query",
                "runtime::rt_batt_sqlite_close",
            ],
        ),
        (
            "stdlib/http/http.finch",
            r#"
func main() {
    let b: [UInt8] = []
    let r = __rt_http_exchange("GET", "http://127.0.0.1", b)
    let _ = r
}
"#,
            &["runtime::rt_batt_http_exchange"],
        ),
    ];

    for &(file_name, src, expected_syms) in cases {
        let sema = check_source(file_name, src);
        assert!(
            sema.is_ok(),
            "sema failed for `{file_name}`:\n{:?}",
            sema.diagnostics.diagnostics()
        );
        let module =
            lower_typed_package(&sema.package, &LowerOptions::default()).unwrap_or_else(|bag| {
                panic!(
                    "MIR lowering failed for `{file_name}`: {:?}",
                    bag.diagnostics()
                )
            });
        verify_module(&module)
            .unwrap_or_else(|errs| panic!("MIR verification failed for `{file_name}`: {errs:?}"));
        let dump = format_module(&module);
        for &sym in expected_syms {
            assert!(
                dump.contains(sym),
                "expected `{sym}` in MIR for `{file_name}`:\n{dump}"
            );
        }
    }
}
