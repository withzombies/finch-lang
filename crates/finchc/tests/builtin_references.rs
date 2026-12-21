//! Saved built-ins have no user-defined body. Their adapters must follow
//! the same ownership and cleanup rules as ordinary direct calls.

#[allow(clippy::expect_used, clippy::panic)]
pub mod common;

use std::process::Command;
use std::time::Duration;

#[test]
fn saved_builtins_capture_once_and_use_the_correct_receiver() {
    let source = r#"
import io

class Calls { var total: Int }

func counted(_ calls: Calls, _ listener: Listener) -> Listener {
    calls.total += 1
    return listener
}

func reader(_ path: String) -> Result<() -> Result<String, IOError>, IOError> {
    let file = io.File.openReadOnly(path)?
    return .ok(file.readLine)
}

func main() -> Result<Void, IOError> {
    // Only the saved methods keep these files alive. Copies of one
    // method share a cursor, but another instance gets its own file.
    let next = reader("lines")?
    let alias = next
    let other = reader("lines")?
    precondition(next() == .ok("one"))
    precondition(alias() == .ok("two"))
    precondition(other() == .ok("one"))
    let file = io.File.open("out")?
    let write = file.writeAll
    let close = file.close
    write("🪶")?
    close()
    precondition(write("late").isErr)

    let calls = Calls(total: 0)
    return io.withListener("127.0.0.1:0") { first in
        let port = counted(calls, first).localPort
        precondition(calls.total == 1)
        // A deleted opening parenthesis in an interpolation used to
        // create an empty MIR function for this built-in.
        precondition("\(first.localPort)" == "() -> Int")
        return io.withListener("127.0.0.1:0") { second in
            let secondPort = second.localPort
            precondition(port() == first.localPort())
            precondition(secondPort() == second.localPort())
            precondition(port() != secondPort())
            precondition(calls.total == 1)
            print("passed")
            return .ok(())
        }
    }
}
"#;
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile("method_reference", source, release);
        std::fs::write(dir.path().join("lines"), "one\ntwo\n").expect("create input");
        let dest = dir.path().join("out");
        std::fs::write(&dest, "").expect("create output");
        let output = common::run_bounded(
            Command::new(binary).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "release={release}: {output:?}"
        );
        assert_eq!(output.stdout, b"passed\n");
        assert_eq!(std::fs::read(&dest).expect("read output"), "🪶".as_bytes());
    }
}

#[test]
fn saved_scoped_operations_run_cleanup_once_before_return() {
    let source = r#"
class Tracker { var calls: Int }
func main() {
    let log = Tracker(calls: 0)
    let plain: (() -> Int, () -> Void) -> Int = scoped(_:onExit:)
    let value = plain({ 7 }, { log.calls += 1 })
    precondition(log.calls == 1 && value == 7)
    let run: (() -> Int, (Int) -> Int, (Int) -> Void) -> Int = scoped(acquire:_:onExit:)
    let answer = run({ 21 }, { n in n * 2 }, { n in log.calls += n })
    precondition(log.calls == 22 && answer == 42)
    print(answer)
}
"#;
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("saved_scoped", source, release);
        let output = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "release={release}: {output:?}"
        );
        assert_eq!(output.stdout, b"42\n");
    }
}
