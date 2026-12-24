//! Check physical allocation as well as lifetime, aliasing and cleanup.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

fn allocations(clif: &str, name: &str) -> usize {
    let prefix = format!("{name}$d");
    let body = clif
        .split("; === ")
        .find(|body| {
            body.starts_with(&prefix)
                && body
                    .lines()
                    .next()
                    .is_some_and(|line| !line.contains("$closure_"))
        })
        .unwrap_or_else(|| panic!("missing function {name} in generated CLIF"));
    let Some(allocator) = body
        .lines()
        .find(|line| line.ends_with("; rt_alloc_obj"))
        .and_then(|line| line.split_whitespace().next())
    else {
        return 0;
    };
    body.matches(&format!("call {allocator}(")).count()
}

fn check(name: &str, source: &str, sites: &[(&str, usize)], expected: &str) {
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile(name, source, release);
        let dump = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-clif")
                .arg(dir.path().join(format!("{name}.finch")))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(dump.status.success(), "{dump:?}");
        let clif = String::from_utf8(dump.stdout).expect("UTF-8 CLIF");
        for &(function, count) in sites {
            assert_eq!(
                allocations(&clif, function),
                count,
                "{function}, release={release}"
            );
        }
        let run = common::run_bounded(&mut Command::new(binary), Duration::from_secs(20));
        assert!(run.status.success(), "{run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "{name}, release={release}"
        );
    }
}

#[test]
fn forwarded_aliases_and_siblings_share_scalars_across_parks() {
    check(
        "safe",
        r#"
import tasks
import time

func repeatAction(_ action: () -> Int, _ remaining: Int) -> Int {
    if remaining == 0 { return action() }
    let next = action
    tasks.yieldNow()
    return repeatAction(next, remaining - 1)
}

func bridge(_ action: () -> Int) -> Int {
    let alias = action
    return repeatAction(alias, 5) + action()
}

func delayed(_ n: Int) -> Int {
    tasks.sleep(time.Duration.milliseconds(1))
    return n
}

func example(_ n: Int) -> Int {
    var sum = 1
    var count: UInt8 = 0
    var negative = false
    var amount = 0.25
    let bump: () -> Int = {
        sum += delayed(n)
        count += 1
        amount += 0.5
        negative = !negative
        return sum
    }
    let read: () -> Int = { return sum }
    let result = bridge(bump)
    if negative || count != 2 || amount != 1.25 { return -1 }
    sum += 2
    return result + read()
}

func visit(_ n: Int, _ work: (Int) -> Void) {
    var i = 0
    while i < n {
        work(i)
        i += 1
    }
}

func aggregate(_ n: Int) -> Int {
    var total = 0
    visit(n) { i in total += i }
    return total
}

func main() {
    print(example(20))
    print(aggregate(5))
}
"#,
        &[("example", 0), ("aggregate", 0)],
        "105\n10\n",
    );
}

#[test]
fn cancellation_runs_cleanup_before_retiring_the_frame() {
    check(
        "cancel",
        r#"
import sync
import tasks
import time

let sleeping = Atomic(0)
let released = Atomic(0)

func hold(_ n: Int) -> Result<Int, Never> {
    var step = n
    let pause: () -> Void = {
        step += 1
        _ = sleeping.add(1)
        tasks.sleep(time.Duration.minutes(1))
        step += 100
    }
    scoped(pause, onExit: { _ = released.add(step) })
    return .ok(step)
}

func main() {
    let stop = tasks.Cancellation()
    let result = withScope { scope in
        scope.spawn {
            while sleeping.read() == 0 { tasks.yieldNow() }
            stop.cancel()
        }
        return tasks.withCancellation(stop) { hold(40) }
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    print(released.read())
}
"#,
        &[("hold", 0)],
        "41\n",
    );
}

#[test]
fn unsupported_captures_keep_heap_storage() {
    check(
        "fallback",
        r#"
func use(_ action: () -> Int) -> Int { action() }
func keep(_ action: () -> Int) -> () -> Int {
    let alias = action
    return alias
}

func reader(_ n: Int) -> () -> Int {
    var x = n
    let read: () -> Int = { x }
    let step: () -> Int = { x += 1; return x }
    _ = use(step)
    return keep(read)
}

func nested(_ n: Int) -> () -> Int {
    var x = n
    let make: () -> () -> Int = { return { x += 1; return x } }
    return make()
}

func repeated() -> Int {
    var x = 0
    var i = 0
    while i < 5 {
        let update: () -> Int = { x += i; return x }
        _ = update()
        i += 1
    }
    return x
}

func strings() -> String {
    var text = "A"
    let update: () -> Void = { text = text + "B" }
    update()
    return text
}

struct Saved {
    let work: () -> Int
}

func intoStorage(_ n: Int) -> Saved {
    var x = n
    let next: () -> Int = { x += 1; return x }
    return Saved(work: next)
}

func mixed(_ input: String) -> Int {
    var sum = 1
    let update: () -> Void = { sum += input.count }
    update()
    return sum
}

func indirect() -> Int {
    let apply: (() -> Int) -> Int = use
    var x = 4
    let update: () -> Int = { x += 1; return x }
    return apply(update)
}

func main() {
    let read = reader(10)
    let next = nested(20)
    let saved = intoStorage(30)
    print(read())
    print(next())
    print(next())
    print(repeated())
    print(strings())
    print(mixed("AB"))
    print(indirect())
    print(saved.work())
    print(saved.work())
}
"#,
        &[
            ("reader", 3),
            ("nested", 2),
            ("intoStorage", 2),
            ("repeated", 3),
            ("strings", 2),
            ("mixed", 2),
            ("indirect", 2),
        ],
        "11\n21\n22\n10\nAB\n3\n5\n31\n32\n",
    );
}

#[test]
fn tail_position_rebinding_and_overlapping_loop_instances_preserve_identity() {
    check(
        "lifetime",
        r#"
import tasks
import time

func forward(_ n: Int, _ work: () -> Int) -> Int {
    if n == 0 {
        tasks.sleep(time.Duration.milliseconds(1))
        return work()
    }
    return forward(n - 1, work)
}

func tail(_ n: Int) -> Int {
    var count = n
    let next: () -> Int = { count += 1; return count }
    return forward(10, next)
}

func rebound(_ change: Bool) -> Int {
    var first = 1
    var second = 10
    var chosen: () -> Int = { first += 1; return first }
    let saved = chosen
    if change {
        chosen = { second += 1; return second }
    }
    return chosen() * 100 + saved()
}

func captured(_ n: Int) -> () -> Int {
    var count = n
    let next: () -> Int = { count += 1; return count }
    return { next() }
}

func reboundEscape(_ change: Bool) -> () -> Int {
    var first = 10
    var second = 20
    var chosen: () -> Int = { first += 1; return first }
    if change {
        chosen = { second += 1; return second }
    }
    return chosen
}

func reused() -> Int {
    var old: () -> Int = { 0 }
    var i = 0
    var total = 0
    while i < 3 {
        var count = i * 10
        let next: () -> Int = { count += 1; return count }
        // The previous callback still owns a different count.
        total = total * 100 + old()
        old = next
        i += 1
    }
    return total * 100 + old()
}

func main() {
    let wrapped = captured(30)
    let early = reboundEscape(false)
    let late = reboundEscape(true)
    print(tail(40))
    print(rebound(false))
    print(rebound(true))
    print(wrapped())
    print(wrapped())
    print(early())
    print(late())
    print(reused())
}
"#,
        &[
            ("tail", 0),
            ("rebound", 0),
            ("captured", 3),
            ("reboundEscape", 4),
            ("reused", 2),
        ],
        "41\n203\n1102\n31\n32\n11\n21\n11121\n",
    );
}
#[test]
fn immutable_and_mutable_capture_frames_survive_linked_recursion() {
    check(
        "linked_captures",
        r#"
import tasks
typealias Action = () -> Int

func run(_ action: Action) -> Int {
    tasks.yieldNow()
    return action()
}

func localConstant(_ n: Int) -> Int {
    run { n + 1 }
}

func escapedConstant(_ n: Int) -> Action {
    return { n + 1 }
}

func descend(_ depth: Int, _ previous: Action) -> Int {
    var local = depth * 10
    let action: Action = { local += 1; return local }
    precondition(action() == depth * 10 + 1)
    if depth == 0 {
        tasks.yieldNow()
        precondition(previous() == 12)
        return action()
    }
    let old = previous
    let inside = descend(depth - 1, action)
    let second = action()
    precondition(second == depth * 10 + 3)
    precondition(old() == (depth + 1) * 10 + 2)
    return inside + second
}

func total(_ depth: Int) -> Int {
    var first = (depth + 1) * 10 + 1
    let initial: Action = { first += 1; return first }
    return descend(depth, initial)
}

func main() {
    let n = 8192
    let saved = escapedConstant(20)
    par let sum = total(n)
    precondition(sum == 2 + 5 * n * (n + 1) + 3 * n)
    print(localConstant(20) + saved())
}
"#,
        &[
            ("localConstant", 0),
            ("escapedConstant", 1),
            ("descend", 0),
            ("total", 0),
        ],
        "42\n",
    );
}
