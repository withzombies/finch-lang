//! A tail call can reuse a frame. A single forwarded child must still be
//! admitted and joined, and siblings with observable work stay distinct.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const REPLAY: &str = r#"
import tasks

struct Snapshot {
    let left: Int
    let right: Int
    let count: Int
    let sum: Int
}

func flip(_ n: Int, _ a: Int, _ b: Int) -> Int {
    if n == 0 { return a }
    return flip(n - 1, b, a)
}

func chain(_ n: Int, _ a: Int, _ b: Int, _ count: Int, _ sum: Int) -> Snapshot {
    guard n > 0 else {
        return Snapshot(left: a, right: b, count: count, sum: sum)
    }
    let total = sum + n
    par let child = chain(n - 1, b, a, count + 1, total)
    return child
}

// Infinite until the caller's timeout signals the running child.
func spin(_ flag: Bool) -> Int {
    par let value = spin(!flag)
    return value
}

func leafCount(_ n: Int) -> Int {
    if n == 0 { return 1 }
    par let left = leafCount(n - 1)
    par let right = leafCount(n - 1)
    return left + right
}

let entries = Atomic(0)
let exits = Atomic(0)

func observable(_ n: Int) -> Int {
    _ = entries.add(1)
    if n == 0 { return 0 }
    par let value = observable(n - 1)
    return value
}

func cleanup(_ n: Int) -> Int {
    if n == 0 { return 1 }
    return scoped {
        par let value = cleanup(n - 1)
        return value
    } onExit: { _ = exits.add(1) }
}

func main() {
    precondition(flip(100_001, 3, 7) == 7)
    let n = 100_001
    let snapshot = chain(n, 3, 7, 0, 0)
    precondition(snapshot.left == 7 && snapshot.right == 3)
    precondition(snapshot.count == n && snapshot.sum == n * (n + 1) / 2)
    let pool = tasks.Pool(limit: 1)
    let timed = tasks.withTimeout(milliseconds: 10) { () -> Result<Int, String> in
        return .ok(tasks.withPool(pool) { spin(true) })
    }
    precondition(timed == .err(.expired))
    let reused = tasks.withPool(pool) { leafCount(7) }
    precondition(reused == 128)
    precondition(cleanup(20) == 1 && exits.read() == 20)
    precondition(observable(20) == 0 && entries.read() == 21)
    print("ok")
}
"#;

fn body<'a>(mir: &'a str, name: &str, child: bool) -> &'a str {
    let start = format!("{name}$d");
    mir.split("\n  fn ")
        .find(|section| {
            let symbol = section.split('(').next().unwrap_or_default();
            symbol.starts_with(&start)
                && if child {
                    symbol.contains("$par_body_")
                } else {
                    symbol.matches('$').count() == 1
                }
        })
        .expect("missing function in MIR")
}

#[test]
fn one_child_iterates_with_a_cancellation_edge_and_releases_its_slot() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("tail_calls", REPLAY, release);
        let dump = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-mir")
                .arg(dir.path().join("tail_calls.finch"))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(dump.status.success(), "{dump:?}");
        let mir = String::from_utf8(dump.stdout).expect("UTF-8 MIR");
        // Check the shape before asking a potentially regressed compiler
        // to run the deep chain or the unbounded spin.
        for name in ["flip", "chain", "spin"] {
            let parallel = name != "flip";
            let parent = body(&mir, name, false);
            assert_eq!(
                parent.matches("runtime::rt_scope_spawn(").count(),
                usize::from(parallel)
            );
            assert_eq!(
                parent.matches("runtime::rt_task_join(").count(),
                usize::from(parallel)
            );
            let step = body(&mir, name, parallel);
            assert!(step.contains("runtime::rt_poll_check("), "{step}");
            assert!(step.contains("propagateCancel"), "{step}");
            assert!(!step.contains(&format!("call {name}$")), "{step}");
        }
        assert_eq!(
            body(&mir, "leafCount", false)
                .matches("runtime::rt_scope_spawn(")
                .count(),
            2
        );
        assert!(body(&mir, "observable", true).contains("call observable$"));
        assert!(body(&mir, "cleanup", true).contains("call cleanup$"));
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(15));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"ok\n");
    }
}
