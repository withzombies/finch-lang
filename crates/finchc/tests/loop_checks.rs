//! What the check at the end of each round of a loop costs, and that a loop
//! still stops, lets others run and collects.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"
import tasks
import time

class Node { let id: Int
    var next: Node? = nil }

func mix(_ rounds: Int) -> Int {
    var h = 1
    var i = 0
    while i < rounds {
        h = (h &* 31 &+ 7) ^ i
        i += 1
    }
    return h
}

// Each full list of candidates asks the loop for a pass of the collector.
func rings(_ rounds: Int) -> Int {
    var total = 0
    for i in 0..<rounds {
        let a = Node(id: i)
        let b = Node(id: i + 1, next: .some(a))
        a.next = .some(b)
        total = total &+ b.id
    }
    return total
}

func endless(_ rounds: Atomic<Int>) -> Result<Int, Never> {
    var i = 0
    while i >= 0 {
        i = (i + 1) % 1000
        if i == 0 { _ = rounds.add(1) }
    }
    return .ok(i)
}

func main() {
    print(mix(1000))
    print(rings(100_000) > 0)
    let rounds = Atomic(0)
    let stopped = tasks.withTimeout(time.Duration.milliseconds(50)) { endless(rounds) }
    print(stopped.isErr && rounds.read() > 0)
}
"#;

#[test]
fn a_round_tests_one_word_and_still_reacts() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("loop_checks", PROGRAM, release);
        let dump = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-clif")
                .arg(dir.path().join("loop_checks.finch"))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(dump.status.success(), "{dump:?}");
        let clif = String::from_utf8(dump.stdout).expect("UTF-8 CLIF");
        for part in ["; rt_poll_word", "load.i32 notrap aligned", " cold:"] {
            assert!(clif.contains(part), "no {part} in {clif}");
        }
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(30));
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).expect("UTF-8 output");
        assert!(text.ends_with("true\ntrue\n"), "{text}");
    }
}
