//! A closure whose captures are all shareable can run in several tasks. Its
//! environment needs an atomic count even when another closure captures it.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"
trait Greeter { func size(_ n: Int) -> Int }
struct Named { let name: String }
impl Greeter for Named { func size(_ n: Int) -> Int { n + self.name.utf8.count } }

func hammer(_ expected: Int, _ rounds: Int, _ body: (Int) -> Int) {
    for _ in 0..<rounds { precondition(body(1) == expected) }
}

func main() {
    let name = "he".repeating(3)
    let inner = { (n: Int) -> Int in n + name.utf8.count }
    let middle = { (n: Int) -> Int in inner(n) }
    let outer = { (n: Int) -> Int in middle(n) + inner(n) }
    let greeter: any Greeter & Send = Named(name: name)
    let boxed = { (n: Int) -> Int in greeter.size(n) }
    let wrapped = { (n: Int) -> Int in boxed(n) }
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn { hammer(7, 50000) { n in middle(n) } }
            scope.spawn { hammer(14, 50000) { n in outer(n) } }
            scope.spawn { hammer(7, 50000) { n in wrapped(n) } }
        }
    }
    precondition(outer(1) == 14)
    print("shared")
}
"#;

#[test]
fn nested_closures_keep_one_environment_across_tasks() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("shared_closures", PROGRAM, release);
        // The count was racy, so one clean run proved little.
        for round in 0..5 {
            let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
            assert!(
                run.status.success(),
                "release={release}, round={round}, {run:?}"
            );
            assert_eq!(String::from_utf8_lossy(&run.stdout), "shared\n");
        }
    }
}
