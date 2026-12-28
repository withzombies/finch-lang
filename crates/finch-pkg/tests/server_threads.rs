//! A server must use every thread for the clients it serves at the same time.
//! The handler asks a small Rust crate which thread it runs on.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tempfile::TempDir;

const CONNECTIONS: usize = 50;

/// Tasks of a server that wait for clients, `httpAcceptors` in `http/server.finch`.
const ACCEPTORS: usize = 16;

const SERVER: &str = r#"
import http
import io
import place
import tasks
import time

class Here {
    let clients: Atomic<Int> = Atomic(0)
}

impl http.HttpHandler for Here {
    // Answer when all clients are here.
    func handle(_ request: http.Request) -> http.Response {
        if request.url.hasSuffix("/short") { return http.Response.ok("short") }
        _ = self.clients.add(1)
        while self.clients.read() < 50 { tasks.sleep(time.Duration.milliseconds(20)) }
        return http.Response.ok(place.thread())
    }
}

"#;

const COUNTED: &str = r#"
func main() -> Result<Void, http.HttpError> {
    let listener = io.Listener.bind("127.0.0.1:0").mapError { e in http.HttpError.transport(e.description()) }?
    print(listener.localPort())
    print(http.serveConcurrent(listener, maxRequests: 50, handler: Here())?)
    return .ok(())
}
"#;

// Many more places than clients. A task that waits for a client must not count
// like one that serves a client.
const ENDLESS: &str = r#"
func main() -> Result<Void, http.HttpError> {
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 1024)?
    let (here, stop) = (Here(), tasks.Cancellation())
    print(server.localPort())
    par let serving = server.serve(here, until: stop)
    while here.clients.read() < 50 { tasks.sleep(time.Duration.milliseconds(20)) }
    stop.cancel()
    serving?
    print(here.clients.read())
    return .ok(())
}
"#;

fn project(main: &str) -> TempDir {
    let temp = TempDir::new().unwrap();
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "place/Cargo.toml",
        "[package]\nname = \"place\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write(
        "place/src/lib.rs",
        "pub fn thread() -> String { format!(\"{:?}\", std::thread::current().id()) }\n",
    );
    write(
        "finch.toml",
        "[package]\nname = \"server\"\nversion = \"0.1.0\"\n\n[rust.place]\npath = \"place\"\nexports = [\"thread\"]\n",
    );
    write("src/main.finch", &format!("{SERVER}{main}"));
    temp
}

/// Ends the server when the test fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn clients_that_arrive_one_by_one_are_spread_over_all_threads() {
    spread(COUNTED, 0);
}

#[test]
fn clients_of_a_server_with_free_places_are_spread_over_all_threads() {
    spread(ENDLESS, 0);
}

#[test]
fn clients_that_come_beside_short_requests_are_spread_over_all_threads() {
    spread(ENDLESS, 8);
}

/// Sends one short request after the other until the flag is set.
fn short_requests(port: &str, end: &AtomicBool) {
    while !end.load(Ordering::Relaxed) {
        let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        client
            .write_all(b"GET /short HTTP/1.1\r\nHost: test\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("short"), "{reply}");
    }
}

fn spread(main: &str, beside: usize) {
    let project = project(main);
    let finch = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finch"));
        command.current_dir(project.path());
        command.env("CARGO_NET_OFFLINE", "true");
        command
    };
    let built = finch().arg("build").output().unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let mut server = Command::new(project.path().join("target/debug/server"));
    let mut server = Running(server.stdout(Stdio::piped()).spawn().unwrap());
    let mut printed = BufReader::new(server.0.stdout.take().unwrap());
    let mut port = String::new();
    printed.read_line(&mut port).unwrap();

    let end = Arc::new(AtomicBool::new(false));
    let others: Vec<_> = (0..beside)
        .map(|_| {
            let (port, end) = (port.trim().to_owned(), Arc::clone(&end));
            std::thread::spawn(move || short_requests(&port, &end))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let last = CONNECTIONS - 1;
    let mut connections: Vec<_> = (0..CONNECTIONS)
        .map(|n| {
            if n == last {
                // The server stops after the last client.
                end.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(100));
            }
            let mut client = TcpStream::connect(format!("127.0.0.1:{}", port.trim())).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(3));
            client
        })
        .collect();
    for other in others {
        other.join().unwrap();
    }
    let mut threads = BTreeMap::<String, usize>::new();
    for client in &mut connections {
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        let (_, thread) = reply.split_once("\r\n\r\n").unwrap();
        *threads.entry(thread.to_owned()).or_default() += 1;
    }
    drop(connections);
    let mut end = String::new();
    printed.read_line(&mut end).unwrap();
    assert_eq!(end.trim(), "50");

    println!("{threads:?}");
    let workers = std::thread::available_parallelism().unwrap().get();
    let limit = if beside == 0 {
        // One loop that accepts all clients is still running when it has started a
        // task, so a free thread takes the client. On an idle host that happens
        // each time, and the thread of the loop gets next to none.
        let takers = if main == COUNTED {
            (workers - 1).max(1)
        } else {
            workers
        };
        assert!(
            threads.len() >= takers.min(CONNECTIONS / 2),
            "a thread has no clients"
        );
        CONNECTIONS / takers + 3
    } else {
        // The short requests keep the waiting tasks busy, and those count when a
        // thread is chosen. A thread with several of them may have no client here.
        (CONNECTIONS + ACCEPTORS).div_ceil(workers) + 3
    };
    let most = threads.values().max().copied().unwrap();
    assert!(
        most <= limit,
        "one of {workers} threads has {most} clients, more than {limit}"
    );
}
