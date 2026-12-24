//! An outstanding `par let …?` can interrupt its owner and siblings even
//! while they wait directly on an actor. A successful result removes that
//! escape from the cycle. Check the fatal cases in bounded subprocesses.

#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

pub mod common;

const ACTORS: &str = r#"import process
import sync
import tasks
import time

let inRelay = Atomic(0)

actor Desk { var calls: Int }
actor Relay { var calls: Int }

impl Desk {
    func start(_ relay: Relay) -> Int {
        self.calls += 1
        return relay.forward(self)
    }

    func finish() -> Int {
        precondition(false)
        return 0
    }

    func count() -> Int { self.calls }
}

impl Relay {
    func forward(_ desk: Desk) -> Int {
        self.calls += 1
        _ = inRelay.add(1)
        return desk.finish()
    }

    func count() -> Int { self.calls }
}

func decision(_ succeeds: Bool) -> Result<Int, String> {
    while inRelay.read() == 0 { tasks.yieldNow() }
    // Both turns are now held. Give the caller time to park. The expected
    // result is the same if the caller is preempted before attempting finish.
    tasks.sleep(time.Duration.milliseconds(25))
    if succeeds {
        print("sibling succeeded")
        return .ok(0)
    }
    return .err("cancelled by sibling")
}

"#;

const INDEPENDENT: &str = r#"func invoke(_ desk: Desk, _ relay: Relay, _ nested: Bool) -> Int {
    if nested {
        par let value = desk.start(relay)
        return value
    }
    return desk.start(relay)
}

func recursiveCall(_ desk: Desk, _ relay: Relay, _ nested: Bool) -> Result<Int, String> {
    .ok(invoke(desk, relay, nested))
}

func exercise(_ desk: Desk, _ relay: Relay, _ args: [String]) -> Result<Int, String> {
    let nested = args.contains("--nested")
    if args.contains("--alone") {
        // A child stuck on its own request cannot cancel itself.
        par let value = recursiveCall(desk, relay, nested)?
        return .ok(value)
    }
    if args.contains("--last") {
        // The caller only waits from here on, so it may run the second child
        // itself. That must not change who can still cancel the first one.
        par let value = invoke(desk, relay, nested)
        par let result = decision(args.contains("--success"))?
        return .ok(value + result)
    }

    par let result = decision(args.contains("--success"))?
    if args.contains("--parent") {
        let value = invoke(desk, relay, nested)
        return .ok(value + result)
    }
    par let value = invoke(desk, relay, nested)
    return .ok(value + result)
}

"#;

// A child annotated with ? only provides a way out if it can still finish.
// Test waits before and after the actor call, including a second generation
// of fallible work that can interrupt the first.
const BLOCKED: &str = r#"impl Desk {
    func read() -> Result<Int, String> { .ok(self.calls) }

    func readTwice(_ drain: Bool) -> Result<Int, String> {
        par let a = self.read()?
        par let b = self.read()?
        if drain { return .ok(0) }
        return .ok(a + b)
    }
}

// Launch both children before either can make a cycle. They hold separate
// pairs of actors and neither can independently signal a failure.
let started = Atomic(0)

func recursiveCall(_ desk: Desk, _ relay: Relay) -> Result<Int, String> {
    _ = started.add(1)
    while started.read() < 2 { tasks.yieldNow() }
    return .ok(desk.start(relay))
}

func twoCycles(_ desk: Desk, _ relay: Relay) -> Result<Int, String> {
    par let a = recursiveCall(desk, relay)?
    par let b = recursiveCall(Desk(calls: 0), Relay(calls: 0))?
    return .ok(a + b)
}

func thirdChild(_ succeeds: Bool) -> Result<Int, String> {
    while inRelay.read() < 2 { tasks.yieldNow() }
    return decision(succeeds)
}

func check(_ desk: Desk, _ lock: Mutex<Int>, _ args: [String]) -> Result<Int, String> {
    while inRelay.read() == 0 { tasks.yieldNow() }
    let succeeds = args.contains("--success")
    if args.contains("--unrelated") {
        // A different pending join is still free to return an error.
        par let other = decision(succeeds)
        return other
    }
    if args.contains("--cascade") {
        // The direct caller blocks, but its own child can still cancel it.
        par let value = decision(succeeds)?
        return .ok(desk.count() + value)
    }

    // The potential canceller is itself stuck on the task holding Desk.
    tasks.sleep(time.Duration.milliseconds(10))
    if args.contains("--mutex") { return .ok(lock.read()) }
    return .ok(desk.count())
}

func exercise(_ desk: Desk, _ relay: Relay, _ args: [String]) -> Result<Int, String> {
    if args.contains("--join") || args.contains("--drain") {
        return desk.readTwice(args.contains("--drain"))
    }

    if args.contains("--two-cycles") {
        if args.contains("--third") {
            par let other = thirdChild(args.contains("--success"))?
            let value = twoCycles(desk, relay)?
            return .ok(value + other)
        }
        return twoCycles(desk, relay)
    }

    let lock = Mutex(1)
    if args.contains("--last") {
        par let value = desk.start(relay)
        par let result = check(desk, lock, args)?
        return .ok(value + result)
    }
    par let result = check(desk, lock, args)?
    if args.contains("--mutex") {
        let value = lock.withLock { n in (n, desk.start(relay)) }
        return .ok(value + result)
    }
    if args.contains("--parent") {
        let value = desk.start(relay)
        return .ok(value + result)
    }
    par let value = desk.start(relay)
    return .ok(value + result)
}

"#;

const MAIN: &str = r#"func main() {
    let args = process.args()
    let desk = Desk(calls: 0)
    let relay = Relay(calls: 0)
    let result = exercise(desk, relay, args)
    guard case let .err(reason) = result else {
        precondition(false)
        return
    }
    precondition(desk.count() == 1 && relay.count() == 1)
    print(reason)
}
"#;

fn check_cycles(name: &str, exercise: &str, cancelled: &[&[&str]], trapped: &[&[&str]]) {
    let program = [ACTORS, exercise, MAIN].concat();
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile(name, &program, release);
        let run = |args: &[&str]| {
            common::run_bounded(
                Command::new(&binary).args(args).current_dir(dir.path()),
                Duration::from_secs(10),
            )
        };

        for &args in cancelled {
            let output = run(args);
            assert!(
                output.status.success(),
                "{name} release={release} {args:?}: {output:?}"
            );
            assert_eq!(output.stdout, b"cancelled by sibling\n");
            // The cycle may close before or after the sibling fails.
            let error = String::from_utf8_lossy(&output.stderr);
            let warnings = error
                .matches("finch runtime warning: these tasks wait")
                .count();
            let cycles = 1 + usize::from(args.contains(&"--two-cycles"));
            assert!(warnings <= cycles, "{name} {args:?}: {output:?}");
            assert_eq!(
                error.is_empty(),
                warnings == 0,
                "{name} {args:?}: {output:?}"
            );
        }

        for &args in trapped {
            let output = run(args);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.signal() == Some(nix::libc::SIGABRT)
                    && error.contains("trap: deadlock")
                    && error.contains("(held at ")
                    && error.matches(&format!("{name}.finch:")).count() >= 2,
                "{name} release={release} {args:?}: {output:?}"
            );
            if args.contains(&"--success") {
                assert_eq!(
                    output.stdout, b"sibling succeeded\n",
                    "{name} release={release} {args:?} diagnosed before the independent child succeeded"
                );
            }
            // A parent can run an unstarted child itself. The task then
            // waits for its own turn, with no join between two tasks.
            let (_, error) = error.split_once("runtime trap").expect("a trap");
            let own_turn = error.matches(" waiting for ").count() == 1;
            if args.contains(&"--join") {
                assert!(own_turn || error.contains("child join"), "{error}");
            }
            if args.contains(&"--drain") {
                assert!(own_turn || error.contains("child drain"), "{error}");
            }
        }
    }
}

#[test]
fn actor_cycle_waits_for_a_possible_sibling_failure() {
    check_cycles(
        "actor_cancel_cycles",
        INDEPENDENT,
        &[
            &[],
            &["--parent"],
            &["--nested"],
            &["--nested", "--parent"],
            &["--last"],
            &["--last", "--nested"],
        ],
        &[
            &["--alone"],
            &["--alone", "--nested"],
            &["--success"],
            &["--parent", "--success"],
            &["--nested", "--success"],
            &["--nested", "--parent", "--success"],
            &["--last", "--success"],
            &["--last", "--nested", "--success"],
        ],
    );
}

#[test]
fn actor_cycle_checks_what_the_fallible_child_needs() {
    check_cycles(
        "actor_blocked_sources",
        BLOCKED,
        &[
            &["--unrelated"],
            &["--cascade"],
            &["--cascade", "--parent"],
            &["--two-cycles", "--third"],
            &["--last", "--unrelated"],
            &["--last", "--cascade"],
        ],
        &[
            &[],
            &["--parent"],
            &["--mutex"],
            &["--join"],
            &["--drain"],
            &["--two-cycles"],
            &["--two-cycles", "--third", "--success"],
            &["--unrelated", "--success"],
            &["--cascade", "--success"],
            &["--cascade", "--parent", "--success"],
            &["--last"],
            &["--last", "--unrelated", "--success"],
            &["--last", "--cascade", "--success"],
        ],
    );
}

// A nested scope can start in a function with no handle for its caller's
// scope. While draining, the caller still owns Desk. An earlier failure
// must reach Relay before either task can finish. On success, neither can.
const NESTED_DRAIN: &str = r#"let cleaned = Atomic(0)

func revisit(_ desk: Desk, _ relay: Relay) -> Int {
    return scoped {
        relay.forward(desk)
    } onExit: {
        _ = cleaned.add(1)
    }
}

func during(_ desk: Desk, _ relay: Relay, _ args: [String]) -> Int {
    if args.contains("--unread") {
        par let ignored = revisit(desk, relay)
        return 0
    }
    withScope { scope in
        scope.spawn { _ = revisit(desk, relay) }
    }
    return 0
}

impl Desk {
    func holding(_ relay: Relay, _ args: [String]) -> Int {
        self.calls += 1
        return during(self, relay, args)
    }

    func waiting(_ relay: Relay, _ args: [String]) -> Result<Int, String> {
        self.calls += 1
        par let answer = decision(args.contains("--success"))?
        if args.contains("--inline") {
            withScope { scope in
                scope.spawn { _ = revisit(self, relay) }
            }
        } else {
            _ = during(self, relay, args)
        }
        return .ok(answer)
    }
}

func attempt(_ desk: Desk, _ relay: Relay, _ args: [String]) -> Result<Int, String> {
    if args.contains("--sibling") {
        // This interruption targets a sibling task rather than the parent.
        par let answer = decision(args.contains("--success"))?
        par let child = desk.holding(relay, args)
        return .ok(child + answer)
    }
    return desk.waiting(relay, args)
}

func exercise(_ desk: Desk, _ relay: Relay, _ args: [String]) -> Result<Int, String> {
    let result = attempt(desk, relay, args)
    precondition(cleaned.read() == 1)
    return result
}

"#;

#[test]
fn nested_drains_forward_interruption_before_waiting_for_cleanup() {
    check_cycles(
        "nested_drain",
        NESTED_DRAIN,
        &[
            &["--drain", "--inline"],
            &["--drain"],
            &["--drain", "--unread"],
            &["--drain", "--sibling"],
            &["--drain", "--sibling", "--unread"],
        ],
        &[
            &["--drain", "--inline", "--success"],
            &["--drain", "--success"],
            &["--drain", "--unread", "--success"],
            &["--drain", "--sibling", "--success"],
            &["--drain", "--sibling", "--unread", "--success"],
        ],
    );
}
