//! A failure in a helper says how the test got there.

#![allow(clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;

const PROGRAM: &str = r#"import testing

struct Bird { let name: String }
trait Mailer { func send(_ n: Int) }
class FakeMailer { let limit: Int }
impl Mailer for FakeMailer { func send(_ n: Int) { #expect(n < self.limit) } }
struct Box<T> { let item: T }
impl<T> Box<T> { func check(_ n: Int) { positive(n) } }
actor Counter { var count: Int = 0 }
impl Counter {
    func add(_ n: Int) { positive(n); self.count += n }
}

func positive(_ n: Int) { #expect(n > 0) }
func deliver(_ mailer: any Mailer, _ n: Int) { mailer.send(n) }
func checkBird(_ bird: Bird) { #expect(bird.name == "Wren") }
func down(_ n: Int) -> Int {
    if n == 0 { positive(-1); return 0 }
    return down(n - 1) + 1
}
func give() -> Int { testing.fail("nothing to give") }
func has(_ n: Int?) -> Int { return #require(n) }

@Test func inTheTestItself() { #expect(1 == 2) }
@Test func inAHelper() { checkBird(Bird(name: "Robin")) }
@Test func throughATrait() { deliver(FakeMailer(limit: 3), 7) }
@Test func throughAnActor() { Counter().add(0) }
@Test func withAnError() -> Result<Void, String> { checkBird(Bird(name: "Robin")); #expect(1 == 2); return .ok(()) }
@Test(arguments: [0]) func withARow(_ n: Int) { positive(n) }
@Test func inAClosure() { _ = [0].map { n in Box(item: "a").check(n); return n } }
@Test func inAFunctionThatFails() { _ = give() }
@Test func inOneThatRequires() { _ = has(nil) }
@Test func inATask() { withScope { scope in scope.spawn { positive(0) } } }
@Test func acrossSeveralStacks() { #expect(down(400) == 400) }
@Test func withoutEnd() { _ = down(20000) }

trait Ends { var first: Int
    var last: Int }
struct Deck { let size: Int
    var first: Int { positive(self.size); return 1 }
    var last: Int { self.size } }
impl Ends for Deck {}
func open<E: Ends>(_ ends: E) -> Int { ends.first }
@Test func throughAPropertyOfATrait() { _ = open(Deck(size: 0)) }
"#;

const EXPECTED: &str = r#"
test inTheTestItself
  way_tests.finch:24: #expect(1 == 2)
    1 was 1
    expected 2

test inAHelper
  way_tests.finch:16: #expect(bird.name == "Wren")
    bird.name was "Robin"
    expected "Wren"
    called at way_tests.finch:25 in inAHelper

test throughATrait
  way_tests.finch:6: #expect(n < self.limit)
    n was 7
    expected < 3
    called at way_tests.finch:15 in deliver
    called at way_tests.finch:26 in throughATrait

test throughAnActor
  way_tests.finch:14: #expect(n > 0)
    n was 0
    expected > 0
    called at way_tests.finch:11 in Counter.add
    called at way_tests.finch:27 in throughAnActor

test withAnError
  way_tests.finch:16: #expect(bird.name == "Wren")
    bird.name was "Robin"
    expected "Wren"
    called at way_tests.finch:28 in withAnError
  way_tests.finch:28: #expect(1 == 2)
    1 was 1
    expected 2

test withARow[0] 0
  way_tests.finch:14: #expect(n > 0)
    n was 0
    expected > 0
    called at way_tests.finch:29 in withARow

test inAClosure
  way_tests.finch:14: #expect(n > 0)
    n was 0
    expected > 0
    called at way_tests.finch:8 in Box.check
    called at way_tests.finch:30 in inAClosure

test inAFunctionThatFails
  way_tests.finch:21: nothing to give
    called at way_tests.finch:31 in inAFunctionThatFails

test inOneThatRequires
  way_tests.finch:22: #require(n)
    found nil
    n was nil
    called at way_tests.finch:32 in inOneThatRequires

test inATask
  way_tests.finch:14: #expect(n > 0)
    n was 0
    expected > 0
    called at way_tests.finch:33 in inATask
    started at way_tests.finch:33 in inATask

test acrossSeveralStacks
  way_tests.finch:14: #expect(n > 0)
    n was -1
    expected > 0
    called at way_tests.finch:18 in down
    called at way_tests.finch:19 in down
    called at way_tests.finch:34 in acrossSeveralStacks

test withoutEnd
  way_tests.finch:14: #expect(n > 0)
    n was -1
    expected > 0
    called at way_tests.finch:18 in down
    called at way_tests.finch:19 in down
    and more calls

test throughAPropertyOfATrait
  way_tests.finch:14: #expect(n > 0)
    n was 0
    expected > 0
    called at way_tests.finch:40 in Deck.first
    called at way_tests.finch:43 in open
    called at way_tests.finch:44 in throughAPropertyOfATrait

"#;

#[test]
fn a_failure_shows_the_calls_that_led_to_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("way_tests.finch"), PROGRAM).unwrap();
    for profile in [None, Some("--release")] {
        let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .current_dir(dir.path())
            .args(["test", "way_tests.finch", "--runtime-lib"])
            .arg(common::runtime_lib())
            .args(profile)
            .output()
            .unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        let report = text
            .split_once("failures:\n")
            .map_or("", |(_, report)| report);
        let report = report.split("tests passed:").next().unwrap_or_default();
        assert_eq!(report, EXPECTED, "{profile:?}\n{text}");
        assert_eq!(output.status.code(), Some(1));
    }
}
