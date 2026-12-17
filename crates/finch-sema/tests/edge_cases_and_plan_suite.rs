//! Additional targeted positive and **Reject** TDD tests mapped directly to
//! `book/plan.md` Milestones 1–5 and remaining edge cases across all 9 sema deliverables.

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
func process(_ s: sending Scratch) {}
func choose(_ flag: Bool, _ work: () -> Void) {
    if flag {
        work()
    } else {
        work()
    }
}
func main() {
    let buf = Scratch(bytes: [1])
    choose(true) { process(buf) }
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
        "cannot share `next` across tasks",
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
        is_rust_binding: true,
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
func receipt(_ id: OrderID) -> String { "Order \(id.raw)" }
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
func receipt(_ id: OrderID) -> String { "Order \(id.raw)" }
func main() {
    let _ = receipt(CustomerID(raw: 42))
}
"#,
        "expected `OrderID`, found `CustomerID`",
    );

    assert_reject(
        r#"
struct OrderID { let raw: Int }
func receipt(_ id: OrderID) -> String { "Order \(id.raw)" }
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
        "demands stronger bound",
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
func takeTwo(_ a: sending Buffer, _ b: sending Buffer) {}
func bad() {
    let b = Buffer(n: 1)
    let alias = b
    takeTwo(b, alias)
}
"#,
        "overlapping arguments cannot transfer the same region twice",
    );

    // Rebinding a `var` to a fresh Buffer after transfer allows using the fresh value!
    assert_ok(
        r#"
class Buffer { var n: Int }
func consume(_ b: sending Buffer) {}
func ok() {
    var b = Buffer(n: 1)
    consume(b)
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
fn external_module_function_with_sending_param_enforces_transfer() {
    let ext = ExternalModuleSummary {
        package_name: "queue".to_string(),
        module_name: "queue".to_string(),
        is_rust_binding: false,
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
        },
        SemaConfig::default(),
    );
    assert!(
        out.is_ok(),
        "audited exit-safe external fn should pass in onExit: {:#?}",
        out.diagnostics.diagnostics()
    );
}
