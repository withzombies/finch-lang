//! Requests against a local server that keeps its connections open.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Instant;

use super::http_rt::{MAX_RESP_BODY_BYTES, rt_http_exchange};
use super::wire_sys::{WIRE_OK, WireWriter, alloc_u8_array_handle};
use crate::sched::worker::{current_task, rt_scoped_mask_set};
use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};

/// Serve `reply` to each request. The replies of one round wait for each other, so
/// all requests of a round are open at once. Returns the count of connections.
fn serve(together: usize, reply: Vec<u8>) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let (reply, round) = (Arc::new(reply), Arc::new(Barrier::new(together)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            let (stream, reply, round) = (stream.unwrap(), reply.clone(), round.clone());
            std::thread::spawn(move || answer(stream, &reply, &round));
        }
    });
    (address, accepted)
}

fn answer(mut stream: TcpStream, reply: &[u8], round: &Barrier) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    while let Some(Ok(line)) = lines.next() {
        if line.is_empty() {
            round.wait();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len());
            if stream.write_all(head.as_bytes()).is_err() || stream.write_all(reply).is_err() {
                return;
            }
        }
    }
}

fn get(url: &str) -> Vec<u8> {
    let mut request = WireWriter::with_capacity(64);
    request.push_u8(0); // any HTTP version
    request.push_u8(0); // no redirects
    request.push_i64_be(30_000);
    request.push_u32_be(0);
    request.push_len_prefixed_bytes(b"").unwrap();
    let handle = alloc_u8_array_handle;
    let inputs = [
        handle(b"GET"),
        handle(url.as_bytes()),
        handle(&request.into_vec()),
    ];
    // SAFETY: The inputs are live Finch buffers, and this function owns all four handles.
    // KANI: proof_batt_sys_http_wire_and_headers
    unsafe {
        let reply = rt_http_exchange(inputs[0], inputs[1], inputs[2]);
        let bytes = crate::batteries_sys::wire_sys::read_bytes_handle(reply);
        for owned in inputs.into_iter().chain([reply]) {
            crate::arc::header::rt_rc_dec(owned);
        }
        bytes
    }
}

fn runtime(workers: usize) -> Runtime {
    Runtime::with_config(RuntimeConfig {
        worker_permits: workers,
        ..RuntimeConfig::default()
    })
    .unwrap()
}

/// Every round starts new tasks, which run on any thread. They must find the
/// connections of the round before.
#[test]
fn rounds_of_overlapping_requests_reuse_their_connections() {
    // The idle sessions of both hosts fit under a limit of 256 descriptors.
    const TASKS: usize = 12;
    let hosts = [serve(TASKS, b"ok".to_vec()), serve(TASKS, b"ok".to_vec())];
    for workers in [1, 4] {
        let runtime = runtime(workers);
        for round in 0..10 {
            let url = format!("http://{}/", hosts[round % 2].0);
            let tasks: Vec<_> = (0..TASKS)
                .map(|_| {
                    let url = url.clone();
                    let request = move || assert_eq!(get(&url)[0], WIRE_OK);
                    runtime.spawn(request).unwrap()
                })
                .collect();
            for task in tasks {
                assert_eq!(task.join_blocking(), TaskTerminal::Completed);
            }
        }
        for (_, accepted) in &hosts {
            assert_eq!(accepted.load(Ordering::SeqCst), TASKS, "{workers} workers");
        }
        runtime.shutdown();
    }
}

/// Cleanup code masks cancellation. Neither a cancelled task nor a deadline that
/// has passed stops a request there.
#[test]
fn a_request_in_cleanup_code_completes() {
    let runtime = runtime(1);
    let (address, _) = serve(1, b"cleaned".to_vec());
    let url = format!("http://{address}/");
    let (ready, started) = std::sync::mpsc::channel();
    let task = runtime
        .spawn(move || {
            // SAFETY: Null selects the current task.
            // KANI: proof_worker_c_abi_entry_and_poll_guards
            unsafe { rt_scoped_mask_set(std::ptr::null_mut(), 1) };
            ready.send(()).unwrap();
            while !current_task().unwrap().park.is_cancel_sticky() {
                crate::sched::worker::yield_current_task();
            }
            let passed =
                crate::scope::deadline::enter(Instant::now(), 0, crate::sync::bridge::ScopeId(1));
            let reply = get(&url);
            assert_eq!(reply[0], WIRE_OK, "{}", String::from_utf8_lossy(&reply));
            assert!(reply.ends_with(b"cleaned"));
            // SAFETY: As above.
            // KANI: proof_worker_c_abi_entry_and_poll_guards
            unsafe { rt_scoped_mask_set(std::ptr::null_mut(), 0) };
            assert_ne!(get(&url)[0], WIRE_OK, "the mask has ended");
            drop(passed);
        })
        .unwrap();
    started.recv().unwrap();
    runtime.cancel(&task, 0);
    // The body reports its failures as a panic.
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

#[test]
fn the_largest_reply_arrives_whole() {
    let runtime = runtime(1);
    let (address, _) = serve(1, vec![7; MAX_RESP_BODY_BYTES]);
    let url = format!("http://{address}/");
    let task = runtime
        .spawn(move || {
            let reply = get(&url);
            assert_eq!(reply[0], WIRE_OK);
            assert!(reply.len() > MAX_RESP_BODY_BYTES);
            assert!(
                reply[reply.len() - MAX_RESP_BODY_BYTES..]
                    .iter()
                    .all(|b| *b == 7)
            );
        })
        .unwrap();
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

/// A process that may open 256 files, the default of macOS, sends 200 requests at
/// once. Those that do not fit wait. The server is in the parent process.
#[test]
fn requests_wait_for_descriptors() {
    const URL: &str = "FINCH_TEST_FEW_DESCRIPTORS";
    let Ok(url) = std::env::var(URL) else {
        let (address, _) = serve(1, b"ok".to_vec());
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "ulimit -n 256; exec \"$0\" --exact \"$1\""])
            .arg(std::env::current_exe().unwrap())
            .arg("batteries_sys::http_tests::requests_wait_for_descriptors")
            .env(URL, format!("http://{address}/"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && text.contains("1 passed"),
            "{text}"
        );
        return;
    };
    let runtime = runtime(4);
    let requests: Vec<_> = (0..200)
        .map(|_| {
            let url = url.clone();
            let request = move || {
                let reply = get(&url);
                assert_eq!(reply[0], WIRE_OK, "{}", String::from_utf8_lossy(&reply));
            };
            runtime.spawn(request).unwrap()
        })
        .collect();
    for task in requests {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    runtime.shutdown();
}
