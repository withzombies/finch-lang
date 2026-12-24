//! An edit under a lock reuses the storage of the collection. No task may be
//! able to tell. `expression_ownership.rs` checks that it does not copy.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

#[allow(dead_code)]
mod common;

fn check_both(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(30));
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{name} release={release}: {out:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name} release={release}"
        );
    }
}

#[test]
fn readers_keep_their_version_while_writers_edit() {
    let source = r#"import sync
import tasks
class Job { let name: String
    let id: Int }
class Shared {
    let jobs: Mutex<[Job]> = Mutex([])
    let names: Mutex<[String: [String]]> = Mutex([:])
}
func write(_ s: Shared, _ task: Int) {
    for i in 0..<150 {
        s.jobs.withLock { v in (v.appending(Job(name: f"{task}/{i}", id: v.count)), ()) }
        s.names.withLock { v in (v.inserting([f"{i}"], forKey: f"{task}/{i}"), ()) }
        if i % 3 == 0 { s.jobs.withLock { v in (v.appending(contentsOf: [Job(name: "x", id: v.count)]), ()) } }
    }
}
func watch(_ s: Shared) -> Int {
    var wrong = 0
    for _ in 0..<30 {
        let jobs = s.jobs.read()
        tasks.yieldNow()
        for (i, job) in jobs.enumerated() { if job.id != i || job.name.isEmpty { wrong += 1 } }
        for (key, value) in s.names.read() { if !key.hasSuffix(value[0]) { wrong += 1 } }
    }
    return wrong
}
func main() {
    let s = Shared()
    let wrong = Atomic(0)
    withScope { scope in
        for task in 0..<8 { scope.spawn { write(s, task) } }
        for _ in 0..<4 { scope.spawn { _ = wrong.add(watch(s)) } }
    }
    print(f"{wrong.read()} {s.jobs.read().count} {s.names.read().count}")
    let lines = Mutex((0..<100_000).stream().map { i in f"line {i}" }.toArray())
    for i in 0..<5_000 { lines.withLock { v in (v.appending(f"more {i}"), ()) } }
    print(f"{lines.read().count} {lines.read().last ?? ""}")
}
"#;
    check_both("mutex_readers", source, "0 1600 1200\n105000 more 4999\n");
}
