//! A program raises its own soft limit for open files when it starts, and its
//! children get the old limit back. Each limit is set only for the test's program.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

const FILES: &str = r#"
import io
import process

func open(_ count: Int) -> Int {
    var held: [io.File] = []
    while held.count < count, let file = io.File.openReadOnly("/dev/null").ok() { held = held.appending(file) }
    let opened = held.count
    for file in held { file.close() }
    return opened
}

func main() -> Result<Void, process.ProcessError> {
    let opened = open(1000)
    print(if opened == 1000 { "opened 1000" } else { "refused" })
    let limits = "ulimit -Sn; ulimit -Hn"
    print((process.shellChecked(limits)?).stdoutText()?)

    // Every stage of a pipeline, also with input and another directory.
    let stage = process.Command.shell("cat; ulimit -Sn").cwd("/")
    let both = process.pipeline([stage.stdinText("first "), stage])?
    print(both.stdoutText()?)

    let spoken = process.withChild(process.Command.shell("read line; ulimit -Sn")) { child in
        child.writeStdinLine("go")?
        return child.readStdoutLine()
    }?
    print(spoken.unwrapOr("nothing"))

    let streamed = process.stream(process.Command.shell("test $(ulimit -Sn) = $1").args(["finch", "256"])) { _ in
        .ok(())
    }?
    print(f"streamed {streamed.success()}")
    // A program that can't start still says so.
    print(f"missing {process.run("/finch/no-such-program", args: []).isErr}")
    return .ok(())
}
"#;

fn run(binary: &Path, limit: &str) -> String {
    let mut limited = Command::new("sh");
    limited
        .args(["-c", &format!("{limit} && exec \"$0\"")])
        .arg(binary);
    let run = common::run_bounded(&mut limited, Duration::from_secs(60));
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stderr), "");
    String::from_utf8_lossy(&run.stdout).into_owned()
}

fn hard_limit() -> String {
    let mut shell = Command::new("sh");
    shell.args(["-c", "ulimit -Hn"]);
    let run = common::run_bounded(&mut shell, Duration::from_secs(10));
    String::from_utf8_lossy(&run.stdout).trim().to_owned()
}

#[test]
fn a_program_raises_its_soft_limit_and_children_get_the_old_one() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("open_file_limit", FILES, release);
        let rest = "first 256\n256\n\n256\nstreamed true\nmissing true\n";
        let hard = hard_limit();
        let raised = format!("opened 1000\n256\n{hard}\n\n{rest}");
        assert_eq!(run(&binary, "ulimit -Sn 256"), raised);
        // This sets the hard limit too, so the program has to live with it.
        let kept = format!("refused\n256\n256\n\n{rest}");
        assert_eq!(run(&binary, "ulimit -n 256"), kept);
    }
}

/// Without a bound of their own, so many requests would need more than the first
/// 1024 descriptors, which is all that the libcurl of macOS can use.
const REQUESTS: &str = r#"
import http
import tasks
import time

class Inside {
    let now: Atomic<Int> = Atomic(0)
    let most: Mutex<Int> = Mutex(0)
}

func main() -> Result<Void, http.HttpError> {
    let inside = Inside()
    let router = http.Router.builder().get("/") { _ in
        let count = inside.now.add(1)
        _ = inside.most.update { most in if count > most { count } else { most } }
        // Wait until more are here than a limit of 256 files allows.
        for _ in 0..<1000 {
            if inside.most.read() > 32 { break }
            tasks.sleep(time.Duration.milliseconds(10))
        }
        _ = inside.now.add(-1)
        return http.Response.ok("here")
    }.build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 900)?
    let url = f"http://127.0.0.1:{server.localPort()}/"
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let good: Atomic<Int> = Atomic(0)
    withScope { scope in
        for _ in 0..<800 {
            scope.spawn {
                if case let .ok(reply) = http.get(url), reply.status == 200 { _ = good.add(1) }
            }
        }
    }
    stop.cancel()
    serving?
    print(f"{good.add(0)} replies, more than 32 at once: {inside.most.read() > 32}")
    return .ok(())
}
"#;

#[test]
fn a_low_soft_limit_no_longer_holds_back_http_requests() {
    let (_dir, binary) = common::build_finch_profile("open_file_requests", REQUESTS, true);
    let out = run(&binary, "ulimit -Sn 256");
    assert_eq!(out, "800 replies, more than 32 at once: true\n");
}

const NO_DESCRIPTORS: &str = r#"
import io
import tasks
import time

func main() -> Result<Void, IOError> {
    let listener = Listener.bind("127.0.0.1:0")?
    let address = f"127.0.0.1:{listener.localPort()}"
    var clients: [Socket] = []
    for _ in 0..<4 { clients = clients.appending(Socket.connect(address)?) }
    var held: [UdpSocket] = []
    while case let .ok(s) = io.UdpSocket.bind("127.0.0.1:0") { held = held.appending(s) }
    par let freed = later(held)
    // Every loop that accepts starts without a free descriptor.
    let first = listener.accept().isOk
    var served = 0
    let ended: Result<Void, tasks.TimeoutError<Never>> = tasks.withTimeout(time.Duration.seconds(20)) {
        for client in listener.connections() {
            client.close()
            served += 1
            if served == 3 { listener.close() }
        }
        return .ok(())
    }
    freed
    print(f"accept {first}, then {served}, ended {ended.isOk}")
    return .ok(())
}

func later(_ held: [UdpSocket]) {
    tasks.sleep(time.Duration.milliseconds(100))
    for s in held { s.close() }
}
"#;

#[test]
fn a_moment_without_descriptors_delays_clients_and_ends_no_listener() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("no_descriptors", NO_DESCRIPTORS, release);
        let out = run(&binary, "ulimit -n 64");
        assert_eq!(out, "accept true, then 3, ended true\n");
    }
}
