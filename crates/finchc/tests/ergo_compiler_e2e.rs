//! End-to-end native execution tests for:
//! 1. Explicit generic type arguments on qualified/unqualified type receivers & static calls
//!    (`sync.ConcurrentSet<String>.new()`, `sync.ConcurrentMap<String, String>.new()`,
//!    `ConcurrentSet<String>.from(...)`, `pkg.Box<Int>(value: 7)`).
//! 2. Synthesized `Encode` & `Decode` for structs containing `[T]`, `[String: V]`, and `Float64`.
//! 3. Fallible stream pipeline combinators: `.tryMap`, `.tryParMap`, `.tryParMapOrdered`.
//! 4. `for a in record.attrs` + string interpolation with `Display` field (no `MIR009`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::process::Command;

use tempfile::TempDir;

pub mod common;
use common::{build_finch_profile, run_bounded, runtime_lib, workspace_root};

fn run_finch_process(name: &str, src: &str) -> std::process::Output {
    run_finch_profile(name, src, false)
}

fn run_finch_profile(name: &str, src: &str, release: bool) -> std::process::Output {
    let (_dir, bin_path) = build_finch_profile(name, src, release);
    run_bounded(
        &mut Command::new(bin_path),
        std::time::Duration::from_secs(15),
    )
}

fn run_finch(name: &str, src: &str) -> Vec<String> {
    let out = run_finch_process(name, src);
    assert!(
        out.status.success(),
        "{name} exited with {:?}:\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn check_finch_fails(name: &str, src: &str) -> String {
    let root = workspace_root();
    let dir = TempDir::new().expect("tempdir");
    let src_path = dir.path().join(format!("{name}.finch"));
    fs::write(&src_path, src).expect("write source");
    let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(["check", src_path.to_str().unwrap(), "--no-cache"])
        .current_dir(&root)
        .output()
        .expect("run finchc check");
    assert!(
        !out.status.success(),
        "expected {name} to fail type-checking, but it succeeded"
    );
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn match_arm_returns_bypass_the_join_in_both_profiles() {
    let src = r#"
func unwrap(_ x: Int?) -> Int {
    match x {
        case let .some(value) => { return value }
        case .none => { return -1 }
    }
}
func adjust(_ x: Int?) -> Int {
    let value = match x {
        case .none => { return -2 }
        case let .some(n) => n
    }
    return value + 1
}
func double(_ x: Int?) -> Int {
    let value = match x {
        case let .some(n) => n
        case .none => { return -3 }
    }
    return value * 2
}
func run(_ body: (Bool) -> Void) { body(true) }
func choose<T>(_ body: (Bool) -> T) -> T { body(false) }
func main() {
    print(unwrap(.some(5)))
    print(unwrap(nil))
    print(adjust(.some(5)))
    print(adjust(nil))
    print(double(.some(5)))
    print(double(nil))
    run { flag in
        if flag { return } else { return }
    }
    let picked = choose { flag in
        match flag {
            case true => {
                let check: () -> Bool = { return true }
                precondition(check())
                return 4
            }
            case false => { return 8 }
        }
    }
    print(picked + 1)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("match_arm_returns", src, release);
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(out.stdout, b"5\n-1\n6\n-2\n10\n-3\n9\n");
    }
}

#[test]
fn optional_receiver_and_numeric_inputs_are_evaluated_once() {
    let src = r#"
class Probe {
    var receivers: Int
    var arguments: Int
}
impl Probe {
    func next(_ ready: Bool) -> [Int]? {
        self.receivers += 1
        if ready { return .some([42]) }
        return nil
    }
    func value() -> Int {
        self.arguments += 1
        return 42
    }
}
func main() {
    let p = Probe(receivers: 0, arguments: 0)
    print(p.next(false)?.contains(p.value()) ?? false)
    print(p.next(true)?.contains(p.value()) ?? false)
    print(p.receivers)
    print(p.arguments)
    print(Int(UInt8(exactly: p.value()) ?? 0))
    print(Float64(3.5) == 3.5)
    print(p.arguments)
}
"#;
    assert_eq!(
        run_finch("call_order", src),
        ["false", "true", "2", "1", "42", "true", "2"]
    );
}

#[test]
fn malformed_intrinsic_calls_get_source_diagnostics() {
    for expr in [
        "Int()",
        "UInt8(1, 2)",
        "Float64(exactly: 2)",
        "Float64(truncatingIfNeeded: 1)",
        "Int(truncatingIfNeeded: 2.5)",
        "Int(truncatingIfNeeded: true)",
        "Float64(\"bad\")",
        "Int(exactly: 1.5)",
        "Int(unrelated: 42)",
        "Semaphore(1, 2)",
        "Mutex<Int>()",
        "Mutex<Int>(\"bad\")",
        "Service<Int>(4)",
    ] {
        let diag = check_finch_fails("bad_call", &format!("func main() {{ let _ = {expr} }}"));
        assert!(
            diag.contains("bad_call.finch") && !diag.contains("E9001"),
            "{expr}: {diag}"
        );
    }
}

#[test]
fn memberwise_labels_skip_defaults_of_the_same_type() {
    let lines = run_finch(
        "initializer_labels",
        r#"
struct Pair { let first: Int = 1
              let second: Int = 2 }
class Record { let first: Int = 3
               let second: Int = 4 }
actor Desk {
    var reserved: [String: Int] = [:]
    var available: [String: Int] = [:]
}
impl Desk {
    func check() -> Bool { self.reserved.isEmpty && self.available["X"] == .some(5) }
}
func main() {
    let pair = Pair(second: 9)
    let record = Record(second: 8)
    let desk = Desk(available: ["X": 5])
    print(pair.first * 10 + pair.second)
    print(record.first * 10 + record.second)
    print(desk.check())
}
"#,
    );
    assert_eq!(lines, ["19", "38", "true"]);
}

#[test]
fn explicit_generic_receiver_static_calls_and_comparison_backtrack() {
    let src = r#"
import sync

struct Pair {
    let a: Int
    let b: Int
}

struct Box<T> {
    let value: T
}

func main() {
    let seenDirs = sync.ConcurrentSet<String>.new()
    _ = seenDirs.insert("/tmp")
    _ = seenDirs.insert("/var")
    assert(seenDirs.contains("/tmp"))
    assert(!seenDirs.contains("/etc"))

    let accepted = sync.ConcurrentMap<String, String>.new()
    _ = accepted.set("k1", "v1")
    if let v = accepted.get("k1") {
        assert(v == "v1")
    } else {
        assert(false)
    }

    let s = ConcurrentSet<String>.from(["a", "b"])
    assert(s.contains("a"))
    assert(s.contains("b"))

    let b = Box<Int>(value: 7)
    assert(b.value == 7)

    // Ensure `<` in `a.b < c.d` still parses as binary comparison!
    let p = Pair(a: 1, b: 2)
    let q = Pair(a: 3, b: 4)
    assert(p.b < q.a)
    assert(!(q.b < p.a))

    print("ok-generics")
}
"#;
    let lines = run_finch("ergo_generics", src);
    assert_eq!(lines, vec!["ok-generics"]);

    // Reject wrong arity and unsatisfied Send/Hashable bound.
    let err_arity = check_finch_fails(
        "ergo_generics_arity",
        r#"
import sync
func main() {
    let bad = sync.ConcurrentSet<String, Int>.new()
    _ = bad
}
"#,
    );
    assert!(
        err_arity.contains("E0367") || err_arity.contains("generic argument"),
        "unexpected arity diagnostic:\n{err_arity}"
    );

    let err_bound = check_finch_fails(
        "ergo_generics_bound",
        r#"
import sync
class LocalOnly {
    var x: Int
}
func main() {
    let bad = sync.ConcurrentSet<LocalOnly>.new()
    _ = bad
}
"#,
    );
    assert!(
        err_bound.contains("E0368") || err_bound.contains("bound"),
        "unexpected bound diagnostic:\n{err_bound}"
    );
}

#[test]
fn synthesized_json_encode_decode_array_map_float() {
    let src = r#"
import json

struct ArchivedEntry: Encode, Decode {
    pub let url: String
    pub let status: Int
    pub let ratio: Float64
}

struct ArchiveManifest: Encode, Decode {
    pub let entries: [ArchivedEntry]
    pub let labels: [String: String]
    pub let matrix: [[Int]]
    pub let score: Float64
}

func run() -> Result<Int, JsonError> {
    let e1 = ArchivedEntry(url: "https://a.test", status: 200, ratio: 0.75)
    let e2 = ArchivedEntry(url: "https://b.test", status: 404, ratio: 0.0)
    let manifest = ArchiveManifest(
        entries: [e1, e2],
        labels: ["env": "prod", "region": "us"],
        matrix: [[1, 2], [3]],
        score: 9.5
    )
    let encoded = json.encode(manifest)?
    let decoded: ArchiveManifest = json.decode(encoded)?
    assert(decoded.entries.count == 2)
    assert(decoded.entries[0].url == "https://a.test")
    assert(decoded.entries[0].status == 200)
    assert(decoded.entries[0].ratio == 0.75)
    assert(decoded.entries[1].url == "https://b.test")
    assert(decoded.entries[1].status == 404)
    assert(decoded.entries[1].ratio == 0.0)
    assert(decoded.score == 9.5)
    assert(decoded.matrix.count == 2)
    assert(decoded.matrix[0][0] == 1)
    assert(decoded.matrix[0][1] == 2)
    assert(decoded.matrix[1][0] == 3)
    if let env = decoded.labels["env"] {
        assert(env == "prod")
    } else {
        assert(false)
    }
    if let reg = decoded.labels["region"] {
        assert(reg == "us")
    } else {
        assert(false)
    }
    return .ok(decoded.entries.count)
}

func main() {
    match run() {
        case .ok(n) => print(n)
        case .err(_) => assert(false)
    }
}
"#;
    let lines = run_finch("ergo_codec", src);
    assert_eq!(lines, vec!["2"]);
}

#[test]
fn stream_try_map_try_par_map_and_ordered() {
    let src = r#"
import streams

func main() {
    let inputs: [Result<Int, String>] = [.ok(2), .err("bad"), .ok(5), .ok(0)]

    // 1. tryMap: .ok flows through, .err short-circuits unchanged, new .err emitted.
    let s1 = inputs.stream().tryMap { n -> Result<Int, String> in
        if n == 0 {
            return .err("zero")
        }
        return .ok(n * 10)
    }
    let out1 = s1.toArray()
    assert(out1.count == 4)
    match out1[0] {
        case .ok(v) => assert(v == 20)
        case .err(_) => assert(false)
    }
    match out1[1] {
        case .err(e) => assert(e == "bad")
        case .ok(_) => assert(false)
    }
    match out1[2] {
        case .ok(v) => assert(v == 50)
        case .err(_) => assert(false)
    }
    match out1[3] {
        case .err(e) => assert(e == "zero")
        case .ok(_) => assert(false)
    }

    // 2. tryParMapOrdered: preserves order across .ok and .err.
    let s2 = inputs.stream().tryParMapOrdered(limit: 4) { n -> Result<Int, String> in
        return .ok(n + 1)
    }
    let out2 = s2.toArray()
    assert(out2.count == 4)
    match out2[0] {
        case .ok(v) => assert(v == 3)
        case .err(_) => assert(false)
    }
    match out2[1] {
        case .err(e) => assert(e == "bad")
        case .ok(_) => assert(false)
    }
    match out2[2] {
        case .ok(v) => assert(v == 6)
        case .err(_) => assert(false)
    }
    match out2[3] {
        case .ok(v) => assert(v == 1)
        case .err(_) => assert(false)
    }

    // 3. tryParMap: concurrent, unordered.
    let s3 = inputs.stream().tryParMap(limit: 2, maxInFlight: 8) { n -> Result<Int, String> in
        return .ok(n * 2)
    }
    var okSum = 0
    var errCount = 0
    for item in s3 {
        match item {
            case .ok(v) => {
                okSum = okSum + v
            }
            case .err(e) => {
                assert(e == "bad")
                errCount = errCount + 1
            }
        }
    }
    assert(okSum == 14)
    assert(errCount == 1)

    print("ok-trymap")
}
"#;
    let lines = run_finch("ergo_try_map", src);
    assert_eq!(lines, vec!["ok-trymap"]);

    // Reject tryMap on non-Result stream.
    let err_non_res = check_finch_fails(
        "ergo_try_map_non_res",
        r#"
import streams
func main() {
    let s = [1, 2, 3].stream().tryMap { x -> Result<Int, String> in .ok(x) }
    _ = s
}
"#,
    );
    assert!(
        err_non_res.contains("Stream<Result<T, E>>") || err_non_res.contains("E0371"),
        "unexpected non-Result diagnostic:\n{err_non_res}"
    );
}

#[test]
fn for_loop_string_interpolation_with_display_field_no_mir009() {
    let src = r#"
enum AttrValue {
    case text(String)
    case num(Int)
}

impl Display for AttrValue {
    func description() -> String {
        match self {
            case .text(s) => s
            case .num(n) => f"{n}"
        }
    }
}

struct Attr {
    let key: String
    let value: AttrValue
}

struct Record {
    let attrs: [Attr]
}

func formatRecord(_ record: Record) -> String {
    var out = "rec"
    for a in record.attrs {
        out = out + f" {a.key}={a.value}"
    }
    return out
}

func main() {
    let r = Record(attrs: [
        Attr(key: "host", value: .text("localhost")),
        Attr(key: "port", value: .num(8080))
    ])
    print(formatRecord(r))
}
"#;
    let lines = run_finch("ergo_for_interp", src);
    assert_eq!(lines, vec!["rec host=localhost port=8080"]);
}

#[test]
fn both_children_enter_before_the_first_actor_reply_is_unwrapped() {
    let lines = run_finch(
        "race",
        r#"import tasks

actor Flight {
    var remaining: Int
}
impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }
    func seatsLeft() -> Int { self.remaining }
}
func book(_ flight: Flight, _ ready: Atomic<Int>) -> Flight? {
    _ = ready.add(1)
    while ready.read() < 2 {
        tasks.yieldNow()
    }
    return flight.reserve()
}
func main() {
    let flight = Flight(remaining: 1)
    let ready = Atomic(0)
    par let first = book(flight, ready).isSome
    par let second = book(flight, ready).isSome
    precondition(first != second)
    precondition(flight.seatsLeft() == 0)
    print("One booking")
}"#,
    );
    assert_eq!(lines, ["One booking"]);
}

#[test]
fn move_into_forwarder_then_return_to_new_owner_and_move_again() {
    let lines = run_finch(
        "transfer",
        r#"class Flight { var remaining: Int }

func reserve(_ flight: Flight) -> (Flight, Bool) {
    if flight.remaining == 0 { return (flight, false) }
    flight.remaining -= 1
    return (flight, true)
}
func dispatch(_ input: Flight) -> (Flight, Bool) {
    par let reply = reserve(move input)
    return reply
}
func main() {
    let initial = Flight(remaining: 1)
    let alias = initial
    precondition(alias.remaining == 1)
    let (updated, sold) = dispatch(move initial)
    par let next = reserve(move updated)
    let (last, again) = next
    precondition(sold && !again && last.remaining == 0)
    print("Sold out")
}"#,
    );
    assert_eq!(lines, ["Sold out"]);
}

#[test]
fn variadics_pass_one_owned_array_with_zero_one_or_many_elements() {
    let lines = run_finch(
        "variadic",
        r#"func join(_ parts: String...) -> String { parts.join("/") }
func count<T>(_ items: T...) -> Int { items.count }
func main() {
    let owned = "sta" + "te"
    precondition(join() == "")
    precondition(join(owned) == "state")
    precondition(join("one", owned, "last") == "one/state/last")
    precondition(count(1, 2, 3) == 3)
    par let result = join("dir", owned, "path")
    precondition(result == "dir/state/path")
    print(owned)
}"#,
    );
    assert_eq!(lines, ["state"]);
}

#[test]
fn actor_join_cycle_reports_the_waiting_and_holding_calls() {
    let out = run_finch_process(
        "wait_cycle",
        r#"actor Desk { var n: Int }
impl Desk {
    func read() -> Int { self.n }
    func waitForMe() -> Int {
        par let child = self.read()
        return child
    }
}
func main() {
    let office = Desk(n: 1)
    print(office.waitForMe())
}"#,
    );
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("trap: deadlock"), "{error}");
    assert!(error.contains("wait_cycle.finch:5:25"), "{error}");
    assert!(error.contains("wait_cycle.finch:11:11"), "{error}");
}

#[test]
fn noncopyable_storage_borrow_move_and_replacement_on_one_worker() {
    let lines = run_finch(
        "storage_lifetime",
        r#"
import tasks
import sync

class Totals {
    let count: Atomic<Int>
    let seats: Mutex<Int>
}
impl Totals {
    init(count: Atomic<Int>, seats: Mutex<Int>) {
        self.count = count
        self.seats = seats
    }
}
func bump(_ count: Atomic<Int>) -> Int { count.add(1) }
func makeSeats() -> Mutex<Int> { let seats = Mutex(5)
                                  return seats }
func consume(_ seats: Mutex<Int>) -> Int { seats.read() }
func keep(_ count: Atomic<Int>, _ seats: Mutex<Int>) -> Totals {
    Totals(count: move count, seats: move seats)
}
func main() {
    tasks.withPool(limit: 1) {
        let count = Atomic(0)
        par let a = bump(count)
        par let b = bump(count)
        print(a + b)
        var seats = makeSeats()
        print(consume(seats))
        seats = Mutex(7)
        let totals = keep(move count, move seats)
        let same = totals
        withScope { scope in
            scope.spawn { _ = bump(same.count) }
            scope.spawn { _ = totals.seats.update { n in n - 1 } }
        }
        print(totals.count.read())
        print(consume(same.seats))
        par let fresh = makeSeats()
        print(consume(move fresh))
    }
}
"#,
    );
    assert_eq!(lines, ["3", "5", "3", "6", "5"]);
}

#[test]
fn actor_serves_more_callers_than_mailbox_slots_without_losing_replies() {
    // The first task holds the turn until 192 callers have reached the
    // gate. Its mailbox holds only 64 requests. Yield between the read
    // and write so a turn released on suspension would duplicate numbers.
    let src = r#"
import tasks

class Start { let ready: Atomic<Int> }
actor Gate {
    var served: Int
}

impl Gate {
    func take(_ start: Start) -> Int {
        while start.ready.read() < 192 {
            tasks.yieldNow()
        }
        let next = self.served + 1
        tasks.yieldNow()
        self.served = next
        return next
    }

    func count() -> Int { self.served }
}

func ticket(_ gate: Gate, _ start: Start) -> Int {
    gate.take(start)
}

func main() {
    let gate = Gate(served: 0)
    let start = Start(ready: Atomic(0))
    let empty: [Int] = []
    let replies = Mutex(empty)
    withScope { scope in
        for _ in 0..<192 {
            scope.spawn {
                _ = start.ready.add(1)
                let number = ticket(gate, start)
                _ = replies.update { numbers in numbers.appending(number) }
            }
        }
    }
    precondition(gate.count() == 192)
    let ordered = replies.read().sorted()
    precondition(ordered.count == 192)
    for i in 0..<ordered.count {
        precondition(ordered[i] == i + 1)
    }
    print(ordered.count)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("actor_mailbox_pressure", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"192\n");
    }
}

#[test]
fn actor_turn_covers_suspension_and_shared_desks_allow_parallel_checks() {
    // An explicit gate controls the order. No assertion depends on a timer,
    // on which worker starts first, or on a particular scheduling policy.
    let src = r#"
import sync
import tasks

class Eligibility {
    let entered: Atomic<Int>
    let resume: Atomic<Int>
}
impl Eligibility {
    init() {
        self.entered = Atomic(0)
        self.resume = Atomic(0)
    }
    func check(_ customer: Int) {
        if customer == 1 {
            _ = self.entered.add(1)
            while self.resume.read() == 0 { tasks.yieldNow() }
        }
    }
    func waitForCheck() {
        while self.entered.read() == 0 { tasks.yieldNow() }
    }
    func finish() { _ = self.resume.add(1) }
}
actor Desk {
    var seats: Int
    let gate: Eligibility
}
impl Desk {
    func request(_ customer: Int) -> Bool {
        self.gate.check(customer)
        if self.seats == 0 { return false }
        self.seats -= 1
        return true
    }
}
actor Flight { var seats: Int }
impl Flight {
    func reserve() -> Bool {
        if self.seats == 0 { return false }
        self.seats -= 1
        return true
    }
}
class Agent {
    let gate: Eligibility
    let flight: Flight
}
impl Agent {
    func request(_ customer: Int) -> Bool {
        self.gate.check(customer)
        return self.flight.reserve()
    }
}
class LockedAgent {
    let gate: Eligibility
    let seats: Mutex<Int>
}
impl LockedAgent {
    func request(_ customer: Int) -> Bool {
        self.gate.check(customer)
        return self.seats.withLock { left in
            if left == 0 { return (left, false) }
            return (left - 1, true)
        }
    }
}
func actorTurn() {
    let gate = Eligibility()
    let desk = Desk(seats: 1, gate: gate)
    par let first = desk.request(1)
    gate.waitForCheck()
    par let second = desk.request(2)
    gate.finish()
    precondition(first && !second)
}
func narrowTurn() {
    let desk = Agent(gate: Eligibility(), flight: Flight(seats: 1))
    par let first = desk.request(1)
    desk.gate.waitForCheck()
    precondition(desk.request(2))
    desk.gate.finish()
    precondition(!first)
}
func narrowLock() {
    let desk = LockedAgent(gate: Eligibility(), seats: Mutex(1))
    par let first = desk.request(1)
    desk.gate.waitForCheck()
    precondition(desk.request(2))
    desk.gate.finish()
    precondition(!first)
}
func main() {
    actorTurn()
    narrowTurn()
    narrowLock()
    print("one seat per desk")
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("desk_checks", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "one seat per desk"
        );
    }
}

#[test]
fn joined_result_moves_into_another_child_and_drops_exactly_once() {
    let source = r#"
import sync
import tasks

let drops = Atomic(0)
class Parcel { var n: Int }
impl Drop for Parcel {
    func drop() { _ = drops.add(1) }
}
func forward(_ parcel: Parcel) -> Parcel {
    parcel.n += 1
    return parcel
}
func finish(_ parcel: Parcel, fail: Bool) -> Result<Int, String> {
    if fail { return .err("stop") }
    return .ok(parcel.n)
}
func run(fail: Bool) -> Result<Int, String> {
    par let a = Parcel(n: 1)
    par let b = forward(move a)
    precondition(b.n == 2)
    par let n = finish(move b, fail: fail)?
    return .ok(n)
}
func check() {
    for _ in 0..<10 {
        precondition(run(fail: false) == .ok(2))
        precondition(run(fail: true) == .err("stop"))
    }
}
func main() {
    check()
    print(drops.read())
    tasks.withPool(limit: 1) { check() }
    print(drops.read())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("joined_result_transfer", source, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"20\n40\n");
    }
}

#[test]
fn unread_child_results_and_unstarted_transfers_release_their_payloads() {
    // Cover a move before a later argument fails, rejected or cancelled
    // children, unread values on worker and inline paths, and multiple
    // simultaneous failures. Each object must reach Drop exactly once.
    let src = r#"
import sync
import tasks
import time

let releases = Atomic(0)
let entered = Atomic(0)

class Flight { var remaining: Int }
impl Drop for Flight {
    func drop() { let _ = releases.add(1) }
}
class Receipt { let number: Int }
impl Drop for Receipt {
    func drop() { let _ = releases.add(1) }
}

func failure() -> Result<Int, Int> { .err(9) }
func accept(_ flight: Flight, _ receipt: Int) -> Int { flight.remaining + receipt }
func failAfterMove() -> Result<Int, Int> {
    let flight = Flight(remaining: 3)
    return .ok(accept(move flight, failure()?))
}
func same(_ flight: Flight) -> Flight { flight }
func discardPrivateResult() {
    let flight = Flight(remaining: 5)
    par let unclaimed = same(move flight)
}
func makeLock() -> Mutex<Receipt> {
    Mutex(Receipt(number: 7))
}
func discardLockResult() {
    par let unclaimed = makeLock()
}
func replaceLock() {
    var storage = makeLock()
    storage = makeLock()
    precondition(storage.read().number == 7)
}
func stopChild(_ flight: Flight, _ stop: tasks.Cancellation) -> Flight {
    let _ = entered.add(1)
    stop.cancel()
    tasks.sleep(time.Duration.minutes(1))
    return flight
}
func cancelTransfer() {
    let stop = tasks.Cancellation()
    let result: Result<Void, CancellationError<Never>> = tasks.withCancellation(stop) {
        par let flight = Flight(remaining: 1)
        par let interrupted = stopChild(move flight, stop)
        let _ = interrupted
        return .ok(())
    }
    precondition(result.isErr)
}
func duplicate(_ flight: Flight) -> (Flight, Flight) { (flight, flight) }
func discardPair() {
    let flight = Flight(remaining: 9)
    par let unread = duplicate(move flight)
}
func discardInline() {
    tasks.withPool(limit: 1) {
        discardPrivateResult()
        discardLockResult()
        discardPair()
    }
}
func sendFailure(_ receipt: Receipt) -> Result<Int, Receipt> {
    .err(receipt)
}
func blockedParent() -> Result<Int, Receipt> {
    let receipt = Receipt(number: 13)
    par let unread = sendFailure(receipt)?
    tasks.sleep(time.Duration.minutes(1))
    return .ok(42)
}
func checkFailure() {
    match blockedParent() {
    case .err(let receipt) => print(receipt.number)
    case .ok(_) => precondition(false)
    }
}
func competingErrors() -> Result<Int, Receipt> {
    let one = Receipt(number: 1)
    let two = Receipt(number: 2)
    par let a = sendFailure(one)?
    par let b = sendFailure(two)?
    return .ok(a + b)
}
func deliverToClosure() {
    let flight = Flight(remaining: 5)
    withScope { scope in
        scope.spawn { precondition(accept(move flight, 1) == 6) }
    }
}
func race() {
    precondition(competingErrors().isErr)
}
func main() {
    precondition(failAfterMove() == .err(9))
    print(releases.read())
    discardPrivateResult()
    print(releases.read())
    discardLockResult()
    print(releases.read())
    replaceLock()
    print(releases.read())
    cancelTransfer()
    print(entered.read())
    print(releases.read())
    discardInline()
    print(releases.read())
    checkFailure()
    print(releases.read())
    tasks.withPool(limit: 1) { checkFailure() }
    print(releases.read())
    for _ in 0..<25 { race() }
    print(releases.read())
    deliverToClosure()
    print(releases.read())
}

"#;
    for release in [false, true] {
        let out = run_finch_profile("child_lifetimes", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .collect::<Vec<_>>(),
            [
                "1", "2", "3", "5", "1", "6", "9", "13", "10", "13", "11", "61", "62"
            ]
        );
    }
}

#[test]
fn noncopyable_storage_rejects_aliases_and_early_transfers() {
    let copy = check_finch_fails(
        "copy_counter",
        "func main() { let c = Atomic(0)\n let alias = c\n print(alias.read()) }",
    );
    assert!(copy.contains("E0442"), "{copy}");
    let loan = check_finch_fails(
        "move_counter_early",
        r#"
func call(_ c: Atomic<Int>) -> Int { c.read() }
func main() {
    let count = Atomic(0)
    par let first = call(count)
    print(call(move count))
    print(first)
}
"#,
    );
    assert!(loan.contains("E0412"), "{loan}");
}

#[test]
fn module_counter_uses_one_shared_cell_per_declaration() {
    let lines = run_finch(
        "module_counters",
        r#"let hits = Atomic(0)
let independent = Atomic(0)

func count() -> Int { hits.add(1) }
func total() -> Int { hits.read() }

func main() {
    par let a = count()
    par let b = count()
    precondition(a + b == 3)
    precondition(total() == 2)
    precondition(independent.read() == 0)
    print(hits.read())
}"#,
    );
    assert_eq!(lines, ["2"]);
}

#[test]
fn actor_releases_private_aliases_before_next_turn() {
    let lines = run_finch(
        "nested_actor",
        r#"class Count { var n: Int }
actor Desk { let count: Count }
impl Desk {
    func read() -> Int { self.count.n }
    func inc() -> Int {
        let c = self.count
        c.n += 1
        return self.read()
    }
}
func main() {
    let count = Count(n: 0)
    let d = Desk(count: move count)
    par let a = d.inc()
    par let b = d.inc()
    precondition(a + b == 3)
    print(d.read())
}"#,
    );
    assert_eq!(lines, ["2"]);
}

#[test]
fn native_entry_calls_zero_argument_overload_even_when_declared_last() {
    let program = r#"
func main(_ n: Int) -> Int { n * 2 }
func main() -> Result<Void, String> {
    print(main(21))
    return .ok(())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("overloaded_main", program, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"42\n");
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn result_main_sets_process_status_and_keeps_stdout_separate() {
    let failure = r#"
class Issue { let reason: String }
impl Display for Issue {
    func description() -> String { "archive failed: " + self.reason }
}
func save() -> Result<Int, Issue> { .err(Issue(reason: "disk full")) }
func main() -> Result<Void, Issue> {
    print("starting")
    let n = save()?
    print(n)
    return .ok(())
}
"#;
    for release in [false, true] {
        for (name, src, code, stdout, stderr) in [
            (
                "main_err",
                failure,
                1,
                "starting\n",
                "archive failed: disk full\n",
            ),
            (
                "main_text",
                r#"func main() -> Result<Void, String> { .err("missing") }"#,
                1,
                "",
                "missing\n",
            ),
            (
                "main_ok",
                r#"func main() -> Result<String, String> { .ok("saved") }"#,
                0,
                "",
                "",
            ),
            ("main_int", "func main() -> Int { 7 }", 7, "", ""),
        ] {
            let out = run_finch_profile(name, src, release);
            assert_eq!(out.status.code(), Some(code), "{name}: {out:?}");
            assert_eq!(out.stdout, stdout.as_bytes(), "{name}");
            assert_eq!(out.stderr, stderr.as_bytes(), "{name}");
        }
    }
}

#[test]
fn actor_reuses_its_turn_via_a_local_name_but_children_enter_normally() {
    let src = r#"
class Seats { var available: Int }
actor Flight { let seats: Seats }
impl Flight {
    func claim(_ state: Seats) -> Bool {
        if state.available == 0 { return false }
        state.available -= 1
        return true
    }
    func reserve() -> Bool {
        let desk = self
        return desk.claim(self.seats)
    }
    func remaining() -> Int { self.seats.available }
}
func main() {
    let inventory = Seats(available: 1)
    let flight = Flight(seats: move inventory)
    par let a = flight.reserve()
    par let b = flight.reserve()
    precondition(a != b)
    print(flight.remaining())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("actor_same_turn_via_alias", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"0\n");
    }
}

#[test]
fn cursor_identity_through_aliases_and_generic_helpers() {
    let result = run_finch(
        "cursor_identity_through_aliases_and_generic_helpers",
        r#"
class Countdown { var left: Int }
impl Cursor for Countdown {
    func next() -> Int? {
        if self.left <= 0 { return nil }
        self.left -= 1
        return .some(self.left + 1)
    }
}
struct Numbers { let start: Int }
impl Sequence for Numbers {
    func iter() -> Countdown { Countdown(left: self.start) }
}

func first<S: Iterable>(_ source: S) -> S.Item? {
    for item in source { return .some(item) }
    return nil
}
func take<S: Sequence>(_ items: S, count: Int) -> [S.Item] {
    let it = items.iter()
    var result: [S.Item] = []
    while result.count < count {
        guard let item = it.next() else { break }
        result = result.appending(item)
    }
    return result
}
func next<C: Cursor>(_ source: C) -> C.Item? {
    let same: C = source.iter()
    return same.next()
}
func generic<S: Iterable>(_ source: S) -> S.Iter.Item? {
    withScope { scope in
        let it = source.cursor(in: scope)
        return it.next()
    }
}
func read<S: Sequence>(_ source: S) -> S.Item? {
    source.withCursor { it in first(it) }
}
func main() {
    let items = [10, 20, 30, 40]
    let it = items.iter()
    let alias = it.iter()
    print(next(it).unwrapOr(0))
    for n in alias { print(n)
                     break }
    print(first(it).unwrapOr(0))
    let remaining: [Int] = take(it, count: 2)
    precondition(remaining == [40])
    precondition(first(items) == .some(10))
    precondition(generic(items) == .some(10))
    let nums = Numbers(start: 3)
    precondition(nums.iter().next() == .some(3))
    precondition(read(nums) == .some(3))
    precondition(first(nums) == .some(3))
    precondition(take(nums, count: 1) == [3])
}
"#,
    );
    assert_eq!(result, ["10", "20", "30"]);
}

#[test]
fn iterable_snapshots_unicode_unordered_entries_and_closed_max() {
    let result = run_finch(
        "iterable_snapshots_unicode_unordered_entries_and_closed_max",
        r#"
func collect<S: Iterable>(_ source: S) -> [S.Item] {
    var items: [S.Item] = []
    for item in source { items = items.appending(item) }
    return items
}

func main() {
    let names = ["one": "1", "two": "2", "three": "3"]
    var visited = 0
    for (name, value) in names {
        precondition(names[name] == .some(value))
        visited += 1
    }
    precondition(visited == 3)
    let saved = names.iter()
    let pair = saved.next().unwrapOr(("", ""))
    precondition(names[pair.0] == .some(pair.1))
    precondition(collect(saved).count == 2)
    precondition(collect(names).count == 3)
    let keys = Set.from([1, 2, 2, 4])
    var sum = 0
    for key in keys { sum += key }
    precondition(sum == 7)
    let it = keys.iter()
    precondition(it.next().isSome)
    precondition(collect(it).count == 2)
    let text = "é🐦🇮🇪!"
    let chars = text.iter()
    precondition(chars.next() == .some("é"))
    precondition(collect(chars) == ["🐦", "🇮🇪", "!"])
    precondition(collect(text) == ["é", "🐦", "🇮🇪", "!"])
    precondition(collect(text.utf8) == text.utf8.toArray())
    precondition(collect(text.scalars).count == 6)
    let bytes = text.utf8.iter()
    precondition(bytes.next() == .some(101))
    precondition(collect(bytes).count + 1 == text.utf8.count)
    let max = 9223372036854775807
    precondition(collect((max - 1)...max) == [max - 1, max])
    let full = (max...max).iter()
    precondition(full.next() == .some(max))
    precondition(full.next().isNone)
    precondition(full.iter().next().isNone)
    let items: [Int?] = [nil, .some(2)]
    let nested = items.iter()
    precondition(nested.next() == .some(nil))
    precondition(nested.next() == .some(.some(2)))
    precondition(nested.next().isNone)
    print("done")
}
"#,
    );
    assert_eq!(result, ["done"]);
}

#[test]
fn early_return_and_propagation_preserve_borrowed_stream_cursors() {
    let result = run_finch(
        "early_return_and_propagation_preserve_borrowed_stream_cursors",
        r#"
import tasks

func first<S: Iterable>(_ items: S) -> S.Item? {
    for item in items { return .some(item) }
    return nil
}

func pull<S: Iterable>(_ items: S) -> S.Item? {
    withScope { scope in items.cursor(in: scope).next() }
}

func stopOn20(_ n: Int) -> Result<Int, String> {
    if n == 20 { return .err("stop") }
    return .ok(n)
}

func visit<S: Iterable>(_ source: S) -> Result<Int, String> where S.Item == Int {
    for n in source {
        let _ = stopOn20(n)?
    }
    return .ok(0)
}

func main() {
    let values = [10, 20, 30, 40, 50, 60]
    var owner = values
    let saved = owner.iter()
    owner = [999]
    precondition(visit(saved) == .err("stop"))
    precondition(saved.next() == .some(30))
    precondition(first(saved) == .some(40))
    precondition(saved.withCursor { it in first(it) } == .some(50))
    precondition(saved.next() == .some(60))
    precondition(first(owner) == .some(999))

    let result = tasks.withPool(limit: 1) {
        let s = values.stream().buffer(capacity: 1)
        let next = s.withCursor { it in
            let alias = it.iter()
            precondition(first(alias) == .some(10))
            for n in alias {
                precondition(n == 20)
                break
            }
            precondition(it.withCursor { inner in first(inner) } == .some(30))
            return it.next()
        }
        precondition(next == .some(40))
        precondition(first(s) == .some(10))
        precondition(pull(s) == .some(10))
        precondition(visit(s) == .err("stop"))
        return true
    }
    precondition(result)
    print("done")
}
"#,
    );
    assert_eq!(result, ["done"]);
}

#[test]
fn loop_exits_release_owned_payloads_exactly_once() {
    let result = run_finch(
        "loop_exits_release_owned_payloads_exactly_once",
        r#"
let released = Atomic(0)

class Page { let title: String }
impl Drop for Page {
    func drop() { _ = released.add(1) }
}
class Pages {
    var current: Int = 0
}
impl Cursor for Pages {
    func next() -> Page? {
        if self.current == 2 { return nil }
        self.current += 1
        return .some(Page(title: f"page {self.current}"))
    }
}
func stop(_ pages: Pages) -> String {
    for p in pages { return p.title }
    return ""
}
func readPages() {
    let pages = Pages()
    precondition(stop(pages) == "page 1")
    precondition(released.read() == 1)
    for p in pages {
        precondition(p.title == "page 2")
        break
    }
}
func main() {
    readPages()
    precondition(released.read() == 2)
    print(released.read())
}
"#,
    );
    assert_eq!(result, ["2"]);
}

#[test]
fn utf8_cursor_survives_reassignment_and_resumes_inside_a_scalar() {
    let src = r#"
func first<S: Iterable>(_ source: S) -> S.Item? {
    for item in source { return .some(item) }
    return nil
}
func main() {
    let text = "Xé🐦Y"
    let chars = text.iter()
    let same = chars.iter()
    precondition(chars.next() == .some("X"))
    precondition(same.next() == .some("é"))
    precondition(chars.next() == .some("🐦"))
    precondition(same.next() == .some("Y"))
    precondition(chars.next().isNone)
    var middle = text.slice(utf8: 1..<7) ?? ""
    let bytes = middle.utf8.iter()
    let alias = bytes.iter()
    middle = ""
    precondition(first(middle.utf8).isNone)
    precondition(first(bytes) == .some(195))
    precondition(alias.next() == .some(169))
    var suffix: [UInt8] = []
    for byte in alias { suffix = suffix.appending(byte) }
    precondition(suffix == [240, 159, 144, 166])
    precondition(bytes.next().isNone && first(alias).isNone)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("utf8_cursor", src, release);
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn user_sequences_open_typed_pull_cursors() {
    let src = r#"
import iter
import tasks

struct InputFiles { let paths: [String] }
impl Sequence for InputFiles {
    func iter() -> iter.PullSource<String> {
        let all = iter.pullFromArray(self.paths)
        return iter.pullFilter(all) { name in !name.hasPrefix(".") }
    }
}
func take<S: Sequence>(_ source: S, _ count: Int) -> [S.Item] {
    let it = source.iter()
    var result: [S.Item] = []
    while result.count < count {
        guard let item = it.next() else { break }
        result = result.appending(item)
    }
    return result
}
func firstName<S: Iterable>(_ source: S) -> String? where S.Item == String {
    for name in source { return .some(name) }
    return nil
}
func visit<S: Iterable>(_ source: S) -> [String] where S.Item == String {
    var seen: [String] = []
    for name in source {
        if name == "skip" { continue }
        seen = seen.appending(name)
        break
    }
    for name in source { seen = seen.appending(name) }
    return seen
}
func main() {
    let files = InputFiles(paths: [".notes", "readme.md", "input.txt"])
    let cursor = files.iter()
    precondition(cursor.next() == .some("readme.md"))
    precondition(firstName(cursor) == .some("input.txt"))
    let saved: String? = iter.pullFromArray(["abc"]).next()
    print(saved.unwrapOr(""))
    let expected = ["readme.md", "input.txt"]
    precondition(take(files, 2) == expected)
    precondition(take(files, 2) == expected)
    precondition(visit(files) == ["readme.md", "readme.md", "input.txt"])
    var reads = 0
    let names = ["skip", "a", "b", "c"]
    let step: (Int) -> (String, Int)? = { i in
        reads += 1
        if i == names.count { return nil }
        return .some((names[i], i + 1))
    }
    let source = iter.pullUnfold(initial: 0, next: step)
    let alias = source.iter()
    precondition(take(alias, 0).isEmpty)
    precondition(reads == 0)
    precondition(visit(alias) == ["a", "b", "c"])
    precondition(reads == 5)
    precondition(source.next().isNone)
    precondition(alias.next().isNone)
    precondition(firstName(source).isNone)
    precondition(reads == 5)
    tasks.withPool(limit: 1) {
        precondition(visit(expected) == ["readme.md", "readme.md", "input.txt"])
        precondition(visit(expected.iter()) == expected)
        precondition(visit(expected.stream().buffer(capacity: 1)) == ["readme.md", "readme.md", "input.txt"])
    }
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("typed_pull_cursors", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "abc");
    }
}

#[test]
fn early_exit_and_cancellation_drain_full_buffers_and_preserve_siblings() {
    // Consume one value and wait for the third production attempt. The
    // second value fills the one-slot buffer, so exiting must wake and
    // drain the blocked producer. Each traversal captures one Drop probe.
    let src = r#"
import sync
import tasks
import time

let releases = Atomic(0)
class Probe {
    let produced: Atomic<Int>
}
impl Drop for Probe {
    func drop() { _ = releases.add(1) }
}
func stop() -> Result<Int, String> { .err("stop") }
func run(_ kind: Int, _ cancel: tasks.Cancellation) -> Result<Int, String> {
    let p = Probe(produced: Atomic(0))
    let s = [10, 20, 30, 40, 50].stream().map { n in
        _ = p.produced.add(1)
        return n
    }.buffer(capacity: 1)
    for value in s {
        while p.produced.read() < 3 { tasks.yieldNow() }
        precondition(value == 10)
        if kind == 0 { return .ok(value) }
        if kind == 1 { _ = stop()? }
        cancel.cancel()
        tasks.sleep(time.Duration.minutes(1))
    }
    return .ok(-1)
}
func manual(_ cancel: tasks.Cancellation) -> Result<Int, String> {
    let p = Probe(produced: Atomic(0))
    let stream = [10, 20, 30, 40, 50].stream().map { n in
        _ = p.produced.add(1)
        return n
    }.buffer(capacity: 1)
    return stream.withCursor { it in
        precondition(it.next() == .some(10))
        while p.produced.read() < 3 { tasks.yieldNow() }
        cancel.cancel()
        tasks.sleep(time.Duration.minutes(1))
        return stop()
    }
}
func sibling() -> Int { 42 }
func main() {
    tasks.withPool(limit: 1) {
        let c = tasks.Cancellation()
        par let other = sibling()
        precondition(run(0, c) == .ok(10))
        print(releases.read())
        precondition(run(1, c) == .err("stop"))
        print(releases.read())
        let result = tasks.withCancellation(c) { run(2, c) }
        precondition(result.isErr)
        print(releases.read())
        let second = tasks.Cancellation()
        let cancelled = tasks.withCancellation(second) { manual(second) }
        precondition(cancelled.isErr)
        print(releases.read())
        print(other)
    }
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("cancel_full_buffers", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .collect::<Vec<_>>(),
            ["1", "2", "3", "4", "42"]
        );
    }
}

#[test]
fn f_strings_preserve_values_order_and_debug_in_both_profiles() {
    let src = r#####"
import collections
import fmt

struct Point: Debug { let label: String }
impl Display for Point {
    func description() -> String { f"({self.label})" }
}
func inspect<T: Debug>(_ value: T) -> String { f"{value!r}" }
func debugBox(_ value: any Debug) -> String { f"{value!r}" }
func show(_ value: any Display) -> String { f"{value}" }

func mark(_ n: Int) -> Int {
    print(n)
    return n
}
func decimal(_ n: Int) -> Float64 {
    print(n)
    return 1.125
}
func fail() -> Result<Int, String> {
    print("stop")
    return .err("stop")
}
func render() -> Result<String, String> {
    return .ok(f"before {mark(1)} {decimal(2):{mark(3)}.{fail()?}f} {mark(4)}")
}
func main() {
    print(f"{decimal(1) = :{mark(4)}.{mark(2)}f} {mark(3)=}")
    print(render().isErr)
    let p = Point(label: "x")
    print(f"{p} {p!r} {p=} {p=!s}")
    print(show(p))
    print(show(42))
    print(debugBox(p))
    print(debugBox("x"))
    print(inspect("a\n\t\\\""))
    print("Finch".debugDescription())
    print([1, 2].debugDescription())
    let nested = [["a"]]
    let map = ["a": 2]
    let set = Set.from(["a"])
    let some: String? = .some("x")
    let result: Result<String, Int> = .ok("x")
    print(f"{nested!r} {map!r} {set!r} {some!r} {result!r}")
    let label = "e\u{301}👩🏽‍💻!"
    print(f"{label:>4.2s}")
    let elapsed = "42ms"
    let bar = "####"
    let name = "fetch"
    let id = "a1b2c3d4"
    let before = f"{fmt.padRight(name, width: 12)} │{bar}│ {fmt.padLeft(elapsed, width: 8)}  {id}"
    let after = f"{name:<12} │{bar}│ {elapsed:>8}  {id}"
    precondition(before == after)
    print(after)
    let cost = 1234.5
    print(f"|{name:<10}|{1234567:,d}|{cost:>12,.2f}|{0.875:.1%}|")
    print(f"{{{42:#06x}}} {-42:05d} {-42:#08x} {42:08,d} {12.5:.2e}")
    let a: Int8 = -127 - 1
    let b: Int16 = -32767 - 1
    let c: Int32 = -2147483647 - 1
    let d: Int64 = -9223372036854775807 - 1
    let e: Int = -9223372036854775807 - 1
    let u: UInt8 = 255
    let v: UInt16 = 65535
    let w: UInt32 = 4294967295
    let x: UInt64 = 18446744073709551615
    let y: UInt = 18446744073709551615
    let half = 0.5
    print(f"{a} {b} {c} {d} {e:#x}")
    print(f"{u} {v} {w} {x} {y:#X}")
    print(f"{x} {half}")
}
"#####;
    let expected = r#"1
4
2
3
decimal(1) = 1.12 mark(3)=3
1
2
3
stop
true
(x) Point(label: "x") p=Point(label: "x") p=(x)
(x)
42
Point(label: "x")
"x"
"a\n\t\\\""
"Finch"
[1, 2]
[["a"]] ["a": 2] ["a"] some("x") ok("x")
  é👩🏽‍💻
fetch        │####│     42ms  a1b2c3d4
|fetch     |1,234,567|    1,234.50|87.5%|
{0x002a} -0042 -0x0002a 0,000,042 1.25e+01
-128 -32768 -2147483648 -9223372036854775808 -0x8000000000000000
255 65535 4294967295 18446744073709551615 0XFFFFFFFFFFFFFFFF
18446744073709551615 0.5
"#;
    for release in [false, true] {
        let out = run_finch_profile("fields", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "release={release}"
        );
    }
}

#[test]
fn f_strings_check_computed_dimensions() {
    for (format, dimension) in [("{42:{n()}d}", "width"), ("{0.5:.{n()}f}", "precision")] {
        let src = format!("func n() -> Int {{ -1 }}\nfunc main() {{ print(f\"{format}\") }}");
        let out = run_finch_process("negative_field", &src);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains(&format!("f-string {dimension} must be nonnegative"))
        );
    }
}

#[test]
fn utf8_view_reads_bytes_and_traps_on_both_invalid_bounds() {
    let lines = run_finch(
        "utf8_index",
        r#"
func main() {
    let view = "Aé🐦".utf8
    let copy = view.toArray()
    for i in 0..<view.count {
        precondition(view[i] == copy[i])
        print(Int(view[i]))
    }
}"#,
    );
    assert_eq!(lines, ["65", "195", "169", "240", "159", "144", "166"]);
    for index in [-1, 2] {
        let program = format!("func main() {{ print(Int(\"é\".utf8[{index}])) }}");
        let result = run_finch_process("utf8_bad_index", &program);
        assert!(!result.status.success());
        let msg = String::from_utf8_lossy(&result.stderr);
        assert!(msg.contains("out of bounds"), "{msg}");
    }
}

#[test]
fn path_module_combines_list_and_variadic_calls() {
    let lines = run_finch(
        "path_names",
        r#"
import path
func main() {
    let file = path.join("archive", "v1.2", "assets", "app.min.js")
    let p = path.parse(file)
    precondition(p.dir == "archive/v1.2/assets")
    precondition(p.name == "app.min.js")
    precondition(p.stem == "app.min")
    precondition(p.ext == ".js")
    precondition(path.join() == "")
    precondition(path.join("one") == "one")
    precondition(path.join(parts: path.split(file)) == file)
    precondition(path.relative(from: "/site/docs", to: "/site/img/a.png") == .some("../img/a.png"))
    print(path.join(p.dir, f"{p.stem}.old{p.ext}"))
}
"#,
    );
    assert_eq!(lines, ["archive/v1.2/assets/app.min.old.js"]);
}

#[test]
fn ranges_integer_queries_preserve_endpoints_and_never_overflow() {
    let lines = run_finch(
        "range_numeric",
        r#"
import ranges
func main() {
    let min = -9223372036854775807 - 1
    let max = 9223372036854775807
    let r = 5..<2
    precondition(r.lowerBound == 5 && r.upperBound == 2)
    precondition(r.isEmpty && !r.contains(5) && r.exactCount() == .some(0))
    let all = min...max
    precondition(!all.isEmpty && all.contains(min) && all.contains(max) && all.contains(0))
    precondition(all.exactCount() == nil && (min..<max).exactCount() == nil)
    precondition((0...max).exactCount() == nil && (0..<max).exactCount() == .some(max))
    precondition((max...max).exactCount() == .some(1) && (max..<max).exactCount() == .some(0))
    precondition((0..<5).contains(4) && !(0..<5).contains(5))
    print("all passed")
}
"#,
    );
    assert_eq!(lines, ["all passed"]);
}

#[test]
fn a_range_gives_its_bounds_to_the_function_that_takes_it() {
    let lines = run_finch(
        "range_bounds",
        r#"
func limits<T: Display>(_ range: ClosedRange<T>) -> String { f"{range.lowerBound} to {range.upperBound}" }
func size(_ range: Range<UInt16>) -> UInt16 { range.upperBound - range.lowerBound }
func main() {
    let port: UInt16 = 8080
    print(limits(13...150))
    print(limits(port...UInt16.max))
    print(f"{size(port..<8090)} {(port..<port).isEmpty} {port...9000!r}")
}
"#,
    );
    assert_eq!(lines, ["13 to 150", "8080 to 65535", "10 true 8080...9000"]);
    let error = check_finch_fails(
        "range_float_empty",
        "func main() { print((0.25...0.75).isEmpty) }",
    );
    assert!(
        error.contains("E0341") && error.contains("isEmpty"),
        "{error}"
    );
}

#[test]
fn a_json_error_names_the_path_and_old_matches_still_compile() {
    let lines = run_finch(
        "json_error_path",
        r##"
import json
struct Address: Decode { let city: String  let zip: Int }
struct Person: Decode { let name: String  let homes: [Address] }
func kind(_ error: JsonError) -> String {
    match error {
        case let .invalidSyntax(detail) => detail
        case let .missingKey(key) => "missing " + key
        case let .unknownKey(key) => "unknown " + key
        case let .duplicateKey(key) => "repeated " + key
        case let .invalidValue(type) => "wants " + type
        case .ambiguousNull => "null"
    }
}
func main() {
    for home in [#"{"city":"Bath","zip":"x"}"#, #"{"zip":1}"#, #"{"city":"","zip":1,"a b":2}"#, #"{"city":"","city":"","zip":1}"#] {
        let text = #"{"name":"Ada","homes":[{"city":"Rome","zip":1},"# + home + "]}"
        let read: Result<Person, JsonError> = json.decode(text)
        if let error = read.err() { print(f"{kind(error)}: {error.path()}: {error.path().steps.count}") }
    }
}
"##,
    );
    assert_eq!(
        lines,
        [
            "wants Int: homes[1].zip: 3",
            "missing city: homes[1].city: 3",
            r#"unknown a b: homes[1]["a b"]: 3"#,
            "repeated city: homes[1].city: 3",
        ]
    );
    let error = check_finch_fails(
        "json_error_extension",
        "import json\nimpl JsonError { func mine() -> Int { 1 } }\nfunc main() {}",
    );
    assert!(error.contains("E0225"), "{error}");
}

/// The library gives `Int` a second `parse`. Its import makes both visible,
/// and a program cannot add a third.
#[test]
fn a_built_in_type_has_methods_of_the_library_only() {
    let lines = run_finch(
        "parse_with_a_radix",
        r#"
import strings
func read<T: FromText>(_ text: String) -> T? { T.parse(text).ok() }
func main() {
    print(Int.parse("ff", radix: 16) == .ok(255))
    print(Int.parse("ff").isErr)
    let number: Int? = read("12")
    print(number == .some(12))
}
"#,
    );
    assert_eq!(lines, ["true", "true", "true"]);
    let fails = |name: &str, source: &str, code: &str, place: &str, text: &str| {
        let error = check_finch_fails(name, source);
        for part in [code, place, text] {
            assert!(error.contains(part), "{part}\n{error}");
        }
    };
    fails(
        "radix_of_another_type",
        "import strings\nfunc main() { print(Int8.parse(\"ff\", radix: 16).isOk) }\n",
        "E0236",
        // The argument that `parse(_:)` has no parameter for.
        ":2:38",
        "expected parse(_:)",
    );
    fails(
        "wrong_label_of_parse",
        "import strings\nfunc main() { print(Int.parse(\"ff\", base: 16).isOk) }\n",
        "E0236",
        ":2:21",
        "expected parse(_:radix:) or parse(_:)",
    );
    fails(
        "old_radix_call",
        "import strings\nfunc main() { print(strings.parseInt(\"ff\", radix: 16).isOk) }\n",
        "E0236",
        ":2:38",
        "`Int.parse(text, radix: 16)` for another base",
    );
    fails(
        "impl_int",
        "impl Int { func doubled() -> Int { self * 2 } }\nfunc main() {}\n",
        "E0225",
        ":1:6",
        "implement a local trait instead",
    );
}

#[test]
fn ranges_lazy_views_resume_the_original_cursor_after_the_final_match() {
    let lines = run_finch(
        "range_cards",
        r#"
import ranges
func firstPair<S: Sequence>(_ source: S) -> [S.Item] {
    source.view().take(2).toArray()
}
func main() {
    let cards = [1,2,3,4,5,6].iter()
    let squares = cards.view().filter { n in n % 2 == 1 }.map { n in n * n }.take(2)
    let answer = squares.toArray()
    precondition(answer == [1,9])
    precondition(cards.next() == .some(4))
    precondition(firstPair(cards) == [5,6])
    precondition(firstPair([1,2,3]) == [1,2])
    precondition((2..<10).view().reversed().stepBy(3).toArray() == [9,6,3])
    print("passed")
}
"#,
    );
    assert_eq!(lines, ["passed"]);
}

#[test]
fn ranges_view_adapters_terminals_and_large_integer_strides() {
    let lines = run_finch(
        "range_views",
        r#"
import ranges
import iter
func main() {
   let values = [1,2,3,4,5]
   let start = values.view()
   precondition(start.take(3).toArray() == [1,2,3])
   precondition(start.take(1).toArray() == [1])
   precondition(start.drop(3).toArray() == [4,5])
   precondition(start.chunked(size: 3).toArray() == [[1,2,3],[4,5]])
   precondition(start.windows(size: 3).toArray() == [[1,2,3],[2,3,4],[3,4,5]])
   precondition(start.stepBy(3).toArray() == [1,4])
   precondition(start.reversed().toArray() == [5,4,3,2,1])
   precondition(start.reversed().sorted() == values)
   precondition(start.contains(1) && !start.contains(0))
   precondition(start.first(where: { x in x > 2 }) == .some(3))
   precondition(start.any { x in x > 1 })
   precondition(start.all { x in x > 0 })
   precondition(start.reduce(10) { n, x in n+x } == 25)
   precondition(["1","2"].view().join("-") == "1-2")
   precondition(start.count() == 5)
   precondition(start.takeWhile { x in x < 3 }.toArray() == [1,2])
   precondition(start.dropWhile { x in x < 3 }.toArray() == [3,4,5])
   let even: (Int) -> Int? = { x in if x % 2 == 0 { .some(x) } else { nil } }
   precondition(start.compactMap(even).toArray() == [2,4])
   let pairs = start.enumerated(start: 11).toArray()
   precondition(pairs.count == 5 && pairs[0].0 == 11 && pairs[4].1 == 5)
   let z = start.zip(["a","b"]).toArray()
   precondition(z.count == 2 && z[1].0 == 2 && z[1].1 == "b")
   precondition(start.chain([6,7]).toArray() == [1,2,3,4,5,6,7])
   precondition(start.take(2).flatMap { n in [n,n] }.toArray() == [1,1,2,2])
   let max = 9223372036854775807
   let min = -9223372036854775807 - 1
   precondition((min...max).view().stepBy(max).toArray() == [min, -1, max-1])
   precondition((min...max).reversed().stepBy(max).toArray() == [max, 0, -max])
   precondition((max...max).view().stepBy(123).toArray() == [max])
   precondition((max..<min).view().toArray().isEmpty)
   print("all passed")
}
"#,
    );
    assert_eq!(lines, ["all passed"]);
}

#[test]
fn ranges_lazy_scoped_stream_stages_support_unbounded_sources() {
    let lines = run_finch(
        "range_stream",
        r#"
import ranges
import iter
import tasks
func main() {
    let f: (Int) -> (Int, Int)? = { n in .some((n,n+1)) }
    let endless = iter.unfold(initial: 0, next: f)
    precondition(endless.take(4).toArray() == [0,1,2,3])
    precondition(endless.drop(3).take(3).toArray() == [3,4,5])
    let w = endless.windows(size: 2).take(3).toArray()
    precondition(w == [[0,1],[1,2],[2,3]])
    let step = endless.stepBy(3).take(3).toArray()
    precondition(step == [0,3,6])
    let groups = endless.take(5).chunked(size: 2).toArray()
    precondition(groups == [[0,1],[2,3],[4]])
    let cursor = [1,2,3,4].iter()
    let r = ranges.stream(cursor)
    precondition(r.take(2).toArray() == [1,2])
    precondition(cursor.next() == .some(3))
    let chain = [1,2].stream().chain([3,4]).toArray()
    precondition(chain == [1,2,3,4])
    let pairs = [10,20,30].stream().zip(["x","y"]).toArray()
    precondition(pairs.count == 2 && pairs[1].0 == 20 && pairs[1].1 == "y")
    let nums = [5,6].stream().enumerated().toArray()
    precondition(nums[1].0 == 1)
    print("passed")
}
"#,
    );
    assert_eq!(lines, ["passed"]);
}

#[test]
fn ranges_nested_streams_stop_and_drain_on_one_worker() {
    let lines = run_finch(
        "range_pool",
        r#"
import ranges
import iter
import tasks
import time
func delayed() -> Result<Int, String> {
    let result = [1,2,3].stream().map { x in
        tasks.sleep(time.Duration.milliseconds(300))
        return x
    }.buffer(capacity: 1).drop(1).take(1).toArray()
    return .ok(result.count)
}
func main() {
    let passed = tasks.withPool(limit: 1) {
        let f: (Int) -> (Int, Int)? = { n in .some((n,n+1)) }
        let endless = iter.unfold(initial: 0, next: f).buffer(capacity: 1)
        precondition(endless.drop(2).take(2).toArray() == [2,3])
        let nested = endless.windows(size: 3).buffer(capacity: 1)
        precondition(nested.take(2).toArray() == [[0,1,2],[1,2,3]])
        for group in nested {
            precondition(group == [0,1,2])
            break
        }
        precondition(endless.take(1).first(where: { x in x == 0 }) == .some(0))
        let timed = tasks.withTimeout(time.Duration.milliseconds(10)) { delayed() }
        match timed {
            case .err(.expired) => print("expired")
            case _ => precondition(false)
        }
        return true
    }
    precondition(passed)
    print("done")
}
"#,
    );
    assert_eq!(lines, ["expired", "done"]);
}

#[test]
fn floor_division_and_modulus_match_widened_arithmetic() {
    let output = run_finch(
        "floor_and_modulus",
        r#"
import math

func main() {
    let inputs = [-9223372036854775808, -7, -1, 0, 7, 9223372036854775807]
    for a in inputs {
        for b in inputs {
            match math.divModFloor(a, by: b) {
                case let .ok(pair) => {
                    precondition(math.divFloor(a, by: b) == .ok(pair.0))
                    precondition(math.modFloor(a, by: b) == .ok(pair.1))
                    print(pair.0)
                    print(pair.1)
                }
                case .err(.divisionByZero) => print("zero")
                case .err(.overflow) => {
                    precondition(math.modFloor(a, by: b) == .ok(0))
                    print("overflow")
                }
                case .err(_) => precondition(false)
            }
            for modulus in [1, 7, 24, 9223372036854775807] {
                guard let m = Modulus.of(modulus) else { return }
                print(m.add(a, b))
                print(m.subtract(a, b))
                print(m.multiply(a, b))
            }
        }
    }
}
"#,
    );
    let mut expected = Vec::new();
    let inputs = [i64::MIN, -7, -1, 0, 7, i64::MAX].map(i128::from);
    for a in inputs {
        for b in inputs {
            if b == 0 {
                expected.push("zero".into());
            } else if i64::try_from(a / b).is_err() {
                expected.push("overflow".into());
            } else {
                let q = if b > 0 {
                    a.div_euclid(b)
                } else {
                    (-a).div_euclid(-b)
                };
                expected.extend([q.to_string(), (a - b * q).to_string()]);
            }
            for m in [1, 7, 24, i128::from(i64::MAX)] {
                expected.extend([a + b, a - b, a * b].map(|x| x.rem_euclid(m).to_string()));
            }
        }
    }
    assert_eq!(output, expected);
}

#[test]
fn saturation_folding_and_runtime_agree_on_every_integer_width() {
    let mut program = String::new();
    let mut body = String::from("func main() {\n");
    for (kind, bits) in [
        ("Int8", 8),
        ("Int16", 16),
        ("Int32", 32),
        ("Int64", 64),
        ("Int", 64),
        ("UInt8", 8),
        ("UInt16", 16),
        ("UInt32", 32),
        ("UInt64", 64),
        ("UInt", 64),
    ] {
        let signed = kind.starts_with('I');
        let max = (1i128 << (bits - i32::from(signed))) - 1;
        let min = -max - 1;
        program.push_str(&format!(
            "let folded{kind} = {kind}(3).saturatingPow(exponent: 64)\n"
        ));
        body.push_str(&format!("let a{kind}: {kind} = 3\nlet high{kind}: {kind} = {max}\nprecondition(a{kind}.saturatingPow(exponent: 64) == folded{kind} && folded{kind} == high{kind})\nprecondition(high{kind}.saturatingDivide(1) == high{kind})\nprecondition(a{kind}.saturatingPow(exponent: 0) == 1)\n"));
        if signed {
            body.push_str(&format!("let low{kind}: {kind} = {min}\nprecondition(low{kind}.saturatingAbs() == high{kind})\nprecondition(low{kind}.saturatingNegate() == high{kind})\nprecondition(low{kind}.saturatingDivide(-1) == high{kind})\nprecondition(low{kind}.saturatingPow(exponent: 3) == low{kind})\n"));
        }
    }
    program.push_str(&body);
    program.push_str("print(123)\n}\n");
    assert_eq!(run_finch("saturation_widths", &program), ["123"]);
    let zero = run_finch_process(
        "saturation_zero",
        "func main() { print(0.saturatingDivide(0)) }",
    );
    assert!(!zero.status.success(), "saturatingDivide must trap on zero");
    for (source, needle) in [
        (
            "func main() { let x = UInt8(1).saturatingNegate() }",
            "signed integer",
        ),
        (
            "func main() { let x = UInt(1).saturatingAbs() }",
            "signed integer",
        ),
        (
            "func main() { let x = 2.saturatingPow(exponent: -1) }",
            "UInt",
        ),
        (
            "import math\nfunc main() { let x = math.divFloor(1, 2) }",
            "by:",
        ),
        (
            "import math\nfunc main() { let x = Modulus(value: 0) }",
            "private",
        ),
    ] {
        let error = check_finch_fails("invalid_arithmetic", source);
        assert!(error.contains(needle), "{error}");
    }
}

#[test]
fn contextual_constant_defaults_and_first_trailing_closure() {
    let src = r#"
enum IfPresent {
    case keep
    case replace
}

func choose(policy: IfPresent = .replace, ignoring: [String] = []) -> Int {
    return match policy {
        case .keep => 0
        case .replace => 1 + ignoring.count
    }
}

func apply(count: Int = 2, body: (Int) -> Int, finish: (Int) -> Int) -> Int {
    finish(body(count))
}

func main() {
    let x = apply { n in n + 3 } finish: { n in n * 4 }
    let y = apply(count: 7, body: { n in n + 3 }, finish: { n in n * 4 })
    assert(x == 20 && y == 40)
    assert(choose() == 1)
    assert(choose(ignoring: ["*.tmp"]) == 2)
    assert(choose(policy: .keep) == 0)
}
"#;
    run_finch("contextual_defaults", src);
    for (name, source, diagnostic) in [
        (
            "unknown_case",
            "enum Policy { case keep }\nfunc f(_ p: Policy = .oops) {}",
            "has no member `.oops`",
        ),
        (
            "payload_case",
            "enum Policy { case delay(Int) }\nfunc f(_ p: Policy = .delay) {}",
            "requires 1 payload argument",
        ),
        ("bad_array", "func f(_ n: Int = []) {}", "expected `Int`"),
        (
            "no_body_label",
            "func f(body: () -> Int) {}\nfunc main() { f({ 1 }) }",
            "label",
        ),
    ] {
        let errors = check_finch_fails(name, source);
        assert!(errors.contains(diagnostic), "{name}: {errors}");
    }
}

#[test]
fn unicode_views_work_as_generic_sequences_and_preserve_exact_units() {
    let source = r#"
func length<S: Sequence>(_ seq: S) -> Int {
    var count = 0
    for _ in seq { count += 1 }
    return count
}
func main() {
    let text = "e\u{301}🐦"
    precondition(length(text.utf8) == 7)
    precondition(length(text.scalars) == 3)
    precondition(length(text.utf16) == 4)
    precondition(length(text.utf32) == 3)
    precondition(String.fromScalars(text.scalars.toArray()) == text)
    for unit in text.utf16 { print(unit) }
    for unit in text.utf32 { print(unit) }
    for scalar in text.scalars { print(scalar.value()) }
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("unicode_views", source, release);
        assert!(
            out.status.success(),
            "release={release}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "101\n769\n55357\n56358\n101\n769\n128038\n101\n769\n128038\n"
        );
    }
}

#[test]
fn unicode_byte_inputs_require_explicit_endianness() {
    for width in [16, 32] {
        let error = check_finch_fails(
            "wrong_units",
            &format!(
                "import strings\nfunc main() {{\n  let bytes: [UInt8] = [1, 2]\n  let _ = strings.decodeUtf{width}(bytes)\n}}"
            ),
        );
        assert!(
            error.contains(&format!("expected `[UInt{width}]` code units")),
            "{error}"
        );
        assert!(
            error.contains(&format!("strings.decode(bytes, as: .utf{width}(.little))")),
            "{error}"
        );
        assert!(error.contains("wrong_units.finch:4:"), "{error}");
    }
}

fn finch_u64_bits(word: u64) -> String {
    format!("((UInt64({}) << 32) | UInt64({}))", word >> 32, word as u32)
}

#[test]
fn endian_words_match_native_encodings_in_both_orders() {
    let mut program = String::from("import bytes\nimport endian\n");
    let mut body = String::from(
        r#"func main() {
    let big: Endian = bytes.Endian.big
    let little: bytes.Endian = endian.Endian.little
    let reader = ByteReader.fromBytes([0, 1, 2])
    precondition(reader.readF32(endian: big).isErr)
    precondition(reader.position() == 0)
"#,
    );
    for (kind, bits) in [
        ("U", 16),
        ("I", 16),
        ("U", 32),
        ("I", 32),
        ("U", 64),
        ("I", 64),
        ("F", 32),
        ("F", 64),
    ] {
        let variant = format!("{kind}{bits}");
        let ty = match kind {
            "I" => format!("Int{bits}"),
            "F" => format!("Float{bits}"),
            _ => format!("UInt{bits}"),
        };
        let (to_value, to_bits) = match kind {
            "F" => (format!("{ty}.fromBits(word)"), "read.toBits()".to_string()),
            "I" => (
                format!("{ty}(truncatingIfNeeded: word)"),
                format!("UInt{bits}(truncatingIfNeeded: read)"),
            ),
            _ => ("word".to_string(), "read".to_string()),
        };
        let width = bits / 8;
        program.push_str(&format!(r#"
func check{variant}(_ word: UInt{bits}, _ expected: [UInt8], _ order: Endian) -> Bool {{
    let value = {to_value}
    let header: [UInt8] = [0xaa]
    let prefix = header.appending(contentsOf: expected)
    let frame = prefix.appending(UInt8(0xbb))
    if endian.encode{variant}(value, order: order) != expected {{ return false }}
    if endian.append{variant}(value, to: header, order: order) != prefix {{ return false }}
    guard let read = endian.read{variant}(frame, at: 1, order: order) else {{ return false }}
    if {to_bits} != word {{ return false }}
    let target = header.appending(contentsOf: frame)
    let original = header.appending(contentsOf: frame)
    guard let write = endian.write{variant}(value, into: target, at: 1, order: order) else {{ return false }}
    if write != prefix.appending(contentsOf: frame.slice({width}..<frame.count)) || target != original {{ return false }}
    guard let alternate = endian.write{variant}(value, into: frame, at: 0, order: order) else {{ return false }}
    if alternate != expected.appending(contentsOf: frame.slice({width}..<frame.count)) {{ return false }}
    if frame != prefix.appending(UInt8(0xbb)) {{ return false }}
    for n in 0..<{width} {{
        let short = frame.slice(0..<(n + 1))
        if endian.read{variant}(short, at: 1, order: order) != nil {{ return false }}
        if endian.write{variant}(value, into: short, at: 1, order: order) != nil {{ return false }}
    }}
    for at in [-9223372036854775808, -1, 9223372036854775806, 9223372036854775807] {{
        if endian.read{variant}(frame, at: at, order: order) != nil {{ return false }}
        if endian.write{variant}(value, into: frame, at: at, order: order) != nil {{ return false }}
    }}
    return true
}}
"#));
        let high = 1u64 << (bits - 1);
        let mask = u64::MAX >> (64 - bits);
        let mut words = vec![0, 1, high, high - 1, mask, 0x8102030405060708 & mask];
        if kind == "F" {
            words.extend(if bits == 32 {
                [0x7f800000, 0xff800001, 0x7fc12345]
            } else {
                [0x7ff0000000000000, 0xfff0000000000001, 0x7ff81234567890ab]
            });
        }
        for raw in words {
            let literal = if bits == 64 {
                finch_u64_bits(raw)
            } else {
                raw.to_string()
            };
            for (order, bytes) in [
                ("big", &raw.to_be_bytes()[8 - width..]),
                ("little", &raw.to_le_bytes()[..width]),
            ] {
                body.push_str(&format!(
                    "    precondition(check{variant}({literal}, {bytes:?}, {order}))\n"
                ));
            }
        }
    }
    program.push_str(&body);
    program.push_str("    print(1)\n}\n");
    for release in [false, true] {
        let output = run_finch_profile("endian_words", &program, release);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"1\n");
    }
}

#[test]
fn binary32_rounding_matches_ieee_conversions() {
    let mut program = String::from("import endian\nfunc main() {\n");
    let mut expected = Vec::new();
    for exponent in [
        0, 872, 873, 874, 886, 895, 896, 897, 898, 1022, 1023, 1150, 1151, 2046,
    ] {
        for fraction in [
            0,
            1,
            0x0fff_ffff,
            0x1000_0000,
            0x1000_0001,
            0x3000_0000,
            0x000f_ffff_ffff_ffff,
        ] {
            for sign in [0, 1_u64 << 63] {
                let bits = sign | (exponent << 52) | fraction;
                let narrow = f64::from_bits(bits) as f32;
                let wide = f64::from(narrow).to_bits();
                expected.push(narrow.to_bits().to_string());
                expected.push((wide as i64).to_string());
                program.push_str(&format!("print(Int(Float32.fromFloat64(Float64.fromBits({})).toBits()))\nprint(Int(truncatingIfNeeded: Float32.fromBits({}).toFloat64().toBits()))\n", finch_u64_bits(bits),narrow.to_bits()));
            }
        }
    }
    program.push_str("}\n");
    assert_eq!(run_finch("float32_conversion", &program), expected);
}

#[test]
fn endian_rejects_implicit_order_and_narrowing() {
    let missing = check_finch_fails(
        "endian_no_order",
        "import endian\nfunc main() { let word = endian.readU32([1], at: 0) }",
    );
    assert!(missing.contains("readU32"), "{missing}");
    let wide = check_finch_fails(
        "endian_wide",
        "import endian\nfunc main() { let bytes = endian.encodeU32(UInt64(1), order: .big) }",
    );
    assert!(wide.contains("UInt32") && wide.contains("UInt64"), "{wide}");
}

#[test]
fn scoped_byte_io_limits_publication_and_closed_aliases() {
    let src = r#"
import io
import fs
import path
import tempfile

func transfer(_ source: String, to destination: String, limit: Int) -> Result<Int, IOError> {
    return io.withReader(source) { input in
        let limited = io.limitReader(input, maxBytes: limit)
        return io.withWriter(destination, mode: .atomicReplace) { output in
            io.pumpBytes(from: limited, to: output)
       }
    }
}

func checkWrites(_ root: fs.Root) {
    let ok: Result<Void, IOError> = io.withWriter(root, name: "nested/here", createParents: true) { writer in
        writer.writeAll("abc".utf8.toArray())
    }
    precondition(ok.isOk)
    precondition(root.readString("nested/here").unwrapOr("") == "abc")
    let noOverwrite: Result<Void, IOError> = io.withWriter(root, name: "nested/here") { writer in
        writer.writeAll("overwrite".utf8.toArray())
    }
    precondition(noOverwrite.isErr)
    let failed: Result<Void, IOError> = io.withWriter(root, name: "nested/here", replace: true) { writer in
        writer.writeAll("discard".utf8.toArray())?
        return .err(.unsupported)
    }
    precondition(failed == .err(.unsupported))
    precondition(root.readString("nested/here").unwrapOr("") == "abc")
    precondition(root.readDir("nested").unwrapOr([]).count == 1)
}

func checkFiles(_ base: String) {
    let source = path.join(base,"source")
    let dest = path.join(base,"dest")
    precondition(fs.writeString(source, "abcde").isOk)
    let newFile = io.withWriter(dest) { file -> Result<io.FileWriter, IOError> in
        file.writeAll("old".utf8.toArray())?
        return .ok(file)
    }
    guard let writer = newFile.ok() else {
        precondition(false)
        return
    }
    precondition(writer.writeAll("oops".utf8.toArray()) == .err(.closed))
    precondition(transfer(source, to: dest, limit: 4) == .err(.limitExceeded))
    precondition(fs.readString(dest).unwrapOr("") == "old")
    precondition(transfer(source, to: dest, limit: 5) == .ok(5))
    precondition(fs.readString(dest).unwrapOr("") == "abcde")
    let collision = io.withWriter(dest) { f in f.writeAll("bad".utf8.toArray()) }
    precondition(collision.isErr)
    precondition(fs.readString(dest).unwrapOr("") == "abcde")
    let append = io.withWriter(dest, mode: .append) { f in f.writeAll("f".utf8.toArray()) }
    precondition(append.isOk)
    precondition(fs.readString(dest).unwrapOr("") == "abcdef")
    let truncate = io.withWriter(dest, mode: .truncate) { f in f.writeAll("xyz".utf8.toArray()) }
    precondition(truncate.isOk)
    precondition(fs.readString(dest).unwrapOr("") == "xyz")
    let input: Result<io.Reader, IOError> = io.withReader(dest) { reader in
        let _ = reader.read(1)?
        return .ok(reader)
    }
    guard let reader = input.ok() else {
        precondition(false)
        return
    }
    precondition(reader.read(1) == .err(.closed))
    guard let root = fs.openRoot(base).ok() else {
        precondition(false)
        return
    }
    checkWrites(root)
}
func main() {
    let result: Result<Void, fs.FsError> = tempfile.withTempDir { temp in
        checkFiles(temp.path())
        return .ok(())
    }
    precondition(result.isOk)
    let mem = fs.MemFs.empty()
    guard let root = mem.openRoot("/").ok() else {
        precondition(false)
        return
    }
    checkWrites(root)
}
"#;
    for optimized in [false, true] {
        let out = run_finch_profile("scoped_byte_io", src, optimized);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let diagnostics = check_finch_fails(
        "share_writer",
        r#"
import io
func invalid(_ file: io.FileWriter) {
    par let a = file.writeAll("a".utf8.toArray())
    par let b = file.writeAll("b".utf8.toArray())
    let _ = (a, b)
}
"#,
    );
    assert!(
        diagnostics.contains("Send") || diagnostics.contains("task"),
        "{diagnostics}"
    );
}

#[test]
fn seeded_aliases_replay_and_wide_intervals_do_not_traverse() {
    let src = r#"
import random
import crypto

typealias SimulationRng = Xoshiro256PlusPlus

func schedule<R: RandomSource>(_ items: [String], using source: R) -> [String] {
    source.shuffled(items)
}

func main() -> Result<Void, RandomError> {
    let jobs = ["index", "guide", "api"]
    let a = Rng.seeded(41)
    let b = SimulationRng.seeded(41)
    precondition(a.choice(jobs)? == b.choice(jobs)?)
    precondition(a.shuffled(jobs) == schedule(jobs, using: b))
    precondition(a.sample(jobs, count: 2)? == b.sample(jobs, count: 2)?)
    precondition(jobs == ["index", "guide", "api"])
    let lo = -9223372036854775808
    let hi = 9223372036854775807
    for _ in 0..<8 {
        precondition(crypto.randomInt(in: lo..<1).unwrapOr(1) <= 0)
        precondition(crypto.randomInt(min: lo, maxExclusive: hi).isOk)
        precondition(a.int(in: lo..<1)? <= 0)
        precondition(a.int(through: lo...hi).isOk)
    }
    print(Int(truncatingIfNeeded: SmallRng.seeded(0).nextU64()))
    print(Int(truncatingIfNeeded: Rng.seeded(0).nextU64()))
    return .ok(())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("seeded_aliases", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "{}\n{}\n",
                0xe220_a839_7b1d_cdaf_u64 as i64, 0x5317_5d61_490b_23df_i64
            )
        );
    }
}

#[test]
fn random_requires_a_word_source_and_task_local_mutation() {
    let missing = check_finch_fails(
        "missing_next",
        "import random\nstruct Empty {}\nimpl RandomSource for Empty {}\nfunc main() {}",
    );
    assert!(missing.contains("nextU64"), "{missing}");
    let shared = check_finch_fails(
        "shared_random",
        r#"
import random
func main() {
    let source = Rng.seeded(0)
    par let child = source.nextU64()
    print(Int(source.nextU64()))
    print(Int(child))
}
"#,
    );
    assert!(
        shared.contains("Send") || shared.contains("task"),
        "{shared}"
    );
}

#[test]
fn uuid_vectors_hash_and_canonicalize() {
    let output = run_finch(
        "uuid_vectors",
        r#"
import uuid
func main() -> Result<Void, UuidError> {
    let value = Uuid.parse("017F22E2-79B0-7CC3-98C4-DC0C0C07398F")?
    let index: Map<Uuid, Int> = [value: 37]
    let parsed = Uuid.fromBytes(value.bytes())?
    print(index[parsed].unwrapOr(0))
    print(value.description())
    let four = uuid.v4()?
    let seven = uuid.v7()?
    precondition(four.version() == 4 && seven.version() == 7)
    precondition((four.bytes()[8] >> 6) == UInt8(2) && (seven.bytes()[8] >> 6) == UInt8(2))
    return .ok(())
}
"#,
    );
    assert_eq!(output, ["37", "017f22e2-79b0-7cc3-98c4-dc0c0c07398f"]);
}

#[test]
fn search_bounds_callbacks_and_snapshots_survive_suspension() {
    let source = r#"
import tasks
import time

struct Item { let value: Int }
func byValue<T>(_ list: [T], _ test: (T) -> Bool) -> Int? {
    list.lastIndex(where: test)
}
func locate<T: Equatable>(_ list: [T], _ key: T) -> Int? {
    list.firstIndex(of: key)
}
func main() {
    let data: [UInt8] = [97, 98, 97, 99]
    let bytes = "abac".utf8
    for lo in [-1, 0, 1, 2, 3, 4, 5] {
        for hi in [-1, 0, 1, 2, 3, 4, 5] {
            let bounds = lo..<hi
            for needle in [97, 98, 99, 100] {
                let value = UInt8(needle)
                var firstHit: Int? = nil
                var lastHit: Int? = nil
                var checks = 0
                if lo >= 0 && lo <= hi && hi <= data.count {
                    for i in bounds {
                        if lastHit == nil { checks += 1 }
                        if data[i] == value {
                            if firstHit == nil { firstHit = .some(i) }
                            lastHit = .some(i)
                        }
                    }
                }
                precondition(data.firstIndex(of: value, in: bounds) == firstHit)
                precondition(data.lastIndex(of: value, in: bounds) == lastHit)
                precondition(bytes.firstIndex(of: value, in: bounds) == firstHit)
                precondition(bytes.lastIndex(of: value, in: bounds) == lastHit)
                var calls = 0
                let index = data.firstIndex(where: { b in
                    calls += 1
                    return b == value
                }, in: bounds)
                precondition(index == firstHit)
                precondition(calls == checks)
                calls = 0
                let byteIndex = bytes.firstIndex(where: { b in
                    calls += 1
                    return b == value
                }, in: bounds)
                precondition(byteIndex == firstHit)
                precondition(calls == checks)
                precondition(data.lastIndex(where: { b in b == value }, in: bounds) == lastHit)
                precondition(bytes.lastIndex(where: { b in b == value }, in: bounds) == lastHit)
            }
        }
    }
    var words = ["one", "two", "three"]
    var calls = 0
    let last = words.last(where: { word in
        calls += 1
        words = ["replaced"]
        tasks.sleep(time.Duration.milliseconds(1))
        return word == "two"
    })
    precondition(calls == 2 && last == .some("two"))
    precondition(words == ["replaced"])
    let empty: [String] = []
    precondition(empty.firstIndex(where: { word in
        calls += 1
        return true
    }) == nil)
    precondition(calls == 2)
    let entries = [Item(value: 1), Item(value: 2)]
    precondition(byValue(entries, { entry in entry.value == 1 }) == .some(0))
    precondition(locate(["a", "b"], "b") == .some(1))
    let groups = ["z1", "a1", "z2", "a2"]
    let ordered = groups.sorted(by: { l, r in l.prefix(1) < r.prefix(1) })
    precondition(ordered == ["a1", "a2", "z1", "z2"])
    precondition(groups[0] == "z1")
    print("ok")
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("indexed_search", source, release);
        assert!(
            out.status.success(),
            "release={release}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }
}

#[test]
fn search_rejects_wrong_units_predicates_and_unconstrained_equality() {
    let errors = check_finch_fails(
        "search_errors",
        r#"
struct Item { let value: Int }
func main() {
    let data = [Item(value: 3)]
    let _ = data.firstIndex(of: data[0])
    let _ = data.hasPrefix(data)
    let _ = data.lastIndex(where: { word in word.value })
    let text = "abc"
    let _ = text[1]
}
"#,
    );
    for hint in [
        "Equatable",
        "Bool",
        "text.utf8.firstIndex(of:)",
        "text.first(where:)",
    ] {
        assert!(errors.contains(hint), "{errors}");
    }
}

#[test]
fn terminal_auto_uses_the_selected_tty_and_respects_environment_and_overrides() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let (dir, binary) = build_finch_profile(
        "term_destinations",
        r#"
import term
func main() {
    let row = Line.from([term.Span.text("bird", style: Style.new().fg(.green))])
    precondition(row.write(mode: .auto, to: .stdout))
    precondition(row.write(mode: .auto, to: .stderr))
    precondition(row.write(mode: .always, to: .stdout))
    precondition(row.write(mode: .never, to: .stderr))
}
"#,
        false,
    );
    let painted = "\u{1B}[32mbird\u{1B}[0m";
    for stderr_tty in [false, true] {
        for (term, no_color, expected) in [
            ("xterm-256color", "", painted),
            ("xterm-256color", "1", "bird"),
            ("dumb", "", "bird"),
        ] {
            let pty = nix::pty::openpty(None, None).expect("open terminal");
            // macOS discards pending output when the last slave closes.
            // Keep it open for both reads and fail promptly on missing data.
            let _slave = pty.slave.try_clone().unwrap();
            nix::fcntl::fcntl(
                &pty.master,
                nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
            )
            .unwrap();
            let path = dir.path().join("records.log");
            let file = std::fs::File::create(&path).unwrap();
            let (stdout, stderr) = if stderr_tty {
                (Stdio::from(file), Stdio::from(pty.slave))
            } else {
                (Stdio::from(pty.slave), Stdio::from(file))
            };
            let status = Command::new(&binary)
                .env("TERM", term)
                .env("NO_COLOR", no_color)
                .env_remove("COLORTERM")
                .stdout(stdout)
                .stderr(stderr)
                .status()
                .unwrap();
            assert!(status.success());
            let mut tty = BufReader::new(std::fs::File::from(pty.master));
            for line in [expected, if stderr_tty { "bird" } else { painted }] {
                let mut actual = String::new();
                tty.read_line(&mut actual).unwrap();
                assert_eq!(actual.trim_end_matches(['\r', '\n']), line);
            }
            let file_second = if stderr_tty { painted } else { "bird" };
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                format!("bird\n{file_second}\n")
            );
        }
    }
    let piped = Command::new(binary)
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert!(piped.status.success());
    assert_eq!(
        String::from_utf8_lossy(&piped.stdout),
        format!("bird\n{painted}\n")
    );
    assert_eq!(piped.stderr, b"bird\nbird\n");
}

#[test]
fn terminal_rejects_unlabeled_span_and_shared_builder() {
    let bad_label = check_finch_fails(
        "term_label",
        r#"
import term
func main() {
    let row = LineBuilder.new()
    let aSpan = term.Span.text("ok")
    row.append(aSpan)
}
"#,
    );
    assert!(bad_label.contains("append(span: aSpan)"), "{bad_label}");
    let shared = check_finch_fails(
        "term_builder",
        r#"
import term
func main() {
    let row = LineBuilder.new()
    [1, 2].parEach { n in row.append(f"{n}") }
}
"#,
    );
    assert!(
        shared.contains("LineBuilder") && shared.contains("Send"),
        "{shared}"
    );
}

#[test]
fn terminal_serializes_concurrent_complete_lines() {
    let lines = run_finch(
        "term_parallel",
        r#"
import term
func main() {
    let row = Line.from([term.Span.text("birds", style: Style.new().fg(.red))])
    [1,2,3,4,5,6,7,8].parEach { n in
        for _ in 0..<10 {
            let record = row.appending(term.Span.text(f" {n}"))
            precondition(record.write(mode: .always, to: .stdout))
        }
    }
}
"#,
    );
    assert_eq!(lines.len(), 80);
    for n in 1..=8 {
        let expected = format!("\u{1B}[31mbirds\u{1B}[0m {n}");
        assert_eq!(lines.iter().filter(|s| **s == expected).count(), 10);
    }
}

#[test]
fn scoped_values_survive_child_launch_stream_workers_and_exit() {
    let program = r#"
import tasks
import time
struct Trace: Equatable { let span: Int let id: String let tags: [String] }
func inspect(_ key: Scoped<Trace>) -> Trace {
    tasks.sleep(time.Duration.milliseconds(3))
    return key.value()
}
func request(_ key: Scoped<Trace>, _ span: Trace) -> Trace {
    key.withValue(span) {
        par let inherited = inspect(key)
        key.withValue(Trace(span: 0, id: "nested", tags: [])) {
            precondition(key.value().id == "nested")
        }
        precondition(inherited == span)
        return key.value()
    }
}
func main() {
    let one = Trace(span: 21, id: "unit", tags: ["source", "sink"])
    let two = Trace(span: 43, id: "admitted", tags: ["alpha", "beta"])
    let key = tasks.Scoped<Trace>(default: one)
    let nested = tasks.Scoped<Int?>(default: nil)
    nested.withValue(.some(42)) { precondition(nested.value() == .some(42)) }
    precondition(nested.value() == nil)
    for permits in [1, 4] {
        tasks.withPool(limit: permits) {
            par let a = request(key, one)
            par let b = request(key, two)
            precondition(a == one && b == two)
            precondition(key.value() == one)
            let inside = tasks.withTimeout(time.Duration.seconds(2)) { () -> Result<Int, String> in
                return key.withValue(two) { () -> Result<Int, String> in
                    let values = [1, 2, 3].stream().map { x in
                        let left = tasks.remainingTime().map({ left in left.asMilliseconds() }).unwrapOr(-1)
                        precondition(left > 0 && left <= 2000)
                        return key.value().span + x
                    }.buffer(capacity: 1).toArray()
                    precondition(values == [44,45,46])
                    return .err("domain failure")
                }
            }
            precondition(inside == .err(.operation("domain failure")))
            precondition(key.value() == one && tasks.remainingTime() == nil)
        }
    }
    print("ok")
}
"#;
    assert_eq!(run_finch("scoped_trace", program), ["ok"]);
}

#[test]
fn explicit_initializers_must_observe_nominal_send_bounds() {
    for key in ["tasks.Scoped<FileLike>", "tasks.Scoped"] {
        let source = format!(
            r#"
import tasks
class FileLike {{ var position: Int }}
func main() {{
    let key = {key}(default: FileLike(position: 0))
    print(key.value().position)
}}
"#
        );
        let msg = check_finch_fails("scoped_not_send", &source);
        assert!(msg.contains("Send") && msg.contains("FileLike"), "{msg}");
    }
    let msg = check_finch_fails(
        "scoped_file",
        r#"
import io
import tasks
func main() {
    guard let file = io.File.open("input").ok() else { return }
    let key = tasks.Scoped<File>(default: file)
}
"#,
    );
    assert!(msg.contains("Send") && msg.contains("File"), "{msg}");
    let msg = check_finch_fails(
        "scoped_private",
        "import tasks\nfunc main() { let bad = tasks.readScopedValue(1, 42) }",
    );
    assert!(
        msg.contains("private") || msg.contains("readScopedValue"),
        "{msg}"
    );
}

#[test]
fn deadline_bounds_sqlite_busy_and_vm_steps_then_restores_the_connection() {
    let root = TempDir::new().unwrap();
    let src = r#"
import tasks
import sqlite
import sql
import time
func main() -> Result<Void, SqlError> {
    let db = sqlite.open("TEST_DATABASE")?
    let writer = sqlite.open("TEST_DATABASE")?
    let _ = writer.execBatch("PRAGMA busy_timeout=3000;")?
    let _ = db.pinned { own in
        let _ = own.execBatch("CREATE TABLE IF NOT EXISTS events(id INTEGER); BEGIN IMMEDIATE;")?
        let limit = tasks.withTimeout(time.Duration.milliseconds(40)) { () -> Result<Int, SqlError> in
            let _ = writer.execBatch("INSERT INTO events VALUES (1);")?
            return .ok(1)
        }
        match limit {
            case .err(.expired) => print("expired")
            case let .err(.operation(e)) => print(e)
            case .ok(_) => print("unexpected")
        }
        return own.execBatch("ROLLBACK;")
    }?
    let ms = sql.queryOne(writer, "PRAGMA busy_timeout", decodeRow: { r in r.int("timeout") })?
    print(ms)
    let busy = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, SqlError> in
        let _ = writer.execBatch("WITH RECURSIVE big(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM big WHERE x < 100000000) SELECT SUM(x) FROM big;")?
        return .ok(1)
    }
    match busy {
        case .err(.expired) => print("interrupted")
        case let .err(.operation(e)) => print(e)
        case .ok(_) => print("unexpected")
    }
    let _ = writer.execBatch("INSERT INTO events VALUES (2);")?
    writer.close()
    db.close()
    return .ok(())
}
"#.replace("TEST_DATABASE", root.path().join("budget.sqlite").to_str().unwrap());
    assert_eq!(
        run_finch("sqlite_budget", &src),
        ["expired", "3000", "interrupted"]
    );
}

#[test]
fn exhausted_budget_cannot_start_a_write_after_argument_evaluation() {
    let source = r#"
import fs
import tasks
import tempfile
import time

func afterDeadline() -> String {
    while tasks.remainingTime().map({ left in left.asMilliseconds() }).unwrapOr(0) > 0 {}
    return "late"
}

func main() -> Result<Void, fs.FsError> {
    return tempfile.withTempDir(prefix: "no-late-io-") { directory in
        let file = directory.childPath("target")
        fs.write(file, "original")?
        let result = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Void, fs.FsError> in
            let saved = fs.write(file, afterDeadline())
            print("continued")
            return saved
        }
        match result {
            case .err(.expired) => print("expired")
            case _ => print("unexpected")
        }
        print(fs.readString(file)?)
        return .ok(())
    }
}
"#;
    for release in [false, true] {
        let output = run_finch_profile("deadline_side_effect", source, release);
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "expired\noriginal\n"
        );
    }
}

#[cfg(unix)]
#[test]
fn process_cancellation_drains_without_running_the_next_statement() {
    let source = r#"
import process
import tasks
import sync
import time

func main() {
    let resumed = Atomic(0)
    for i in 0..<3 {
        let result = tasks.withTimeout(time.Duration.milliseconds(30)) { () -> Result<Void, ProcessError> in
            let cmd = Command.new("/bin/sleep").arg("2")
            let finished = process.runCommand(cmd)
            let _ = resumed.add(1)
            return finished.map { _ in () }
        }
        match result {
            case .err(.expired) => print("expired")
            case _ => precondition(false)
        }
    }
    withScope { scope in
        let stop = tasks.Cancellation()
        scope.spawn {
            tasks.sleep(time.Duration.milliseconds(50))
            stop.cancel()
        }
        let result = tasks.withCancellation(stop) { () -> Result<Void, ProcessError> in
            let cmd = Command.new("/bin/sleep").arg("2")
            let finished = process.runCommand(cmd)
            let _ = resumed.add(1)
            return finished.map { _ in () }
        }
        match result {
            case .err(.cancelled) => print("cancelled")
            case _ => precondition(false)
        }
    }
    print(resumed.read())
}
"#;
    for release in [false, true] {
        let output = run_finch_profile("cancel_pending_process", source, release);
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "expired\nexpired\nexpired\ncancelled\n0\n"
        );
    }
}

/// A generated program enters through the C ABI and bypasses the Rust
/// executable startup that normally fills holes in the descriptor table.
/// In particular, the event loop must never reuse stdout as a poller.
#[cfg(unix)]
#[test]
fn closed_standard_streams_cannot_become_runtime_descriptors() {
    let source = r#"
import io
import process

func main() -> Result<Void, IOError> {
    for path in ["/dev/fd/0", "/dev/fd/1", "/dev/fd/2"] {
        if !process.args().contains(path) { continue }
        let file = io.File.openReadOnly(path)?
        let line = file.readLine()?
        precondition(line.isEmpty)
    }
    print("discarded")
    let command = process.Command.new("/bin/echo").arg("kept").stdinInherit().stderrInherit()
    let text = process.runCommand(command).andThen { out in out.stdoutText() }
    precondition(text == .ok("kept\n"))
    return .ok(())
}
"#;
    for release in [false, true] {
        let (_dir, exe) = build_finch_profile("standard_streams", source, release);
        for mask in 1..8 {
            let mut launch = Command::new("/bin/sh");
            launch
                .args([
                    "-c",
                    r#"
                case "$2" in 1|3|5|7) exec 0<&- ;; esac
                case "$2" in 2|3|6|7) exec 1>&- ;; esac
                case "$2" in 4|5|6|7) exec 2>&- ;; esac
                program=$1
                shift 2
                exec "$program" "$@"
            "#,
                    "finch",
                ])
                .arg(&exe)
                .arg(mask.to_string());
            for fd in 0..3 {
                if mask & (1 << fd) != 0 {
                    launch.arg(format!("/dev/fd/{fd}"));
                }
            }
            let output = run_bounded(&mut launch, std::time::Duration::from_secs(15));
            assert!(
                output.status.success(),
                "closed {mask:03b}, release={release}: {:?}, {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            if mask & 2 == 0 {
                assert_eq!(output.stdout, b"discarded\n");
            } else {
                assert!(output.stdout.is_empty());
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn process_early_stdin_close_does_not_signal_the_finch_writer() {
    // Command restores the default SIGPIPE action for the executable. Rust
    // runtime unit tests would otherwise inherit libstd's ignored SIGPIPE.
    let source = r#"
import process

func main() -> Result<Void, ProcessError> {
    let data = "x".repeating(1024 * 1024)
    let output = process.runCommand(Command.new("/usr/bin/true").stdinText(data))?
    print(output.success())
    let signaled = process.run("/bin/sh", args: ["-c", "kill -PIPE $$"])?
    print(signaled.success())
    return .ok(())
}
"#;
    for release in [false, true] {
        let output = run_finch_profile("closed_stdin", source, release);
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "true\nfalse\n");
    }
}

#[cfg(unix)]
#[test]
fn signal_listeners_cancel_idle_http_and_allow_the_final_transaction_to_commit() {
    use nix::sys::signal::{
        Signal::{SIGINT, SIGTERM},
        kill,
    };
    use nix::unistd::Pid;
    // Exercise actual process-directed signals against a dedicated child.
    // The parent test process never changes its own signal dispositions.
    let source = r#"
import tasks
import process
import http
import fs
import sqlite
import sql
import time

func serve(_ outer: Cancellation) -> Result<Void, SignalError<HttpError>> {
    return process.withSignalCancel([.interrupt, .terminate]) { stop in
        let router = Router.builder().get("/") { _ in Response.ok("ok") }.build()?
        let server = Server.bind("127.0.0.1:0", maxInFlight: 1)?
        precondition(server.localPort() > 0 && !stop.isCancelled() && !outer.isCancelled())
        let _ = fs.write("ready", "waiting").mapError { _ in HttpError.transport("marker") }?
        server.serve(router, until: stop)?
        precondition(stop.isCancelled() && outer.isCancelled())
        tasks.sleep(time.Duration.milliseconds(100))
        return .ok(())
    }
}

func main() {
    let failed = process.withSignalCancel([.interrupt, .kill]) { _ -> Result<Int, String> in
        precondition(false)
        return .ok(0)
    }
    match failed {
        case .err(.registration(_)) => print("rejected")
        case _ => precondition(false)
    }
    let operation = process.withSignalCancel([.interrupt]) { outer -> Result<Int, String> in
        precondition(serve(outer).isOk)
        return .err("body")
    }
    match operation {
        case let .err(.operation(message)) => print(message)
        case _ => precondition(false)
    }
    let fresh = process.withSignalCancel([.terminate]) { stop -> Result<Int, String> in
        precondition(!stop.isCancelled())
        let db = sqlite.inMemory().mapError { _ in "cannot open database" }?
        let _ = db.execBatch("CREATE TABLE rows(id INTEGER);").mapError { _ in "cannot start" }?
        precondition(fs.write("next", "waiting").isOk)
        let _ = db.execBatch("WITH RECURSIVE items(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM items WHERE i<250000) INSERT INTO rows SELECT i FROM items;").mapError { _ in "cannot insert" }?
        let cancel = tasks.withCancellation(stop) { () -> Result<Int, Never> in
            tasks.sleep(time.Duration.seconds(5))
            return .ok(42)
        }
        precondition(stop.isCancelled() && cancel.isErr)
        let rows = sql.queryOne(db, "SELECT COUNT(*) AS n FROM rows", decodeRow: { row in row.int("n") }).mapError { _ in "cannot read" }?
        db.close()
        return .ok(rows)
    }
    print(fresh.unwrapOr(-1))
}
"#;
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("signal.finch");
    let binary = tmp.path().join("signal");
    fs::write(&input, source).unwrap();
    let build = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .arg("build")
        .arg(&input)
        .arg("-o")
        .arg(&binary)
        .arg("--runtime-lib")
        .arg(runtime_lib())
        .arg("--no-cache")
        .current_dir(workspace_root())
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let mut child = Command::new(&binary)
        .current_dir(tmp.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    for (marker, signals) in [("ready", &[SIGINT, SIGINT][..]), ("next", &[SIGTERM][..])] {
        while !tmp.path().join(marker).is_file()
            && child.try_wait().unwrap().is_none()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        if !tmp.path().join(marker).is_file() {
            break;
        }
        for signal in signals {
            std::thread::sleep(std::time::Duration::from_millis(8));
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if let Err(err) = kill(Pid::from_raw(child.id() as i32), *signal) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("could not signal test child: {err}");
            }
        }
    }
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("signal cancellation did not wake the server");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{:?} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "rejected\nbody\n250000\n"
    );
}

#[test]
fn same_task_closures_alias_the_variable_after_reassignment() {
    let src = r#"
class Flight { var remaining: Int }
func main() {
    var current = Flight(remaining: 1)
    let next = Flight(remaining: 2)
    let read = { current.remaining }
    let change = { current = next }
    print(read())
    change()
    print(read())
    current = Flight(remaining: 3)
    print(read())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("same_task_alias", src, release);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"1\n2\n3\n");
    }
}

#[test]
fn archive_requires_seekable_zip_and_a_root_for_extraction() {
    let diagnostic = check_finch_fails(
        "archive_seek",
        r#"import bytes
import io
import zip
func main() {
    let sequential = io.limitReader(bytes.ByteReader.fromBytes([]), maxBytes: 20)
    let _ = zip.reader(sequential)
}"#,
    );
    assert!(diagnostic.contains("RandomAccess"), "{diagnostic}");
    let diagnostic = check_finch_fails(
        "archive_root",
        r#"import archive
import bytes
import tar
func main() {
    let source = tar.reader(bytes.ByteReader.fromBytes([]))
    let _ = archive.extract(source, to: "/tmp", directory: "test")
}"#,
    );
    assert!(diagnostic.contains("Root"), "{diagnostic}");
}

#[test]
fn archive_root_publication_is_exclusive_and_cancellation_discards_partial_files() {
    let program = r#"import archive
import bytes
import fs
import io
import tar
import tasks
import time
import zip

class Interrupted {
    let stop: Cancellation
    var reads: Int = 0
}

impl ArchiveReader for Interrupted {
    func next() -> Result<Entry?, ArchiveError> {
        .ok(.some(Entry(name: "one/two/partial", kind: .file, size: 2)))
    }
    func read(_ maxBytes: Int) -> Result<[UInt8], ArchiveError> {
        self.reads += 1
        if self.reads == 1 { return .ok([49]) }
        self.stop.cancel()
        tasks.sleep(time.Duration.seconds(1))
        return .ok([50])
    }
}

func verify() -> Result<Void, ArchiveError> {
    let root = fs.openRoot("ROOT").mapError { e in ArchiveError(entry: "root", issue: .file(e)) }?
    let tape = bytes.ByteWriter.empty()
    let out = tar.writer(tape)
    out.addFile("one/two/three", data: [48, 49])?
    out.addDirectory("one/two")?
    out.finish()?
    let truncated = tar.reader(bytes.ByteReader.fromBytes(tape.toBytes().dropLast(1)))
    precondition(archive.extract(truncated, to: root, directory: "partial").isErr)
    let duplicate = tar.reader(bytes.ByteReader.fromBytes(tape.toBytes()))
    precondition(archive.extract(duplicate, to: root, directory: "existing").isErr)
    let link = tar.reader(bytes.ByteReader.fromBytes(tape.toBytes()))
    precondition(archive.extract(link, to: root, directory: "link").isErr)
    let valid = tar.reader(bytes.ByteReader.fromBytes(tape.toBytes()))
    archive.extract(valid, to: root, directory: "published")?
    let buffer = bytes.ByteWriter.empty()
    let archiveOut = zip.writer(buffer)
    archiveOut.addFile("Mixed/file", data: [1], compression: .deflate)?
    archiveOut.addFile("mixed/other", data: [2])?
    archiveOut.finish()?
    let input = zip.reader(io.MemoryFile(bytes: buffer.toBytes()))?
    let distinct = archive.extract(input, to: root, directory: "case-test")
    precondition(distinct.isOk == DISTINCT)
    return .ok(())
}

func main() {
    match verify() {
        case .ok(_) => print("ok")
        case let .err(error) => print(error.description())
    }
    let stop = tasks.Cancellation()
    let result = tasks.withCancellation(stop) { () -> Result<Void, ArchiveError> in
        let root = fs.openRoot("ROOT").mapError { e in ArchiveError(entry: "root", issue: .file(e)) }?
        return archive.extract(Interrupted(stop: stop), to: root, directory: "cancelled")
    }
    match result {
        case .err(.cancelled) => print("cancelled")
        case _ => precondition(false)
    }
    // The bounded onExit path hands pending files and directories to cleanup workers.
    var attempts = 0
    while fs.readDir("ROOT").unwrapOr([]).count > EXPECTED && attempts < 200 {
        tasks.sleep(time.Duration.milliseconds(5))
        attempts += 1
    }
}
"#;
    for release in [false, true] {
        let root = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let base = root.path();
        fs::create_dir(base.join("existing")).unwrap();
        fs::write(base.join("existing/keep"), b"unchanged").unwrap();
        std::os::unix::fs::symlink(external.path(), base.join("link")).unwrap();
        let distinct = !base.join("EXISTING").exists();
        let expected = if distinct { 4 } else { 3 };
        let source = program
            .replace("ROOT", base.to_str().unwrap())
            .replace("DISTINCT", if distinct { "true" } else { "false" })
            .replace("EXPECTED", &expected.to_string());
        let output = run_finch_profile("archive_extract", &source, release);
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\ncancelled\n");
        assert_eq!(
            fs::read(base.join("published/one/two/three")).unwrap(),
            b"01"
        );
        assert_eq!(fs::read(base.join("existing/keep")).unwrap(), b"unchanged");
        assert!(fs::read_dir(external.path()).unwrap().next().is_none());
        assert!(!base.join("cancelled").exists());
        assert!(!base.join("partial").exists());
        assert_eq!(base.join("case-test").exists(), distinct);
        assert_eq!(fs::read_dir(base).unwrap().count(), expected);
    }
}

#[test]
fn getter_preserves_mutable_closure_captures_and_generic_receivers() {
    let src = r#"
struct Meter {
    let samples: [Int]
    var total: Int {
        var sum = 0
        self.samples.forEach { value in sum += value }
        return sum
    }
}
class Box<T> {
    let stored: T
    var value: T { self.stored }
}
func main() {
    let meter = Meter(samples: [1, 3, 5])
    print(Box(stored: meter).value.total)
    print(meter.total)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("getter_captures", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "9\n9\n");
    }
}

#[test]
fn reject_getter_return_with_wrong_type() {
    let diagnostic = check_finch_fails(
        "bad_getter",
        r#"struct Meter { var total: Int { "not a number" } }"#,
    );
    assert!(diagnostic.contains("return value"), "{diagnostic}");
    assert!(diagnostic.contains("bad_getter.finch"), "{diagnostic}");
}

#[test]
fn static_trait_call_uses_receiver_for_unrelated_result() {
    let src = r#"
trait Tag {
    static func tag() -> Int
    static func tag<U>(_ value: U) -> Int
}
struct Item { let n: Int }
struct Other { let n: Int }
impl Tag for Item {
    static func tag() -> Int { 7 }
    static func tag<U>(_ value: U) -> Int { 13 }
}
impl Tag for Other {
    static func tag() -> Int { 9 }
    static func tag<U>(_ value: U) -> Int { 17 }
}
func tagged<T: Tag>(_ x: T) {
    print(T.tag())
    print(T.tag("method argument"))
}
func main() {
    tagged(Item(n: 3))
    tagged(Other(n: 1))
}
"#;
    for release in [false, true] {
        let out = run_finch_profile(
            "static_trait_uses_receiver_for_unrelated_result",
            src,
            release,
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "7\n13\n9\n17\n");
    }
}

#[test]
fn static_trait_call_uses_receiver_for_optional_self() {
    let src = r#"
trait Parseable {
    static func parse(_ text: String) -> Self?
}
struct Port { let number: Int }
impl Parseable for Port {
    static func parse(_ text: String) -> Port? {
        if text == "http" { return .some(Port(number: 80)) }
        return nil
    }
}
trait Fallback { static func fallback() -> Self }
impl Fallback for Port {
    static func fallback() -> Port { Port(number: 443) }
}
func parseOrDefault<T: Parseable & Fallback>(_ text: String) -> T {
    T.parse(text) ?? T.fallback()
}
func main() {
    let http: Port = parseOrDefault("http")
    let fallback: Port = parseOrDefault("unknown")
    print(http.number)
    print(fallback.number)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("static_trait_uses_receiver_for_optional_self", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "80\n443\n");
    }
}

#[test]
fn builtin_trait_call_equatable_values() {
    let src = r#"
struct Entry: Equatable { let name: String }
func same<T: Equatable>(_ a: T, _ b: T) -> Bool { a.equals(b) }
func main() {
    let a = Entry(name: "A")
    let b = Entry(name: "B")
    print(same([a], [a]))
    print(same([a], [b]))
    let empty: Int? = nil
    print(same(empty, empty))
    print(same(empty, .some(1)))
    let ok: Result<Int, String> = .ok(1)
    print(same(ok, .err("error")))
    print(same((1, "a"), (1, "a")))
    print(same(["a": 1, "b": 2], ["b": 2, "a": 1]))
    print(same(Set.from([2, 1]), Set.from([1, 3])))
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("equatable_values", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "true\nfalse\ntrue\nfalse\nfalse\ntrue\ntrue\nfalse\n"
        );
    }
}

#[test]
fn builtin_trait_call_comparable_ordering() {
    let src = r#"
struct Reverse: Equatable { let n: Int }
impl Comparable for Reverse {
    func compare(to other: Reverse) -> Ordering {
        if self.n > other.n { return .less }
        if self.n < other.n { return .greater }
        return .equal
    }
}
func order<T: Comparable>(_ lhs: T, _ rhs: T) -> Int {
    match lhs.compare(to: rhs) {
        case .less => -1
        case .equal => 0
        case .greater => 1
    }
}
func main() {
    print(order(-4, 1))
    print(order(UInt8(255), UInt8(1)))
    print(order(2.0, 2.0))
    print(order(-0.0, 0.0))
    print(order("z", "é"))
    print(order("abc", "ab"))
    print(order("a", "a"))
    print(order(Reverse(n: 1), Reverse(n: 2)))
    let nan = 0.0 / 0.0
    print(order(nan, 0.0))
    print(order(0.0, nan))
    print(order(nan, nan))
    print(nan == nan)
    print(-0.0 == 0.0)
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("comparable_ordering", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "-1\n1\n0\n0\n-1\n1\n0\n1\n1\n-1\n0\nfalse\ntrue\n"
        );
    }
}

#[test]
fn builtin_trait_call_set_hash_is_independent_of_insertion_order() {
    let src = r#"
func digest<T: Hashable>(_ value: T) -> Int {
    let h = Hasher()
    value.hash(into: h)
    return h.finish()
}
func combined<T: Hashable>(_ value: T) -> Int {
    let h = Hasher()
    h.combine(value)
    return h.finish()
}
func main() {
    let a = Set.from([1, 2, 3, 2])
    let b = Set.from([3, 2, 1])
    let c = Set.from([3, 4, 1])
    print(digest(a) == digest(b))
    print(digest(a) != digest(c))
    print(combined(a) == digest(a))
    let empty = Set<Int>()
    print(digest(empty) != digest(a))
    let left = Set.from([Set.from(["one", "two"]), Set.from(["three"])])
    let right = Set.from([Set.from(["three"]), Set.from(["two", "one"])])
    print(digest(left) == digest(right))
    print(Set.from([a, b, c]).count)
    print(digest([a, c]) != digest([c, a]))
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("set_hash", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "true\ntrue\ntrue\ntrue\ntrue\n2\ntrue\n"
        );
    }
}

#[test]
fn builtin_trait_call_set_hash_preserves_scope_cleanup_for_user_witnesses() {
    let src = r#"
struct Key: Equatable { let n: Int }
impl Hashable for Key {
    func hash(into h: Hasher) { h.combine(self.n) }
}
func add() -> Int { 7 }
func main() {
    let a = Key(n: 3)
    let b = Key(n: 5)
    let xs = Set.from([a, b])
    let ys = Set.from([b, a])
    let h = Hasher()
    let h2 = Hasher()
    par let result = add()
    h.combine(xs)
    ys.hash(into: h2)
    print(result)
    print(h.finish() == h2.finish())
}
"#;
    for release in [false, true] {
        let out = run_finch_profile("set_hash_cleanup", src, release);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "7\ntrue\n");
    }
}
