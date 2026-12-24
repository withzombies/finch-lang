//! Tasks that wait for each other. The program stops only if nothing can end
//! the cycle. Otherwise it reports the cycle once and goes on.

#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};
use std::time::Duration;

pub mod common;

const WARNING: &str = "finch runtime warning: these tasks wait for each other. \
                       They continue only if one of them is cancelled.\n";
const TRAP: &str = "finch runtime trap: deadlock (confirmed wait cycle)\n";

/// Two children take two mutexes in opposite order. Both hold their first
/// one before either asks for the second.
const CROSSED: &str = r#"import http
import process
import sync
import tasks

enum Stop: Debug { case early }

class Pair {
    let a: Mutex<Int>
    let b: Mutex<Int>
    let ready: Atomic<Int>
}

func pair() -> Pair { Pair(a: Mutex(1), b: Mutex(2), ready: Atomic(0)) }

func meet(_ ready: Atomic<Int>) {
    _ = ready.add(1)
    while ready.read() < 2 { tasks.yieldNow() }
}

func forward(_ p: Pair) -> Int {
    return p.a.withLock { x in
        meet(p.ready)
        return (x, p.b.withLock { y in (y, x + y) })
    }
}

func backward(_ p: Pair) -> Int {
    return p.b.withLock { x in
        meet(p.ready)
        return (x, p.a.withLock { y in (y, x + y) })
    }
}

func cross(_ p: Pair) -> Int {
    par let x = forward(p)
    par let y = backward(p)
    return x + y
}

func fail(_ p: Pair) -> Result<Int, Stop> {
    while p.ready.read() < 2 { tasks.yieldNow() }
    tasks.sleep(milliseconds: 50)
    return .err(.early)
}
"#;

fn runs(binary: &std::path::Path, args: &[&str]) -> Vec<Output> {
    let mut outputs = vec![common::run_bounded(
        Command::new(binary).args(args),
        Duration::from_secs(20),
    )];
    // The runtime starts one worker for every CPU that it may use.
    if cfg!(target_os = "linux") {
        let mut alone = Command::new("taskset");
        alone.args(["-c", "0"]).arg(binary).args(args);
        outputs.push(common::run_bounded(&mut alone, Duration::from_secs(20)));
    }
    outputs
}

fn check(name: &str, source: &str, cases: &[&str], verify: impl Fn(&str, &Output, &str)) {
    let program = [CROSSED, source].concat();
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile(name, &program, release);
        for &case in cases {
            for output in runs(&binary, &[case]) {
                let stderr = String::from_utf8_lossy(&output.stderr);
                verify(case, &output, &stderr);
            }
        }
    }
}

#[test]
fn a_cycle_that_something_can_still_end_is_reported_once() {
    let source = r#"
func body(_ p: Pair) -> Result<Int, Stop> {
    par let x = forward(p)
    par let y = backward(p)
    let n = fail(p)?
    return .ok(n + x + y)
}

func first(_ p: Pair) -> Result<Int, Stop> {
    par let n = fail(p)?
    par let x = forward(p)
    par let y = backward(p)
    return .ok(n + x + y)
}

func last(_ p: Pair) -> Result<Int, Stop> {
    par let x = forward(p)
    par let y = backward(p)
    par let n = fail(p)?
    return .ok(n + x + y)
}

func leaveLoop(_ p: Pair) {
    for n in [0, 1, 2].stream().parMap(limit: 3, { i in
        if i == 0 { return forward(p) }
        if i == 1 { return backward(p) }
        _ = fail(p)
        return 7
    }) {
        precondition(n == 7)
        break
    }
}

func main() {
    let p = pair()
    let which = process.args().last ?? ""
    if which == "loop" {
        leaveLoop(p)
    } else if which == "timeout" {
        let late = tasks.withTimeout(milliseconds: 200) { () -> Result<Int, Stop> in .ok(cross(p)) }
        precondition(late.err().isSome)
    } else {
        let result = if which == "body" { body(p) } else if which == "first" { first(p) } else { last(p) }
        precondition(result.err().isSome)
    }
    // The cancelled tasks have given their mutexes back.
    precondition(p.a.withLock { x in (x, x) } == 1)
    precondition(p.b.withLock { x in (x, x) } == 2)
    print("done")
}
"#;
    let cases = ["body", "first", "last", "loop", "timeout"];
    check("open_cycles", source, &cases, |case, output, stderr| {
        assert!(output.status.success(), "{case}: {output:?}");
        assert_eq!(output.stdout, b"done\n", "{case}");
        assert!(stderr.starts_with(WARNING), "{case}: {stderr}");
        assert_eq!(stderr.lines().count(), 3, "{case}: {stderr}");
        assert_eq!(stderr.matches("waiting for mutex").count(), 2, "{case}");
    });
}

#[test]
fn a_cycle_that_nothing_can_end_stops_the_program() {
    let source = r#"
actor Desk { var calls: Int }

impl Desk {
    func ask(_ p: Pair) -> Int {
        self.calls += 1
        meet(p.ready)
        return p.a.withLock { x in (x, x) }
    }
    func count() -> Int { self.calls }
}

// The mutex holder joins a child that needs the actor.
func hold(_ desk: Desk, _ p: Pair) -> Int {
    return p.a.withLock { x in
        meet(p.ready)
        par let n = desk.count()
        par let m = desk.count()
        return (x, n + m)
    }
}

func quiet(_ p: Pair) -> Result<Int, Stop> {
    while p.ready.read() < 2 { tasks.yieldNow() }
    tasks.sleep(milliseconds: 50)
    print("no error")
    return .ok(0)
}

func settled(_ p: Pair) -> Result<Int, Stop> {
    par let n = quiet(p)?
    par let x = forward(p)
    par let y = backward(p)
    return .ok(n + x + y)
}

func main() {
    let p = pair()
    let which = process.args().last ?? ""
    if which == "mixed" {
        let desk = Desk(calls: 0)
        par let x = desk.ask(p)
        par let y = hold(desk, p)
        print(x + y)
    } else if which == "settled" {
        print(f"{settled(p)!r}")
    } else {
        print(cross(p))
    }
}
"#;
    let cases = ["mutexes", "mixed", "settled"];
    check("final_cycles", source, &cases, |case, output, stderr| {
        assert_eq!(
            output.status.signal(),
            Some(nix::libc::SIGABRT),
            "{case}: {output:?}"
        );
        let (before, trap) = stderr.split_once(TRAP).expect("a trap");
        assert!(trap.contains("waiting for mutex"), "{case}: {stderr}");
        assert!(trap.contains("(held at "), "{case}: {stderr}");
        assert!(!trap.contains("rt_mutex"), "{case}: {stderr}");
        if case == "mutexes" {
            for name in ["func forward", "func backward"] {
                let at = CROSSED.lines().position(|line| line.contains(name));
                let at = at.expect("the function") + 1;
                // The function takes one lock here and waits for the other there.
                for line in [at + 1, at + 3] {
                    let place = format!(".finch:{line}:");
                    assert!(trap.contains(&place), "{place}: {stderr}");
                }
            }
        }
        // The parent or the other child may still run when the cycle closes.
        assert!(before.matches(WARNING).count() <= 1, "{case}: {stderr}");
        match case {
            "mixed" => assert!(trap.contains("waiting for actor"), "{stderr}"),
            "settled" => assert_eq!(output.stdout, b"no error\n", "{stderr}"),
            _ => {}
        }
    });
}

#[test]
fn a_server_reports_a_stuck_handler_and_answers_other_requests() {
    let source = r#"
func main() -> Result<Void, http.HttpError> {
    let p = pair()
    let router = http.Router.builder()
        .get("/stuck") { _ in http.Response.ok(f"{cross(p)}") }
        .get("/ok") { _ in http.Response.ok("fine") }
        .build()
    guard let routes = router.ok() else { return .ok(()) }
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 4, graceMs: 50)?
    let base = f"http://127.0.0.1:{server.localPort()}"
    let stop = tasks.Cancellation()
    withScope { scope in
        scope.spawn {
            _ = server.serve(routes, until: stop)
        }
        let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
        scope.spawn { _ = client.get(f"{base}/stuck") }
        while p.ready.read() < 2 { tasks.yieldNow() }
        tasks.sleep(milliseconds: 50)
        for _ in 0..<20 {
            guard let reply = client.get(f"{base}/ok").ok() else {
                precondition(false)
                break
            }
            precondition(reply.text() == .ok("fine"))
        }
        print("answered")
        stop.cancel()
    }
    return .ok(())
}
"#;
    check("stuck_handler", source, &["run"], |_, output, stderr| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"answered\n");
        assert!(stderr.starts_with(WARNING), "{stderr}");
        assert_eq!(stderr.lines().count(), 3, "{stderr}");
    });
}

#[test]
fn repeated_cycles_print_a_bounded_number_of_warnings() {
    let source = r#"
func main() {
    for _ in 0..<40 {
        let p = pair()
        let late = tasks.withTimeout(milliseconds: 20) { () -> Result<Int, Stop> in .ok(cross(p)) }
        precondition(late.err().isSome)
    }
    print("done")
}
"#;
    check("many_cycles", source, &["run"], |_, output, stderr| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(stderr.matches(WARNING).count(), 16, "{stderr}");
        assert!(stderr.ends_with("Further warnings of this kind are not printed.\n"));
    });
}
