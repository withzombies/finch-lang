//! TDD tests for closure summary inference, stored-closure value sharing proofs,
//! consuming captures, `par let` pending joins, `Send` & Tarjan SCC cycles,
//! region isolation (`sending T`), module state, `weak var`, transitive `onExit` /
//! indirect `scoped` / `Drop.drop` verification, and `.meta` serialization & invalidation.

use finch_sema::{
    ModuleInput, ModuleSummary, PackageInput, SemaConfig, SupportedTarget, check_package,
    check_source,
};

fn assert_ok(src: &str) -> finch_sema::SemaOutput {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
    out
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
fn same_task_escaping_counter_uses_mutable_box() {
    let out = assert_ok(
        r#"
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
"#,
    );
    let root = &out.package.modules[&out.package.root_module];
    let mk = root
        .functions
        .iter()
        .find(|f| f.name == "makeCounter")
        .unwrap();
    let count_loc = mk.locals.iter().find(|l| l.name == "count").unwrap();
    assert!(
        count_loc.needs_mutable_box,
        "escaping mutable capture `count` must be promoted to SharedMutableBox"
    );
}

#[test]
fn reject_cross_task_mutable_capture_direct_and_through_forwarding_helper() {
    // Direct `parEach` mutation: REJECT
    assert_reject(
        r#"
func bad(_ values: [Int]) {
    var total = 0
    values.parEach(limit: 4) { value in
        total += value
    }
}
"#,
        "cannot write to captured `var total`",
    );

    // Forwarding helper `distribute` -> `parEach`: REJECT!
    assert_reject(
        r#"
func distribute(_ values: [Int], _ work: (Int) -> Void) {
    values.parEach(limit: 4) { value in
        work(value)
    }
}

func bad(_ values: [Int]) {
    var total = 0
    distribute(values) { value in
        total += value
    }
}
"#,
        "cannot write to captured `var total`",
    );
}

#[test]
fn stored_closure_value_level_sharing_proof_vs_generic_send_bound() {
    // `pair(fixed)` accepted!
    assert_ok(
        r#"
struct Job {
    let run: () -> Int
}

func execute(_ job: Job) -> Int { job.run() }

func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}

func main() {
    let answer = 42
    let fixed = Job(run: { answer })
    let results = pair(fixed)
    print(results.0)
}
"#,
    );

    // `pair(counter)` REJECTED (mutable `count` inside `makeCounter()`)!
    assert_reject(
        r#"
struct Job {
    let run: () -> Int
}
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}
func execute(_ job: Job) -> Int { job.run() }
func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}
func main() {
    let counter = Job(run: makeCounter())
    let _ = pair(counter)
}
"#,
        "cannot share `counter` across tasks",
    );

    // Generic `identity<T: Send>(fixed)` REJECTED because `Job` has an unrestricted `() -> Int` field!
    assert_reject(
        r#"
struct Job {
    let run: () -> Int
}
func identity<T: Send>(_ value: T) -> T { value }
func main() {
    let answer = 42
    let fixed = Job(run: { answer })
    let _ = identity(fixed)
}
"#,
        "does not conform to `Send`",
    );
}

#[test]
fn consuming_sending_capture_once_vs_twice_and_alias_rejection() {
    // `once { process(buffer) }` and `twice { process(Scratch(...)) }` ACCEPTED!
    assert_ok(
        r#"
class Scratch {
    var bytes: [Int]
}

func process(_ buffer: sending Scratch) {
    buffer.bytes = buffer.bytes.appending(1)
}

func once(_ work: () -> Void) { work() }

func twice(_ work: () -> Void) {
    work()
    work()
}

func main() {
    let buffer = Scratch(bytes: [10])
    once { process(buffer) }
    twice { process(Scratch(bytes: [20])) }
}
"#,
    );

    // `twice { process(buffer) }` REJECTED!
    assert_reject(
        r#"
class Scratch { var bytes: [Int] }
func process(_ buffer: sending Scratch) {}
func twice(_ work: () -> Void) {
    work()
    work()
}
func main() {
    let buffer = Scratch(bytes: [10])
    twice { process(buffer) }
}
"#,
        "may be invoked more than once",
    );

    // Aliased consuming closure invoked twice (`let again = run; run(); again()`): REJECTED!
    assert_reject(
        r#"
class Scratch { var bytes: [Int] }
func process(_ buffer: sending Scratch) {}
func main() {
    let other = Scratch(bytes: [20])
    let run = { process(other) }
    let again = run
    run()
    again()
}
"#,
        "cannot invoke closure again",
    );
}

#[test]
fn pending_par_let_capture_forced_join_and_scope_non_escape() {
    // Returning closure capturing `par let` records `forced_par_joins`!
    let out = assert_ok(
        r#"
func fetchName() -> String { "Ada" }

func makeGreeting() -> () -> String {
    par let name = fetchName()
    return { name }
}
"#,
    );
    let root = &out.package.modules[&out.package.root_module];
    let mg = root
        .functions
        .iter()
        .find(|f| f.name == "makeGreeting")
        .unwrap();
    let body = mg.body.as_ref().unwrap();
    let has_forced = body.stmts.iter().any(|s| match &s.kind {
        finch_sema::HirStmtKind::Return(Some(e)) => match &e.kind {
            finch_sema::HirExprKind::Closure {
                forced_par_joins, ..
            } => !forced_par_joins.is_empty(),
            _ => false,
        },
        _ => false,
    });
    assert!(
        has_forced,
        "escaping closure capturing `par let` must record forced_par_joins"
    );

    // Reject reading pending `par let` inside `onExit`!
    assert_reject(
        r#"
func fetchNum() -> Int { 42 }
func bad() {
    par let x = fetchNum()
    scoped {
        assert(true)
    } onExit: {
        let _ = x
    }
}
"#,
        "pending `par let` binding",
    );

    // Reject returning `Scope` from `withScope`!
    assert_reject(
        r#"
func bad() -> Scope {
    withScope { scope in
        return scope
    }
}
"#,
        "`Scope` cannot escape",
    );
}

#[test]
fn send_derivation_tarjan_scc_cycles_and_drop_acyclicity() {
    let out = assert_ok(
        r#"
struct Message {
    let body: String
}

class Scratch {
    var bytes: [Int]
}

class Node {
    let name: String
    var children: [Node]
    weak var parent: Node?
}

class Parent {
    let child: Child
}

class Child {
    weak var parent: Parent?
}

class Sub {
    var active: Bool
}

impl Drop for Sub {
    func drop() {
        self.active = false
    }
}
"#,
    );

    let find_facts = |name: &str| {
        let (&def_id, _) = out
            .package
            .def_names
            .iter()
            .find(|(_, n)| n.as_str() == name)
            .unwrap();
        out.package.type_facts[&def_id].clone()
    };

    let msg = find_facts("Message");
    assert!(msg.is_send && !msg.can_cycle && !msg.reaches_cycle);

    let scratch = find_facts("Scratch");
    assert!(!scratch.is_send && !scratch.can_cycle && !scratch.reaches_cycle);

    let node = find_facts("Node");
    assert!(!node.is_send && node.can_cycle && node.reaches_cycle);

    // Weak back-edge in `Child.parent` breaks strong cycle -> BOTH Parent and Child are acyclic!
    let parent = find_facts("Parent");
    let child = find_facts("Child");
    assert!(!parent.can_cycle && !parent.reaches_cycle);
    assert!(!child.can_cycle && !child.reaches_cycle);

    let sub = find_facts("Sub");
    assert!(sub.has_drop && !sub.reaches_cycle);

    // Reject `impl Drop` on cyclic class (`reaches_cycle == true`)!
    assert_reject(
        r#"
class Ring {
    var next: Ring?
}
impl Drop for Ring {
    func drop() {}
}
"#,
        "strong reference cycle",
    );

    // Reject manual `impl Send`!
    assert_reject(
        r#"
class Local { var n: Int }
impl Send for Local {}
"#,
        "cannot be implemented manually",
    );
}

#[test]
fn region_isolation_invalidates_aliases_across_enums_branches_loops_and_weak_links() {
    // Reading `buffer` after sending `Job.pending(buffer)` to `Channel<sending Job>`: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
enum Job {
    case pending(Buffer)
    case finished(Int)
}
func submit(_ queue: Channel<Job>) -> Result<Void, SendError> {
    let buffer = Buffer(bytes: [1])
    let job = Job.pending(buffer)
    let result = queue.send(job)
    print(buffer.bytes.count)
    return result
}
"#,
        "cannot use `buffer` after its region was transferred",
    );

    // Passing ordinary (caller-attached) class parameter to `sending` parameter: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: sending Buffer) {}
func bad(_ b: Buffer) {
    consume(b)
}
"#,
        "region is attached to caller",
    );

    // Reading after conditional send in `if`: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: sending Buffer) {}
func bad(_ flag: Bool) {
    let b = Buffer(bytes: [1])
    if flag {
        consume(b)
    }
    print(b.bytes.count)
}
"#,
        "cannot use `b` after its region was transferred",
    );

    // Sending same object twice in a loop: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: sending Buffer) {}
func bad(_ cond: Bool) {
    let b = Buffer(bytes: [1])
    while cond {
        consume(b)
    }
}
"#,
        "cannot use `b` after its region was transferred",
    );

    // Transferring `parent` while retaining `child` with `weak var parent` link: REJECT!
    assert_reject(
        r#"
class Node {
    let name: String
    weak var parent: Node?
}
func handoff(_ n: sending Node) {}
func bad() {
    let parent = Node(name: "root", parent: nil)
    let child = Node(name: "leaf", parent: .some(parent))
    handoff(parent)
    print(child.name)
}
"#,
        "cannot use `child` after its region was transferred",
    );

    // Transferring inside `scoped` body while `onExit` captures alias: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: sending Buffer) {}
func bad() {
    let b = Buffer(bytes: [1])
    scoped {
        consume(b)
    } onExit: {
        let _ = b.bytes.count
    }
}
"#,
        "enclosing `onExit:` action still needs it",
    );
}

#[test]
fn module_level_state_and_weak_var_rules() {
    // Valid module `let`: constant, `Atomic(0)`, `Service<ProfileCache>()`
    assert_ok(
        r#"
class ProfileCache { var n: Int }
let limit = 100
let requests = Atomic(0)
let profiles = Service<ProfileCache>()
"#,
    );

    // Reject module `var`
    assert_reject("var count = 0\n", "module-level `var count` is forbidden");

    // Reject module class instance
    assert_reject(
        "class Cache { var n: Int }\nlet c = Cache(n: 0)\n",
        "cannot store task-local type",
    );

    // Reject module `Mutex` (and `Mutex` hidden in struct!)
    assert_reject("let seats = Mutex(20)\n", "cannot store a `Mutex`");
    assert_reject(
        "struct Wrap { let m: Mutex<Int> }\nlet w = Wrap(m: Mutex(1))\n",
        "cannot store a `Mutex`",
    );

    // Reject invalid `weak var` declarations (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`)
    assert_reject(
        "class Bad { weak var count: Int? }\n",
        "optional class type",
    );
    assert_reject(
        "class Node { weak var parent: Node }\n",
        "optional class type",
    );
    assert_reject(
        "class Node {}\nstruct Bad { weak var n: Node? }\n",
        "only allowed on `class`",
    );
}

#[test]
fn transitive_on_exit_indirect_scoped_and_drop_hook_verification() {
    // Valid bounded `onExit` with helper & audited runtime primitive (`atomic.add`, `mutex.unlock`, `sem.release`)
    assert_ok(
        r#"
let finished = Atomic(0)

func recordDone() {
    let _ = finished.add(1)
}

func run(_ sem: Semaphore, _ m: Mutex<Int>) {
    scoped {
        print("working")
    } onExit: {
        recordDone()
        sem.release()
        m.unlock()
    }
}
"#,
    );

    // Reject parking inside `onExit` transitively through a helper!
    assert_reject(
        r#"
import tasks
func flush() { tasks.sleep(milliseconds: 10) }
func finish() { flush() }
func bad() {
    scoped {
        assert(true)
    } onExit: {
        finish()
    }
}
"#,
        "can suspend/park",
    );

    // Reject `while` loop, recursion, open trait, and dropping `[Subscription]` in `onExit`!
    assert_reject(
        r#"
func bad(_ cond: Bool) {
    scoped {
        assert(true)
    } onExit: {
        while cond {}
    }
}
"#,
        "without a proven bound",
    );

    assert_reject(
        r#"
trait Finishable { func finish() }
func run<T: Finishable>(_ item: T) {
    scoped {
        assert(true)
    } onExit: {
        item.finish()
    }
}
"#,
        "unverified target",
    );

    assert_reject(
        r#"
class Subscription { var active: Bool }
impl Drop for Subscription {
    func drop() { self.active = false }
}
func bad(_ subs: [Subscription]) {
    var list = subs
    scoped {
        assert(true)
    } onExit: {
        list = []
    }
}
"#,
        "unbounded `Drop` teardown",
    );

    // Indirect `scoped(_:onExit:)` passed to higher-order `exercise(plain)` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`)!
    assert_ok(
        r#"
let count = Atomic(0)
func waitForEvent() { print("wait") }
func countFinished() { let _ = count.add(1) }

func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { countFinished() })
}

func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
}
"#,
    );

    // Indirect `scoped(_:onExit:)` with parking second argument REJECTED!
    assert_reject(
        r#"
func waitForEvent() { print("wait") }
func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { waitForEvent() })
}
func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
}
"#,
        "can suspend/park",
    );

    // User-defined `tools.scoped` is NOT prelude `scoped` (recognized strictly by `DefId`!):
    // so parking in its `onExit:` is ALLOWED!
    let tools = ModuleInput {
        name: "tools".to_string(),
        package_name: None,
        files: vec![(
            "tools.finch".to_string(),
            "pub func scoped(_ body: () -> Void, onExit: () -> Void) {\n    body()\n    onExit()\n}\n"
                .to_string(),
        )],
    };
    let caller = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import tools\nfunc main() {\n    tools.scoped { print(1) } onExit: { print(2) }\n}\n"
                .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![tools, caller],
            external_modules: vec![],
        },
        SemaConfig::default(),
    );
    assert!(
        out.is_ok(),
        "user `tools.scoped` should not trigger prelude exit checks: {:#?}",
        out.diagnostics.diagnostics()
    );

    // `Drop.drop` allows `self.slot.disable()`, rejects `self` resurrection & parking!
    assert_ok(
        r#"
class Slot { var active: Bool }
impl Slot { func disable() { self.active = false } }
class Sub { let slot: Slot }
impl Drop for Sub {
    func drop() { self.slot.disable() }
}
"#,
    );

    assert_reject(
        r#"
class Sub { var active: Bool }
func save(_ s: Sub) {}
impl Drop for Sub {
    func drop() { save(self) }
}
"#,
        "resurrection of dying `self`",
    );

    assert_reject(
        r#"
class Sub { var active: Bool }
impl Drop for Sub {
    func drop() { print("dropping") }
}
"#,
        "can suspend/park",
    );
}

#[test]
fn meta_summary_roundtrip_compatibility_and_incremental_invalidation() {
    let v1 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int { n + 1 }

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum1 = v1
        .emit_module_summary(v1.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    let json = sum1.to_json().unwrap();
    let parsed = ModuleSummary::from_json(&json).unwrap();
    assert_eq!(sum1, parsed);
    assert!(
        parsed
            .verify_compatibility(SupportedTarget::MacOsArm64)
            .is_ok()
    );
    // Mismatched target must be rejected!
    assert!(
        parsed
            .verify_compatibility(SupportedTarget::LinuxX86_64)
            .is_err()
    );

    // Tampered fingerprint must be rejected!
    let mut tampered = parsed.clone();
    tampered.identity.fingerprint ^= 1;
    assert!(
        tampered
            .verify_compatibility(SupportedTarget::MacOsArm64)
            .is_err()
    );

    // Editing a private function body with unchanged public interface/effects leaves fingerprint IDENTICAL!
    let v2 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int { n + 2 }

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum2 = v2
        .emit_module_summary(v2.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    assert!(!sum2.invalidates_downstream(&sum1));

    // Changing private helper to PARK (`print`) changes `compute`'s exported `ExitEffectSummary`
    // -> MUST invalidate downstream callers!
    let v3 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int {
    print(n)
    return n + 1
}

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum3 = v3
        .emit_module_summary(v3.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    assert!(sum3.invalidates_downstream(&sum1));

    // Separate compilation: downstream module importing `sum3` via `.meta` -> `ExternalModuleSummary`
    // MUST reject calling `main.compute` inside `onExit:`!
    let ext = sum3.to_external_module_summary();
    let mut renamed_ext = ext;
    renamed_ext.module_name = "lib".to_string();
    let client = ModuleInput {
        name: "client".to_string(),
        package_name: None,
        files: vec![(
            "client.finch".to_string(),
            r#"
import lib
func bad(_ p: lib.Point) {
    scoped {
        assert(true)
    } onExit: {
        let _ = lib.compute(p)
    }
}
"#
            .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "client_pkg".to_string(),
            root_module_name: "client".to_string(),
            modules: vec![client],
            external_modules: vec![renamed_ext],
        },
        SemaConfig::default(),
    );
    assert!(
        !out.is_ok(),
        "separately compiled parking helper imported via `.meta` must be rejected in `onExit:`!"
    );
}

/// Regression: `ty_has_drop` must not recurse forever on recursive nominal types
/// (`[TomlValue]`, `[Asn1Value]`) when checking assignments for implicit `Drop` teardown.
#[test]
fn reassigning_recursive_enum_collections_terminates() {
    assert_ok(
        r#"
enum Value {
    case number(Int)
    case list([Value])
    case table([(String, Value)])
}
struct Node {
    var children: [Node]
}
struct Holder {
    var items: [Value]
}
func rebuild() -> Int {
    var items: [Value] = [.number(1), .list([.number(2)])]
    items = [.table([("k", .number(3))])]
    var nodes: [Node] = [Node(children: [])]
    nodes = [Node(children: [Node(children: [])])]
    var holder = Holder(items: items)
    holder.items = []
    return items.count + nodes.count + holder.items.count
}
func main() { print(rebuild()) }
"#,
    );

    // A recursive enum that genuinely reaches a `Drop` class is still rejected
    // when its collection is overwritten inside `onExit`.
    assert_reject(
        r#"
class Subscription { var active: Bool }
impl Drop for Subscription {
    func drop() { self.active = false }
}
enum Tree {
    case leaf(Subscription)
    case branch([Tree])
}
func bad(_ trees: [Tree]) {
    var list = trees
    scoped {
        assert(true)
    } onExit: {
        list = []
    }
}
"#,
        "unbounded `Drop` teardown",
    );
}
