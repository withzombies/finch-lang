//! A server must outlast a burst that uses up every file descriptor, and get
//! every place and descriptor back from clients that misbehave.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"
import http
import io
import tasks
import time

func crowd(_ address: String) -> Int {
    var held: [io.Socket] = []
    while held.count < 200, let socket = io.Socket.connect(address).ok() { held = held.appending(socket) }
    // Leave the server unable to accept for a while, then let everyone go.
    tasks.sleep(time.Duration.milliseconds(100))
    for socket in held { socket.close() }
    return held.count
}

func healthy(_ url: String) -> Bool {
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
    for _ in 0..<100 {
        if let reply = client.get(url).ok() { return reply.status == 200 }
        tasks.sleep(time.Duration.milliseconds(50))
    }
    return false
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder().get("/health") { _ in http.Response.ok("ready") }.build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 100)?
    let address = f"127.0.0.1:{server.localPort()}"
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let connected = crowd(address)
    precondition(connected > 5 && connected < 200)
    precondition(healthy(f"http://{address}/health"))
    stop.cancel()
    serving?
    print("served")
    return .ok(())
}
"#;

#[test]
fn running_out_of_descriptors_only_delays_the_server() {
    let (_dir, binary) = common::build_finch_profile("http_server_limits", PROGRAM, true);
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -n 64 && exec \"$0\""])
        .arg(&binary);
    let run = common::run_bounded(&mut limited, Duration::from_secs(60));
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "served\n");
}

const STORM: &str = r#"
import fs
import http
import io
import tasks
import time

class Inside {
    let now: Atomic<Int> = Atomic(0)
    let most: Mutex<Int> = Mutex(0)
}

func openFiles() -> Int { fs.listDir("/dev/fd").unwrapOr([]).count }

func ask(_ address: String, _ text: String) -> Result<io.Socket, IOError> {
    let socket = io.Socket.connect(address)?
    socket.writeAll(text)?
    return .ok(socket)
}

func refusedUpload(_ address: String) -> Result<io.Socket, IOError> {
    let socket = ask(address, "POST /echo HTTP/1.1\r\nHost: b\r\nContent-Length: 1000000\r\n\r\n")?
    precondition((socket.readLine()?).hasPrefix("HTTP/1.1 413 "))
    return .ok(socket)
}

func finish(_ socket: io.Socket) -> Bool {
    for _ in 0..<100 {
        if socket.writeAll("x".repeating(10_000)).isErr { return false }
    }
    socket.close()
    return true
}

// One client of each kind. Some leave, and some stay until the server ends it.
func misbehave(_ address: String, _ kind: Int) -> Result<Void, IOError> {
    let get = "GET /big HTTP/1.1\r\nHost: b\r\n\r\n"
    let socket = match kind % 7 {
        case 0 => ask(address, "")?
        case 1 => ask(address, get)?
        case 2 => ask(address, "nonsense\r\n")?
        case 3 => ask(address, "POST /echo HTTP/1.1\r\nHost: b\r\nTransfer-Encoding: chunked\r\n\r\nfffff\r\nabc")?
        case 4 => ask(address, "POST /echo HTTP/1.1\r\nHost: b\r\nContent-Length: 9\r\nExpect: 100-continue\r\n\r\n")?
        case 5 => ask(address, "POST /echo HTTP/1.1\r\nHost: b\r\nContent-Length: 9999999\r\n\r\nabc")?
        case _ => ask(address, "GET /ec")?
    }
    if kind % 2 == 0 { tasks.sleep(time.Duration.milliseconds(900)) }
    socket.close()
    return .ok(())
}

func main() -> Result<Void, http.HttpError> {
    // More than the buffers of a connection hold.
    let big = "b".repeating(12_000_000).utf8.toArray()
    let inside = Inside()
    let router = http.Router.builder()
        .get("/big") { _ in http.Response.bytes(200, big, contentType: "text/plain") }
        .post("/echo") { route in http.Response.ok(f"{route.request.body.count}") }
        .get("/hold") { _ in
            let count = inside.now.add(1)
            _ = inside.most.update { most in if count > most { count } else { most } }
            // Wait for the others, then a moment for one too many.
            for _ in 0..<500 {
                if inside.most.read() >= 3 { break }
                tasks.sleep(time.Duration.milliseconds(10))
            }
            tasks.sleep(time.Duration.milliseconds(100))
            _ = inside.now.add(-1)
            return http.Response.ok("held")
        }
        .build()?
    let before = openFiles()
    precondition(before > 0)
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 3, maxBodyBytes: 1000, readTimeout: .some(time.Duration.milliseconds(400)),
        writeTimeout: .some(time.Duration.milliseconds(200)), dropWithin: time.Duration.milliseconds(300), maxDropping: 2)?
    let address = f"127.0.0.1:{server.localPort()}"
    let listening = openFiles()
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    withScope { scope in
        for kind in 0..<70 { scope.spawn { _ = misbehave(address, kind) } }
    }
    // Every place to serve is back, and no more than that.
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn {
                let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
                precondition(client.get(f"http://{address}/hold").andThen { r in r.text() } == .ok("held"))
            }
        }
    }
    print(f"served at once: {inside.most.read()}")
    // A client that has its answer uses one of the places to drop for a moment.
    for _ in 0..<100 {
        if openFiles() == listening { break }
        tasks.sleep(time.Duration.milliseconds(50))
    }
    // Both places to drop are back.
    let one = refusedUpload(address)
    let two = refusedUpload(address)
    precondition(one.isOk && two.isOk)
    print(f"dropped at once: {one.map { s in finish(s) }.unwrapOr(false)} {two.map { s in finish(s) }.unwrapOr(false)}")
    // The server closes its side a moment after the client.
    for _ in 0..<100 {
        if openFiles() == listening { break }
        tasks.sleep(time.Duration.milliseconds(50))
    }
    print(f"left open while serving: {openFiles() - listening}")
    // Stop while one client is refused and another does not read.
    let late = refusedUpload(address)
    let silent = ask(address, "GET /big HTTP/1.1\r\nHost: b\r\n\r\n")
    stop.cancel()
    serving?
    _ = late.map { s in s.close() }
    _ = silent.map { s in s.close() }
    print(f"left open at the end: {openFiles() - before}")
    return .ok(())
}
"#;

#[test]
fn every_place_and_descriptor_comes_back() {
    let (_dir, binary) = common::build_finch_profile("http_server_storm", STORM, true);
    let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "served at once: 3\ndropped at once: true true\nleft open while serving: 0\nleft open at the end: 0\n"
    );
}

const BAD_HEADER: &str = r#"
import http
import io

func main() -> Result<Void, IOError> {
    let router = http.Router.builder().get("/") { _ in
        http.Response.statusOnly(302).withHeader("Location", "/a\r\nSet-Cookie: secret=1")
    }.build().mapError { e in IOError.other(e.description()) }?
    return io.withListener("127.0.0.1:0") { listener in
        par let served = http.serveConcurrent(listener, maxRequests: 1, handler: router)
        let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
        print(f"{client.get(f"http://127.0.0.1:{listener.localPort()}/").map { r in r.status }!r}")
        _ = served
        return .ok(())
    }
}
"#;

/// The log names the header. The value can be a secret and can forge a line.
#[test]
fn a_header_that_is_not_valid_is_logged_without_its_value() {
    let (_dir, binary) = common::build_finch_profile("http_bad_header", BAD_HEADER, true);
    let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "ok(500)\n");
    assert_eq!(
        String::from_utf8_lossy(&run.stderr),
        "http: a reply was refused: http protocol error: invalid value for HTTP header Location\n"
    );
}
