//! A trait method may run a closure on several tasks only if its
//! requirement says `& Send`.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

fn program(job: &str) -> String {
    format!(
        r#"
trait Runner {{ func run(_ job: {job}) -> Int }}
struct Parallel {{ let n: Int }}
impl Runner for Parallel {{
    func run(_ job: {job}) -> Int {{
        par let a = job()
        par let b = job()
        return a + b + self.n
    }}
}}
struct Serial {{ let n: Int }}
impl Runner for Serial {{
    func run(_ job: {job}) -> Int {{ job() * self.n }}
}}
func bounded<R: Runner>(_ runner: R, _ text: String) -> Int {{
    runner.run {{ text.utf8.count }}
}}
func erased(_ runner: any Runner, _ text: String) -> Int {{
    runner.run {{ text.utf8.count }}
}}
func main() {{
    let text = "ab".repeating(2)
    var total = 0
    for _ in 0..<2000 {{
        total += bounded(Parallel(n: 1), text) + erased(Parallel(n: 2), text)
        total += bounded(Serial(n: 3), text) + erased(Serial(n: 4), text)
    }}
    print(total)
}}
"#
    )
}

#[test]
fn a_marked_requirement_runs_the_closure_on_several_tasks() {
    for release in [false, true] {
        let (_dir, binary) =
            common::build_finch_profile("trait_closures", &program("(() -> Int) & Send"), release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
        assert!(run.status.success(), "release={release}, {run:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout), "94000\n");
    }
}

#[test]
fn an_unmarked_requirement_is_refused_at_the_crossing() {
    let dir = tempfile::tempdir().expect("directory");
    let path = dir.path().join("trait_closures.finch");
    std::fs::write(&path, program("() -> Int")).expect("source");
    let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .arg("check")
        .arg(&path)
        .output()
        .expect("finchc check");
    assert!(!output.status.success());
    let errors = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "E0421",
        "trait method `Runner.run` cannot share parameter `job` with another task",
        "trait_closures.finch:6:21",
        "declare it as `(() -> Int) & Send` in the trait and its implementations",
    ] {
        assert!(errors.contains(expected), "missing {expected:?}\n{errors}");
    }
}
