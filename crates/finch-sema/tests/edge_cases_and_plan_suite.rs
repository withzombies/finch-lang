//! Additional targeted positive and **Reject** TDD tests mapped directly to
//! historical design archive: `book/plan.md` Milestones 1–5 and remaining edge cases across all 9 sema deliverables.

use finch_sema::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ModuleInput, PackageInput,
    SemaConfig, Ty, check_package, check_source,
};

fn assert_ok(src: &str) {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
}

fn assert_reject(src: &str, expected_substr: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection containing `{expected_substr}`, but program passed!"
    );
    let combined: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let mut s = d.message.clone();
            for l in &d.labels {
                if let Some(m) = &l.message {
                    s.push(' ');
                    s.push_str(m);
                }
            }
            for n in &d.notes {
                s.push(' ');
                s.push_str(n);
            }
            for h in &d.suggestions {
                s.push(' ');
                s.push_str(&h.message);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined
            .to_lowercase()
            .contains(&expected_substr.to_lowercase()),
        "expected diagnostic containing `{expected_substr}`, got:\n{combined}"
    );
}

#[test]
fn par_let_propagation_matching_error_accepted_and_mismatch_rejected() {
    assert_ok(
        r#"
enum CheckoutError { case outOfStock; case invalidCard }
func checkInventory() -> Result<Int, CheckoutError> { .ok(1) }
func validatePayment() -> Result<Int, CheckoutError> { .ok(2) }
func checkout() -> Result<Int, CheckoutError> {
    par let inv = checkInventory()?
    let pay = validatePayment()?
    return .ok(inv + pay)
}
"#,
    );

    assert_reject(
        r#"
enum LookupError { case missing }
enum SocketError { case closed }
func lookup() -> Result<Int, LookupError> { .ok(1) }
func bad() -> Result<Int, SocketError> {
    par let value = lookup()?
    return .ok(value)
}
"#,
        "expected `SocketError`, found `LookupError`",
    );
}

#[test]
fn par_let_without_question_mark_keeps_result_as_data() {
    assert_ok(
        r#"
enum FetchError { case timeout }
func fetch() -> Result<Int, FetchError> { .ok(10) }
func batch() -> (Result<Int, FetchError>, Result<Int, FetchError>) {
    par let a = fetch()
    par let b = fetch()
    return (a, b)
}
"#,
    );
}

#[test]
fn service_call_rejects_leaking_non_send_state_or_mutating_caller_var() {
    assert_reject(
        r#"
class ProfileCache { var count: Int }
func bad(_ owner: Service<ProfileCache>) {
    let leaked = owner.call { cache in cache }
}
"#,
        "does not conform to `Send`",
    );

    assert_reject(
        r#"
class ProfileCache { var count: Int }
func bad(_ owner: Service<ProfileCache>) {
    var hits = 0
    let _ = owner.call { cache in
        hits += 1
        return cache.count
    }
}
"#,
        "cannot write to captured `var hits`",
    );

    assert_reject(
        r#"
class ProfileCache { var count: Int }
func bad(_ owner: Service<ProfileCache>, _ file: File) {
    let _ = owner.call { cache in
        let _ = file
        return cache.count
    }
}
"#,
        "task-local",
    );
}

#[test]
fn scope_serve_rejects_bare_state_and_non_send_factory_error() {
    assert_reject(
        r#"
class ProfileCache { var count: Int }
func bad(_ scope: Scope, _ owner: Service<ProfileCache>) -> Result<Void, StartupError<Never>> {
    scope.serve(owner) { ProfileCache(count: 0) }
}
"#,
        "expected `() -> Result<ProfileCache, Never>`, found `() -> ProfileCache`",
    );

    assert_reject(
        r#"
class ProfileCache { var count: Int }
class BadErr { var msg: String }
func openCache() -> Result<ProfileCache, BadErr> { .ok(ProfileCache(count: 0)) }
func bad(_ scope: Scope, _ owner: Service<ProfileCache>) -> Result<Void, StartupError<BadErr>> {
    scope.serve(owner) { openCache() }
}
"#,
        "does not conform to `Send`",
    );
}

#[test]
fn atomic_counter_api_and_rejections() {
    assert_ok(
        r#"
func testAtomics() {
    let count = Atomic(10)
    let after = count.add(4)
    let prev = count.fetchAdd(4)
    let cur = count.read()
    assert(after == 14 && prev == 14 && cur == 18)
}
"#,
    );

    assert_reject(
        r#"
func bad() {
    let count = Atomic(10)
    let _ = count.add(4).oldValue
}
"#,
        "has no member `oldValue`",
    );

    assert_reject(
        r#"
func bad() {
    let count = Atomic(10)
    let _ = count.update { n in n + 1 }
}
"#,
        "has no method `update(_:)`",
    );
}

#[test]
fn mutex_rejects_non_send_payload() {
    assert_reject(
        r#"
class LocalState { var n: Int }
func bad() {
    let m = Mutex(LocalState(n: 0))
}
"#,
        "must conform to `Send`",
    );
}

#[test]
fn shared_socket_is_send_while_class_wrapping_socket_and_file_struct_are_not() {
    assert_ok(
        r#"
func share<T: Send>(_ x: T) {}
func ping(_ socket: Socket) -> Result<Int, IOError> {
    share(socket)
    let reader = socket
    par let reply = reader.readByte()?
    socket.writeAll("ping")?
    return .ok(reply)
}
"#,
    );

    assert_reject(
        r#"
class ParserConn {
    let sock: Socket
    var pos: Int
}
func share<T: Send>(_ x: T) {}
func bad(_ p: ParserConn) {
    share(p)
}
"#,
        "does not conform to `Send`",
    );

    assert_reject(
        r#"
struct Input {
    let label: String
    let file: File
}
func share<T: Send>(_ x: T) {}
func bad(_ i: Input) {
    share(i)
}
"#,
        "does not conform to `Send`",
    );
}

#[test]
fn stored_closure_array_branch_merge_proof() {
    assert_reject(
        r#"
struct Job { let run: () -> Int }
func makeCounter() -> () -> Int {
    var c = 0
    return {
        c += 1
        return c
    }
}
func runAll(_ jobs: [Job]) -> Int {
    par let first = jobs[0].run()
    return first
}
func bad(_ flag: Bool) {
    let answer = 42
    let fixed = Job(run: { answer })
    var jobs = [fixed]
    if flag {
        jobs = jobs.appending(Job(run: makeCounter()))
    }
    let _ = runAll(jobs)
}
"#,
        "cannot share `jobs` across tasks",
    );
}

#[test]
fn consuming_capture_exclusive_branches_accepted_and_preexisting_mutable_closure_spawn_rejected() {
    assert_ok(
        r#"
class Scratch { var bytes: [Int] }
func process(_ s: Scratch) {}
func choose(_ flag: Bool, _ work: () -> Void) {
    if flag {
        work()
    } else {
        work()
    }
}
func main() {
    let buf = Scratch(bytes: [1])
    choose(true) { process(move buf) }
}
"#,
    );

    assert_reject(
        r#"
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}
func bad() {
    let next = makeCounter()
    withScope { scope in
        scope.spawn {
            let _ = next()
        }
    }
}
"#,
        "cannot capture non-`Send` variable `next` (`() -> Int`) across tasks",
    );
}

#[test]
fn on_exit_rejects_propagate_spawn_recursion_and_unverified_ffi() {
    // Reject `?` inside `onExit`
    assert_reject(
        r#"
enum E { case fail }
func mayFail() -> Result<Void, E> { .ok(()) }
func bad() -> Result<Void, E> {
    scoped {
        assert(true)
    } onExit: {
        let _ = mayFail()?
    }
    return .ok(())
}
"#,
        "propagate",
    );

    // Reject `withScope` inside `onExit`
    assert_reject(
        r#"
func bad() {
    scoped {
        assert(true)
    } onExit: {
        withScope { scope in
            assert(true)
        }
    }
}
"#,
        "cannot spawn child tasks",
    );

    // Reject recursive helper inside `onExit`
    assert_reject(
        r#"
func loopRec(_ n: Int) {
    if n > 0 { loopRec(n - 1) }
}
func bad() {
    scoped {
        assert(true)
    } onExit: {
        loopRec(5)
    }
}
"#,
        "without a proven bound",
    );

    // Reject unverified FFI call inside `onExit`
    let ffi = ExternalModuleSummary {
        package_name: "clib".to_string(),
        module_name: "clib".to_string(),
        origin: finch_sema::ExternalOrigin::Rust(Box::default()),
        types: vec![],
        traits: vec![],
        functions: vec![ExternalFuncSummary {
            name: "flushNative".to_string(),
            owner_type: None,
            is_static: false,
            params: vec![],
            ret_ty: Ty::Void,
            ret_sending: false,
            c_symbol: Some("__finch_rust_clib_flush".to_string()),
            is_blocking: true,
            is_audited_exit_safe: false,
            callback_summaries: vec![],
            ownership_summary: None,
            exit_summary: None,
        }],
        unselected_hints: vec![],
    };
    let main_mod = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import clib\nfunc bad() {\n    scoped { assert(true) } onExit: { clib.flushNative() }\n}\n".to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![main_mod],
            external_modules: vec![ffi],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(!out.is_ok());
    assert!(
        out.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("block a worker thread"))
    );
}

#[test]
fn drop_rejects_capturing_self_in_closure_and_foreign_module_drop() {
    assert_reject(
        r#"
class Sub { var active: Bool }
impl Drop for Sub {
    func drop() {
        let f = { self.active }
        let _ = f
    }
}
"#,
        "cannot capture `self` in a closure inside `Drop.drop()`",
    );

    let res_mod = ModuleInput {
        name: "res".to_string(),
        package_name: None,
        files: vec![(
            "res.finch".to_string(),
            "pub class Handle { pub var id: Int }\n".to_string(),
        )],
    };
    let bad_mod = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import res\nimpl Drop for res.Handle {\n    func drop() {}\n}\n".to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![res_mod, bad_mod],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(!out.is_ok());
    assert!(out.diagnostics.diagnostics().iter().any(|d| {
        d.message
            .contains("only be implemented in its defining module")
    }));
}

#[test]
fn drop_bound_method_rejected_while_normal_bound_method_accepted() {
    assert_ok(
        r#"
class Cache { var size: Int }
impl Cache {
    func lookup(for id: Int) -> Int? { .some(id + self.size) }
}
func main() {
    let cache = Cache(size: 1)
    let f = cache.lookup(for:)
    let _ = f(42)
}
"#,
    );

    assert_reject(
        r#"
class Sub { var active: Bool }
impl Drop for Sub { func drop() { self.active = false } }
func main() {
    let s = Sub(active: true)
    let f = s.drop
}
"#,
        "cannot reference `Drop.drop` as a bound method",
    );

    // A selector names it with labels. No lookup runs before the refusal.
    assert_reject(
        r#"
class Sub { var active: Bool }
impl Drop for Sub { func drop() { self.active = false } }
func main() {
    let s = Sub(active: true)
    let f = s.drop(now:)
}
"#,
        "cannot take `Drop.drop` as a bound method",
    );
}

#[test]
fn scoped_acquire_fallible_result_and_reject_eager_call() {
    assert_ok(
        r#"
enum GateError { case denied }
struct Ticket { let id: Int }
class Gate { var open: Bool }
impl Gate {
    func enter() -> Result<Ticket, GateError> { .ok(Ticket(id: 1)) }
    func leave(_ ticket: Ticket) {}
}
func run(_ gate: Gate) -> Result<Int, GateError> {
    return scoped(acquire: gate.enter) { attempt in
        let ticket = attempt?
        return .ok(ticket.id)
    } onExit: { attempt in
        match attempt {
            case let .ok(ticket) => gate.leave(ticket)
            case .err(_) => ()
        }
    }
}
"#,
    );

    // Reject `gate.leave(attempt)` where `attempt` is still `Result<Ticket, GateError>`!
    assert_reject(
        r#"
enum GateError { case denied }
struct Ticket { let id: Int }
class Gate { var open: Bool }
impl Gate {
    func enter() -> Result<Ticket, GateError> { .ok(Ticket(id: 1)) }
    func leave(_ ticket: Ticket) {}
}
func bad(_ gate: Gate) -> Result<Int, GateError> {
    return scoped(acquire: gate.enter) { attempt in
        let ticket = attempt?
        return .ok(ticket.id)
    } onExit: { attempt in
        gate.leave(attempt)
    }
}
"#,
        "expected `Ticket`, found `Result<Ticket, GateError>`",
    );

    // Reject `acquire: sem.acquire()` (eager call passes `Void` instead of `() -> Void`)!
    assert_reject(
        r#"
func bad(_ sem: Semaphore) {
    scoped(acquire: sem.acquire()) {
        assert(true)
    } onExit: {
        sem.release()
    }
}
"#,
        "expected `() -> R`, found `Void`",
    );
}

#[test]
fn multiple_trailing_closures_retry_and_variadics() {
    assert_ok(
        r#"
enum ReadError { case transient; case fatal }

func retry<T, E>(attempts: Int = 3, _ work: () -> Result<T, E>, when shouldRetry: (E) -> Bool) -> Result<T, E> {
    var attempt = 1
    while true {
        let result = work()
        if attempt >= attempts { return result }
        let again = match result {
            case .ok(_) => false
            case let .err(reason) => shouldRetry(reason)
        }
        if !again { return result }
        attempt += 1
    }
}

func sumAll(_ values: Int...) -> Int {
    var total = 0
    for v in values {
        total += v
    }
    return total
}

func fetch() -> Result<Int, ReadError> { .ok(42) }

func main() {
    let a = retry(attempts: 5) {
        fetch()
    } when: { err in
        match err {
            case .transient => true
            case .fatal => false
        }
    }
    let b = retry {
        fetch()
    } when: { _ in false }
    let s0 = sumAll()
    let s1 = sumAll(10)
    let s3 = sumAll(1, 2, 3)
    assert(s0 + s1 + s3 == 16)
}
"#,
    );
}

#[test]
fn one_field_wrapper_structs_distinct_nominal_identity() {
    assert_ok(
        r#"
struct OrderID { let raw: Int }
struct CustomerID { let raw: Int }
func receipt(_ id: OrderID) -> String { f"Order {id.raw}" }
func main() {
    let newtype = 42
    print(receipt(OrderID(raw: newtype)))
}
"#,
    );

    assert_reject(
        r#"
struct OrderID { let raw: Int }
struct CustomerID { let raw: Int }
func receipt(_ id: OrderID) -> String { f"Order {id.raw}" }
func main() {
    let _ = receipt(CustomerID(raw: 42))
}
"#,
        "expected `OrderID`, found `CustomerID`",
    );

    assert_reject(
        r#"
struct OrderID { let raw: Int }
func receipt(_ id: OrderID) -> String { f"Order {id.raw}" }
func main() {
    let _ = receipt(42)
}
"#,
        "expected `OrderID`, found `Int`",
    );
}

#[test]
fn string_iteration_views_and_range_subscript_rejection() {
    assert_ok(
        r#"
func main() {
    let text = "cafe"
    for ch in text {
        let s: String = ch
        print(s)
    }
    for byte in text.utf8 {
        let b: UInt8 = byte
        let _ = b
    }
    for scalar in text.scalars {
        let sc: UnicodeScalar = scalar
        let _ = sc
    }
    let n = text.normalized(.nfc)
    let p = text.prefix(1)
    assert(n == p || true)
}
"#,
    );

    assert_reject(
        r#"
func main() {
    let text = "cafe"
    let _ = text[0..<1]
}
"#,
        "cannot index `String`",
    );
}

#[test]
fn optional_shadowing_and_labeled_tuple_destructuring_swap() {
    assert_ok(
        r#"
func bounds(_ a: Int, _ b: Int) -> (low: Int, high: Int) {
    if a <= b { return (low: a, high: b) }
    return (low: b, high: a)
}

func display(_ score: Int?) -> Int {
    guard let score else { return 0 }
    let doubled: Int = score * 2
    return doubled
}

func main() {
    let span = bounds(9, 2)
    let (minimum, maximum) = span
    var left = span.low
    var right = span.high
    (left, right) = (right, left)
    assert(minimum == 2 && maximum == 9 && left == 9 && right == 2)
    print(display(.some(21)))
}
"#,
    );
}

#[test]
fn public_class_never_exports_synthesized_init() {
    let lib = ModuleInput {
        name: "lib".to_string(),
        package_name: None,
        files: vec![(
            "lib.finch".to_string(),
            "pub class Box {\n    pub var n: Int\n}\n".to_string(),
        )],
    };
    let client = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import lib\nfunc main() { let b = lib.Box(n: 1) }\n".to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![lib, client],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(!out.is_ok());
    assert!(
        out.diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("module-private"))
    );
}

#[test]
fn init_reading_unset_field_rejected_and_defaulted_init_param_accepted() {
    assert_ok(
        r#"
struct Config {
    let limit: Int
}
impl Config {
    pub init(limit: Int = 5) {
        self.limit = limit
    }
}
func main() {
    let a = Config()
    let b = Config(limit: 10)
    assert(a.limit == 5 && b.limit == 10)
}
"#,
    );

    assert_reject(
        r#"
struct Bad {
    let a: Int
    let b: Int
}
impl Bad {
    init() {
        self.b = self.a + 1
        self.a = 1
    }
}
"#,
        "read before initialization",
    );
}

#[test]
fn where_concrete_assoc_equality_and_nested_projection_and_body_check() {
    // `where C.Item == Int`: accept IntCursor, reject StrCursor
    assert_ok(
        r#"
class IntCursor { var i: Int }
impl Cursor for IntCursor { func next() -> Int? { nil } }
func sumCursor<C: Cursor>(_ c: C) -> Int where C.Item == Int {
    var total = 0
    while let n = c.next() {
        total += n
    }
    return total
}
func main() {
    print(sumCursor(IntCursor(i: 0)))
}
"#,
    );

    assert_reject(
        r#"
class StrCursor { var i: Int }
impl Cursor for StrCursor { func next() -> String? { nil } }
func sumCursor<C: Cursor>(_ c: C) -> Int where C.Item == Int { 0 }
func main() {
    let _ = sumCursor(StrCursor(i: 0))
}
"#,
        "`where` equality constraint not satisfied",
    );

    // Generic body without `where C.Item == D.Input` must fail INSIDE the generic body!
    assert_reject(
        r#"
trait Sink {
    associatedtype Input
    func write(_ value: Input)
}
func drain<C: Cursor, D: Sink>(_ cursor: C, into sink: D) {
    while let item = cursor.next() {
        sink.write(item)
    }
}
"#,
        "type mismatch",
    );

    // Nested projection `T.Title.Font == T.Body.Font`!
    assert_ok(
        r#"
trait Renderer {
    associatedtype Font
    func font() -> Font
}
trait Theme {
    associatedtype Title: Renderer
    associatedtype Body: Renderer
    func title() -> Title
    func body() -> Body
}
func page<T: Theme>(_ theme: T) where T.Title.Font == T.Body.Font {
    let _ = theme.title().font()
}
"#,
    );
}

#[test]
fn trait_override_mismatched_return_and_stronger_bound_rejected() {
    assert_reject(
        r#"
trait Scored {
    func points() -> Int
    func label() -> String { "x" }
}
struct Medal { let v: Int }
impl Scored for Medal {
    func points() -> Int { self.v }
    func label() -> Int { self.v }
}
"#,
        "expected `String` to match trait `Scored`",
    );

    assert_reject(
        r#"
trait Extra {}
trait Worker {
    func run<T>(_ x: T)
}
struct MyWorker {}
impl Worker for MyWorker {
    func run<T: Extra>(_ x: T) {}
}
"#,
        "needs `T: Extra`, which trait `Worker` does not promise",
    );
}

#[test]
fn reject_calling_static_trait_method_on_existential_or_bare_trait() {
    assert_reject(
        r#"
func bad<D: Decoder>(_ reader: D) {
    let _ = Decode.decode(from: reader)
}
"#,
        "cannot call static trait method",
    );
}

#[test]
fn region_isolation_overlapping_args_rejected_and_rebinding_var_allowed() {
    assert_reject(
        r#"
class Buffer { var n: Int }
func takeTwo(_ a: Buffer, _ b: Buffer) {}
func bad() {
    let b = Buffer(n: 1)
    let alias = b
    takeTwo(move b, move alias)
}
"#,
        "overlapping arguments cannot transfer the same region twice",
    );

    // Rebinding a `var` to a fresh Buffer after transfer allows using the fresh value!
    assert_ok(
        r#"
class Buffer { var n: Int }
func consume(_ b: Buffer) {}
func ok() {
    var b = Buffer(n: 1)
    consume(move b)
    b = Buffer(n: 2)
    print(b.n)
}
"#,
    );
}

#[test]
fn drop_on_acyclic_class_with_weak_back_edge_accepted() {
    assert_ok(
        r#"
class Owner {
    let child: Child
}
class Child {
    weak var owner: Owner?
    var closed: Bool
}
impl Drop for Child {
    func drop() {
        self.closed = true
    }
}
"#,
    );
}

#[test]
fn reject_storing_prelude_scoped_in_untracked_field() {
    assert_reject(
        r#"
class Holder {
    var f: (() -> Void, () -> Void) -> Void
}
func bad(_ h: Holder) {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    h.f = plain
}
"#,
        "cannot store prelude `scoped` into untracked storage",
    );
}

#[test]
fn external_module_function_with_audited_exit_summary() {
    let ext = ExternalModuleSummary {
        package_name: "queue".to_string(),
        module_name: "queue".to_string(),
        origin: finch_sema::ExternalOrigin::Declared,
        types: vec![],
        traits: vec![],
        functions: vec![ExternalFuncSummary {
            name: "enqueue".to_string(),
            owner_type: None,
            is_static: false,
            params: vec![ExternalParamSummary {
                external_label: None,
                internal_name: "item".to_string(),
                ty: Ty::int(),
                is_sending: false,
                has_default: false,
            }],
            ret_ty: Ty::Void,
            ret_sending: false,
            c_symbol: None,
            is_blocking: false,
            is_audited_exit_safe: true,
            callback_summaries: vec![],
            ownership_summary: None,
            exit_summary: None,
        }],
        unselected_hints: vec![],
    };
    let main_mod = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import queue\nfunc main() {\n    scoped { assert(true) } onExit: { queue.enqueue(1) }\n}\n".to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![main_mod],
            external_modules: vec![ext],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        out.is_ok(),
        "audited exit-safe external fn should pass in onExit: {:#?}",
        out.diagnostics.diagnostics()
    );
}

#[test]
fn isolation_if_and_block_tail_roots_propagate_aliases_without_premature_transfer() {
    // `if` tail expression alias must invalidate `a` when `picked` is transferred.
    assert_reject(
        r#"
class Buffer { var n: Int }
func consume(_ b: Buffer) {}
func bad(_ flag: Bool) {
    let a = Buffer(n: 1)
    let b = Buffer(n: 2)
    let picked = if flag { a } else { b }
    consume(move picked)
    print(a.n)
}
"#,
        "cannot use `a` after its region was transferred",
    );

    // `else` branch alias `b` is also merged into `picked` and invalidated on transfer.
    assert_reject(
        r#"
class Buffer { var n: Int }
func consume(_ b: Buffer) {}
func bad(_ flag: Bool) {
    let a = Buffer(n: 1)
    let b = Buffer(n: 2)
    let picked = if flag { a } else { b }
    consume(move picked)
    print(b.n)
}
"#,
        "cannot use `b` after its region was transferred",
    );

    // Block expression tail alias (e.g. `match` arm block `{ a }`) must also propagate into the binding.
    assert_reject(
        r#"
class Buffer { var n: Int }
func consume(_ b: Buffer) {}
func bad(_ flag: Bool) {
    let a = Buffer(n: 1)
    let picked = match flag {
        case true => { a }
        case false => { Buffer(n: 2) }
    }
    consume(move picked)
    print(a.n)
}
"#,
        "cannot use `a` after its region was transferred",
    );

    // Inner `if` tail inside a `-> Buffer` function must NOT prematurely transfer `a`/`b`!
    assert_ok(
        r#"
class Buffer { var n: Int }
func pick(_ flag: Bool) -> Buffer {
    let a = Buffer(n: 1)
    let b = Buffer(n: 2)
    let picked = if flag { a } else { b }
    let _ = picked.n
    return picked
}
"#,
    );
}

#[test]
fn isolation_same_call_moved_vs_borrowed_arg_and_receiver_overlap_rejected() {
    // moved first arg aliasing borrowed second arg.
    assert_reject(
        r#"
class Buffer { var n: Int }
func take(first: Buffer, second: Buffer) {}
func bad() {
    let a = Buffer(n: 1)
    let b = a
    take(first: move a, second: b)
}
"#,
        "overlapping arguments cannot access an alias of a region being transferred",
    );

    // Borrowed first arg aliasing moved second arg.
    assert_reject(
        r#"
class Buffer { var n: Int }
func takeRev(first: Buffer, second: Buffer) {}
func bad() {
    let a = Buffer(n: 1)
    let b = a
    takeRev(first: a, second: move b)
}
"#,
        "overlapping arguments cannot access an alias of a region being transferred",
    );

    // Receiver aliasing moved argument in a method call.
    assert_reject(
        r#"
class Buffer { var n: Int }
impl Buffer {
    func absorb(other: Buffer) {}
}
func bad() {
    let a = Buffer(n: 1)
    let b = a
    a.absorb(other: move b)
}
"#,
        "overlapping arguments cannot access an alias of a region being transferred",
    );

    // Disjoint regions remain allowed.
    assert_ok(
        r#"
class Buffer { var n: Int }
func take(first: Buffer, second: Buffer) {}
func ok() {
    let a = Buffer(n: 1)
    let c = Buffer(n: 2)
    take(first: move a, second: c)
    print(c.n)
}
"#,
    );
}

#[test]
fn definite_init_loop_back_edge_rejects_outer_let_and_self_let_field_reassignment() {
    // Assigning outer `let` inside `for` loop may execute multiple iterations.
    assert_reject(
        r#"
func bad(_ xs: [Int]) {
    let x: Int
    for n in xs {
        x = n
    }
}
"#,
        "cannot assign to immutable `let` binding `x` more than once",
    );

    // Assigning outer `let` inside `while` loop may execute multiple iterations.
    assert_reject(
        r#"
func bad(_ cond: Bool) {
    let x: Int
    while cond {
        x = 1
    }
}
"#,
        "cannot assign to immutable `let` binding `x` more than once",
    );

    // Assigning outer `let` before `continue` also loops back to a second iteration.
    assert_reject(
        r#"
func bad(_ cond: Bool, _ c: Bool) {
    let x: Int
    while cond {
        if c {
            x = 1
            continue
        }
        break
    }
}
"#,
        "cannot assign to immutable `let` binding `x` more than once",
    );

    // Assigning `self.letField` inside a loop in `init` may initialize it more than once.
    assert_reject(
        r#"
struct Item {
    let id: Int
}
impl Item {
    init(_ xs: [Int]) {
        for n in xs {
            self.id = n
        }
    }
}
"#,
        "cannot assign to immutable `let` field `self.id` more than once",
    );

    // Positive control: loop-body-local `let` initialized once per iteration is valid!
    assert_ok(
        r#"
func ok(_ xs: [Int], _ cond: Bool) {
    for n in xs {
        let y: Int
        y = n
        print(y)
    }
    while cond {
        let z: Int
        z = 1
        print(z)
    }
}
"#,
    );

    // The names bound by a condition start over on each turn too.
    assert_ok(
        r#"
func ok(_ xs: [Int?], _ wanted: Int?) -> Int {
    var total = 0
    for x in xs {
        if let want = wanted, let n = x, want != n { continue }
        total += 1
    }
    while total > 10 {
        if let want = wanted, want != total { total -= 2 } else { total -= 1 }
    }
    return total
}
"#,
    );
}

#[test]
fn synthesized_conformance_on_bounded_generic_struct_and_enum_accepted() {
    assert_ok(
        r#"
struct Pair<T: Equatable>: Equatable {
    let first: T
    let second: T
}

enum Either<L: Debug, R: Debug>: Debug {
    case left(L)
    case right(R)
}

func check(_ a: Pair<Int>, _ b: Pair<Int>, _ e: Either<Int, String>) -> Bool {
    let _ = e.debugDescription()
    return a == b
}
"#,
    );

    // Unbounded generic parameter must still be rejected for synthesis.
    assert_reject(
        r#"
struct Unbounded<T>: Equatable {
    let value: T
}
"#,
        "does not conform to `Equatable`",
    );
}

/// The error for an assignment to a `let` field names the kind of its owner.
#[test]
fn an_assignment_to_a_let_field_names_the_kind_of_its_type() {
    let decls = "class Vault { let fixed: Int }
struct Purse { let fixed: Int }
actor Desk { let fixed: Int }
";
    for (kind, name, write) in [
        ("class", "Vault", "func bad(_ it: Vault) { it.fixed = 1 }"),
        ("struct", "Purse", "func bad(_ it: Purse) { it.fixed = 1 }"),
        (
            "actor",
            "Desk",
            "impl Desk { func bad() { self.fixed = 1 } }",
        ),
    ] {
        let out = check_source("fixed.finch", format!("{decls}{write}"));
        let errors = out.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{write}\n{errors:#?}");
        assert_eq!(errors[0].code.map(|c| c.as_str()), Some("E0340"), "{write}");
        assert_eq!(
            errors[0].message,
            format!("cannot assign to immutable `let` field `fixed` on {kind} `{name}`")
        );
        let at = errors[0].primary_span().map(|s| s.start.0 as usize);
        assert_eq!(
            at,
            write.find("fixed").map(|at| decls.len() + at),
            "{write}"
        );
    }
}

#[test]
fn cross_module_private_class_writes_computed_props_bound_methods_and_opt_chain_rejected() {
    let lib_src = r#"
pub class Vault {
    var hidden: Int
    pub var open: Int
    var secretProp: Int { self.hidden }
}
impl Vault {
    pub func make() -> Vault { Vault(hidden: 1, open: 2) }
    func onlySecret() -> Int { self.hidden }
    func secret(x: Int) -> Int { self.hidden + x }
    pub func publicOp() -> Int { self.hidden }
}
pub struct Purse {
    var coins: Int = 0
}
pub actor Desk {
    let seats: Int
    var free: Bool { self.seats > 0 }
}
impl Desk {
    pub func open() -> Desk { Desk(seats: 4) }
}
pub struct Token {
    let raw: Int = 0
}
impl Token {
    func secret(x: Int) -> Int { self.raw + x }
    // Its own module can use a private method as a value.
    pub func later(x: Int) -> Int {
        let f = self.secret(x:)
        return f(x)
    }
}
"#;

    let check_client = |client_src: &str, code: &str, expected_msg: &str, at: &str| {
        let out = check_package(
            &PackageInput {
                package_name: "app".to_string(),
                root_module_name: "main".to_string(),
                modules: vec![
                    ModuleInput {
                        name: "lib".to_string(),
                        package_name: None,
                        files: vec![("lib.finch".to_string(), lib_src.to_string())],
                    },
                    ModuleInput {
                        name: "main".to_string(),
                        package_name: None,
                        files: vec![("main.finch".to_string(), client_src.to_string())],
                    },
                ],
                external_modules: vec![],
                packed_modules: Vec::new(),
            },
            SemaConfig::default(),
        );
        assert!(
            !out.is_ok(),
            "expected failure with `{expected_msg}`, but succeeded for:\n{client_src}"
        );
        // The private member is the only report, at its name. `Token.later`
        // of the library uses its own private method as a value without one.
        let found: Vec<_> = (out.diagnostics.diagnostics().iter())
            .map(|d| {
                let at = d.primary_span().and_then(|s| client_src.get(s.range()));
                (d.code.map(|c| c.as_str()), d.message.as_str(), at)
            })
            .collect();
        assert!(
            matches!(found[..], [(Some(c), message, Some(place))]
                if c == code && message.contains(expected_msg) && place == at),
            "expected {code} containing `{expected_msg}` at `{at}`, got: {found:#?}"
        );
    };

    // 1. Writing private `var` field on imported `pub class`.
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault) { v.hidden = 9 }\n",
        "E0339",
        "field `hidden` of class `Vault` is private",
        "hidden",
    );

    // A write finds the field as a read does, and names a struct as one.
    check_client(
        "import lib\nfunc bad() { var p = lib.Purse()\n p.coins = 3 }\n",
        "E0339",
        "field `coins` of struct `Purse` is private",
        "coins",
    );
    // A computed property has no setter, private or not: that is the one report.
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault) { v.secretProp = 9 }\n",
        "E0338",
        "cannot assign to read-only computed property `Vault.secretProp`",
        "secretProp",
    );

    // 2. Reading private computed property on imported `pub class`.
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault) -> Int { v.secretProp }\n",
        "E0339",
        "property `secretProp` of class `Vault` is private",
        "secretProp",
    );
    // An actor is named as one, not as the class that it resembles.
    check_client(
        "import lib\nfunc bad(_ d: lib.Desk) -> Bool { d.free }\n",
        "E0339",
        "property `free` of actor `Desk` is private",
        "free",
    );

    // An assignment to a field that does not exist names the type in the same way.
    for (receiver, message) in [
        ("lib.Vault", "class `Vault` has no field `lost`"),
        ("lib.Purse", "struct `Purse` has no field `lost`"),
        ("lib.Desk", "actor `Desk` has no field `lost`"),
    ] {
        let client = format!("import lib\nfunc bad(_ it: {receiver}) {{ it.lost = 1 }}\n");
        check_client(&client, "E0341", message, "lost");
    }

    // 3. Taking bound private inherent method `v.onlySecret` on imported `pub class`.
    // A private method has the code of a private call, also as a value.
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault) { let f = v.onlySecret; let _ = f() }\n",
        "E0234",
        "method `onlySecret()` on `Vault` is private",
        "onlySecret",
    );
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault) -> Int { v.onlySecret() }\n",
        "E0234",
        "method `onlySecret()` on `Vault` is private",
        "v.onlySecret()",
    );

    // 4. Taking bound private method selector `t.secret(x:)` on imported `pub struct`.
    check_client(
        "import lib\nfunc bad(_ t: lib.Token) { let f = t.secret(x:); let _ = f(1) }\n",
        "E0234",
        "method `secret(x:)` on `Token` is private",
        "secret",
    );

    // 5. Optional-chaining private field `v?.hidden` on imported `pub class`.
    check_client(
        "import lib\nfunc bad(_ v: lib.Vault?) -> Int? { v?.hidden }\n",
        "E0339",
        "field `hidden` of class `Vault` is private",
        "hidden",
    );
}

#[test]
fn sema_recovers_without_panicking_on_malformed_ast_and_broken_programs() {
    let malformed_programs = [
        // Malformed pattern + match recovery
        "func f(_ x: Int) { match x { Foo. => {} } }",
        // Broken scoped calls (missing args, wrong arity)
        "func f() { scoped(); scoped(1); scoped { 1 } }",
        // Broken generic / trait / impl / assoc type definitions
        "trait T { associatedtype Item; func get() -> Self.Item }\nimpl T for Unknown { func get() -> Missing {} }",
        // Duplicate definitions & cyclic aliases
        "struct A { let x: B }\nstruct A { let z: Int }\nstruct B { let y: A }\ntypealias Loop = Loop\nfunc useLoop(_ v: Loop) -> Int { return v }",
        // Missing bodies, malformed calls, closures, and labels
        "func f<T>(_ x: T, _ cb: (T) -> Int) -> Int { return cb(x) }\nfunc g() { let _ = f(1, { a, b in unknown(a, ) }) }",
        // Existential method call & ambiguous trait methods
        "trait T1 { func m() -> Int }\ntrait T2 { func m() -> Int }\nstruct S {}\nimpl T1 for S { func m() -> Int { 1 } }\nimpl T2 for S { func m() -> Int { 2 } }\nfunc g(_ s: S) -> Int { s.m() }",
        // Truncated syntax fed all the way through sema
        "pub struct Broken: Encode, Debug, Unknown { let x: ; var y = }\nfunc main() { par let a = ; let b = (fetch()?). }",
    ];

    for src in malformed_programs {
        let out = check_source("malformed.finch", src);
        assert!(
            !out.is_ok(),
            "expected diagnostics on malformed program:\n{src}"
        );
    }
}

#[test]
fn array_argument_suggests_a_visible_labeled_overload() {
    let out = check_source(
        "names.finch",
        r#"
import path
func main() { let _ = path.join(["a", "b"]) }
"#,
    );
    let text: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| finch_diagnostics::render_plain(&out.source_map, d))
        .collect();
    assert!(text.contains("path.join(parts: ...)"), "{text}");
    assert_reject(
        r#"
import path
func main() {
    let _ = path.Parts(root: "", dir: "", name: "x", stem: "", ext: "", hasTrailingSlash: false)
}"#,
        "private",
    );
}

#[test]
fn assignment_follows_value_fields_up_to_the_first_reference() {
    assert_ok(
        r#"
class Cell { var values: [Int] }
func selected(_ cell: Cell) -> Cell { cell }
func edit() {
    let cells = [Cell(values: [1])]
    cells[0].values[0] += 1
    selected(cells[0]).values[0] += 1
    var a = "a"
    var b = "b"
    (a, _, b) = (b, 1, a)
    a += b
}
"#,
    );
    for field in [
        "struct Row { let values: [Int] }",
        "class Row { let values: [Int] }",
    ] {
        assert_reject(
            &format!(
                "{field}\nfunc f() {{ var rows = [Row(values: [1])]; rows[0].values[0] += 1 }}"
            ),
            "immutable",
        );
    }
    assert_reject(
        "struct Row { var values: [Int] }\nfunc f() { let rows = [Row(values: [1])]; rows[0].values[0] = 1 }",
        "immutable",
    );
    assert_reject(
        "func f() { var hits = [0: 1]; hits[0] += 1 }",
        "a dictionary subscript reads an optional value",
    );
}

#[test]
fn compound_and_plain_arithmetic_accept_the_same_types() {
    for op in ["+", "-", "*", "/"] {
        assert_ok(&format!(
            "func f() {{ var x = 2.0; x {op}= 3.0; x = x {op} 4.0 }}"
        ));
    }
    assert_reject("func f() { var x = 1.0; x %= 2.0 }", "compound assignment");
    for op in ["%", "&+", "&-", "&*", "&", "|", "^", "<<", ">>"] {
        assert_reject(&format!("func f() {{ let x = 1.0 {op} 2.0 }}"), "integer");
    }
    assert_reject(
        "func f() { var x = \"a\"; x -= \"b\" }",
        "compound assignment",
    );
    assert_reject(
        "func f() { var a = 1; (a, _, a) = (1, 2, true) }",
        "type mismatch",
    );
}

#[test]
fn comparisons_require_evidence_except_for_absence() {
    assert_ok(
        r#"
import sync
class Ticket { let rank: Int }
func absent<T>(_ item: T?) -> Bool { item == nil || nil == item || item != nil }
func check(_ item: Ticket?, _ scalar: UnicodeScalar, _ result: StartupError<String>) {
    _ = absent(item)
    _ = item == nil
    _ = scalar.equals(scalar) && [scalar] == [scalar]
    _ = result == .service(.closed)
    _ = result != .initialization("offline")
}
"#,
    );
    for source in [
        "class Ticket { let rank: Int } func bad(_ x: Ticket) -> Bool { x == x }",
        "struct Ticket { let rank: Int } func bad(_ x: Ticket) -> Bool { [x].contains(x) }",
        "enum Mode { case off } func bad(_ x: Mode) -> Bool { x != .off }",
        "class Ticket {} func bad(_ x: Field<Ticket>) -> Bool { x == x }",
        "func bad<T>(_ x: T?, _ y: T?) -> Bool { x == y }",
    ] {
        assert_reject(source, "Equatable");
    }
    for source in [
        "func bad<T>(_ x: T) -> Bool { x < x }",
        "func bad(_ x: [Int: Int]) -> Bool { x < x }",
        "func bad(_ x: Set<Int>) -> [Set<Int>] { [x].sorted() }",
        "struct Ticket { let rank: Int } func bad(_ x: Ticket) -> Bool { (1, x) < (2, x) }",
        "struct Ticket { let rank: Int } func bad(_ x: Ticket) -> Ticket? { [x].min() }",
        "struct Ticket { let rank: Int } func bad(_ x: [Ticket?]) -> Ticket?? { x.max() }",
        "struct Ticket { let rank: Int } func bad(_ x: [Ticket]) -> [Ticket] { x.sorted(byKey: { t in t }) }",
        "func bad<T>(_ x: [T]) -> [[T]] { [x].sorted() }",
    ] {
        assert_reject(source, "Comparable");
    }
}

#[test]
fn accept_an_order_of_parts_that_have_one() {
    assert_ok(
        r#"
func least<T: Comparable>(_ items: [T]) -> T? { items.sorted().first }
func nested<T: Comparable>(_ a: [(T, Bool)?], _ b: [(T, Bool)?]) -> Bool { a < b }
func check(_ on: Bool, _ name: String?) {
    _ = on < false
    _ = least([(1, "b"), (1, "a")])
    let rows: [(Int, Bool)?] = [.some((1, on)), nil]
    _ = nested(rows, rows)
    _ = [name, nil].max()
    _ = (1, "a")...(2, "b")
    let seats: Set<(Int, String)> = Set.from([(4, "A")])
    let _: [(Int, String): Bool] = [(4, "A"): seats.contains((4, "A"))]
}
"#,
    );
}

#[test]
fn reject_unhashable_keys_where_the_collection_is_introduced() {
    for source in [
        "class Token { let n: Int } func bad(_ t: Token) { _ = Set.from([(1, t)]) }",
        "class Token { let n: Int } func bad() { let _: [Token: Int] = [:] }",
        "struct Key: Equatable { let n: Int } func bad(_ k: Key) { _ = [k: 2] }",
        "func bad<T>(_ t: T) { _ = [t: 1] }",
        "func bad<T>(_ set: Set<T>) { }",
        "class Token { let n: Int } typealias Table = [Token: Bool]",
        "enum Wrong<T> { case payload([Int: Set<T>]) }",
        "struct Wrong<T> { let index: [T: Int] }",
        "class Token { let n: Int } func bad(_ factory: () -> Set<Token>) {}",
    ] {
        let out = check_source("key.finch", source);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == "E0372") && !d.labels.is_empty()),
            "missing key diagnostic for {source}: {errors:?}"
        );
    }
    assert_ok(
        r#"
struct Good<T: Hashable> { let index: [T: Int] }
func wrap<T: Hashable>(_ t: T) -> Good<T> { Good(index: [t: 1]) }
func distinct<T: Hashable>(_ t: T) -> Set<T> { Set.from([t]) }
func lookup(_ values: [Key: Float64], _ key: Key) -> Float64? { values[key] }
struct Key: Equatable, Hashable { let id: Int }
typealias Table = [Float64: Bool]
func floats() { _ = Set.from([(1, 2.5), (1, 0.0 / 0.0)]) }
"#,
    );
}

#[test]
fn temporary_and_nested_collection_types_also_need_valid_keys() {
    for code in [
        "func zero<T>() -> T? { nil } func main() { _ = zero<[Bad: Int]>().isNone }",
        "func main() { _ = { (d: [Bad: Int]) -> Int in d.count } }",
        "func consume<T>(_ f: (T) -> Int) {} func main() { consume { (d: [Bad: Int]) -> Int in d.count } }",
        "func main() { _ = { (d: [Int: Set<Bad>]) -> Int in d.count } }",
        "struct One<K: Hashable> { let rows: [K: Int] } func main() { let value: One<Bad>? = nil }",
        "class One<K: Hashable> { let rows: [K: Int] } func main() { let value: One<Bad>? = nil }",
        "enum One<K: Hashable> { case rows([K: Int]) } func main() { let value: One<Bad>? = nil }",
    ] {
        assert_reject(&format!("class Bad {{ let id: Int }}\n{code}"), "Hashable");
    }
    assert_ok(
        r#"
struct One<K: Hashable> { let rows: [K: Int] }
func empty<Key: Hashable>() -> One<Key>? { nil }
func check() { _ = empty<String>().isNone }
"#,
    );
}
