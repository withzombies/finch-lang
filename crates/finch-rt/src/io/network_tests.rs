//! Local-only network and scheduler integration. Fake native calls retain
//! their worker slots until the test explicitly releases them.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::deadline::Deadline;
use super::resolver::ResolveError;
use super::resolver::shared::SharedLookups;
use super::socket::udp::{BufferSide, USUAL_RECEIVE_BUFFER};
use super::{File, IoError, Listener, Socket, UdpSocket, blocking_call, dial};
use crate::sched::blocking_pool::{BlockingError, BlockingPool};
use crate::sched::park::ParkState;
use crate::sched::worker::{current_task, interrupted_at_poll};
use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, sleep_current_task};
use socket2::{Domain, Type};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

fn one_worker() -> Runtime {
    Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        blocking_pool_threads: 1,
        ..RuntimeConfig::default()
    })
    .unwrap()
}

fn wait(condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn saturated_resolver_leaves_files_and_timers_live_and_discards_late_results() {
    let runtime = one_worker();
    let lookups = Arc::new(SharedLookups::new(2, 1));
    let pool = &lookups.any;
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    struct Probe(Arc<AtomicUsize>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let (tx, rx) = mpsc::channel();
    let launch = |host: &'static str, millis| {
        let release = release.clone();
        let lookups = lookups.clone();
        let probe = Arc::new(Probe(drops.clone()));
        let calls = calls.clone();
        let tx = tx.clone();
        runtime
            .spawn(move || {
                let answer = lookups.resolve(host, Deadline::new(millis).unwrap(), move |name| {
                    let _probe = probe;
                    assert_eq!(name, host);
                    calls.fetch_add(1, Ordering::SeqCst);
                    let (lock, cv) = &*release;
                    let (guard, _) = cv
                        .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(5), |open| {
                            !*open
                        })
                        .unwrap();
                    assert!(*guard);
                    Ok(vec![(Ipv4Addr::LOCALHOST, 0).into()])
                });
                tx.send(answer).unwrap();
            })
            .unwrap()
    };
    let running = launch("one.test.", 4_000);
    wait(|| pool.active_jobs() == 1);
    let timeout = launch("two.test.", 100);
    wait(|| pool.active_jobs() == 2);
    let queued = launch("three.test.", 4_000);
    wait(|| pool.queued_jobs() == 1);
    let saturated = launch("four.test.", 30);
    let other = runtime
        .spawn(|| {
            assert!(sleep_current_task(Duration::from_millis(2)));
            let file = File::open(
                concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
                libc::O_RDONLY,
                0,
            )
            .unwrap();
            let mut byte = [0; 1];
            assert_eq!(file.read(&mut byte).unwrap(), 1);
            file.close();
            let (a, b) = Socket::pair().unwrap();
            a.write_all(b"x").unwrap();
            assert_eq!(b.read_byte().unwrap(), b'x');
        })
        .unwrap();
    assert_eq!(other.join_blocking(), TaskTerminal::Completed);
    assert_eq!(saturated.join_blocking(), TaskTerminal::Completed);
    assert_eq!(timeout.join_blocking(), TaskTerminal::Completed);
    for _ in 0..2 {
        assert_eq!(rx.recv().unwrap(), Err(ResolveError::TimedOut));
    }
    runtime.cancel(&queued, 77);
    runtime.cancel(&running, 78);
    for task in [queued, running] {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    for _ in 0..2 {
        assert_eq!(rx.recv().unwrap(), Err(ResolveError::Cancelled));
    }
    assert_eq!(pool.active_jobs(), 2);
    assert_eq!(pool.queued_jobs(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    wait(|| drops.load(Ordering::SeqCst) == 4);
    pool.shutdown();
    assert_eq!(pool.completed_jobs(), 2);
    assert_eq!(pool.skipped_cancelled_jobs(), 2);
    assert_eq!(pool.active_jobs(), 0);
    assert!(rx.try_recv().is_err());
    // A later timer on this worker must not be woken by an old generation.
    let timer = runtime
        .spawn(|| {
            let start = Instant::now();
            assert!(sleep_current_task(Duration::from_millis(4)));
            assert!(start.elapsed() >= Duration::from_millis(3));
        })
        .unwrap();
    assert_eq!(timer.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

#[test]
fn an_error_of_the_name_service_keeps_its_stage_in_the_text() {
    let text = IoError::Lookup(ResolveError::NotFound).to_string();
    assert_eq!(
        text,
        "the lookup of the host name failed: there is no such name"
    );
}

#[test]
fn callers_share_a_lookup_and_slow_names_leave_a_thread_for_a_prompt_one() {
    let runtime = one_worker();
    let lookups = Arc::new(SharedLookups::new(2, 1));
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let launch = |host: &'static str, millis: i64| {
        let (lookups, calls, release) = (lookups.clone(), calls.clone(), release.clone());
        let (tx, rx) = mpsc::channel();
        let task = runtime
            .spawn(move || {
                let limit = Deadline::new(millis).unwrap();
                let found = lookups.resolve(host, limit, move |name| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if name.starts_with("slow") {
                        let (lock, cv) = &*release;
                        let limit = Duration::from_secs(5);
                        let open = cv.wait_timeout_while(lock.lock().unwrap(), limit, |o| !*o);
                        assert!(*open.unwrap().0);
                    }
                    Ok(vec![(Ipv4Addr::LOCALHOST, 0).into()])
                });
                tx.send(found.map(|all| all.len())).unwrap();
            })
            .unwrap();
        (task, rx)
    };
    assert_eq!(launch("prompt.test", 4_000).1.recv().unwrap(), Ok(1));
    // Four callers of one slow name take one thread, also after they left.
    for _ in 0..4 {
        let (_, late) = launch("slow1.test", 20);
        assert_eq!(late.recv().unwrap(), Err(ResolveError::TimedOut));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(lookups.any.active_jobs(), 1);
    let joined = [launch("slow1.test", 4_000), launch("slow1.test", 4_000)];
    let other = launch("slow2.test", 4_000);
    wait(|| lookups.any.active_jobs() == 2 && lookups.callers("slow1.test") == 2);
    // Every ordinary thread is stuck now. A name that was prompt still answers.
    assert_eq!(launch("prompt.test", 4_000).1.recv().unwrap(), Ok(1));
    let queued = [launch("new.test", 4_000), launch("new.test", 4_000)];
    // Without a second caller the lookup would end with the first.
    wait(|| lookups.any.queued_jobs() == 1 && lookups.callers("new.test") == 2);
    runtime.cancel(&queued[0].0, 5);
    assert_eq!(queued[0].1.recv().unwrap(), Err(ResolveError::Cancelled));
    assert_eq!(lookups.any.queued_jobs(), 1);
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    for (_, found) in joined.iter().chain([&other, &queued[1]]) {
        assert_eq!(found.recv().unwrap(), Ok(1));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    // A refused job reaches its caller, too.
    lookups.any.shutdown();
    let refused = launch("late.test", 4_000).1.recv().unwrap();
    assert_eq!(refused, Err(ResolveError::ResolverFailure(libc::EIO)));
    runtime.shutdown();
}

#[test]
fn numeric_host_syntax_rejects_nul_legacy_spellings_and_bad_zones() {
    use super::address::{Host, classify_host, split_endpoint};
    for s in [
        "",
        "1.2",
        "010.0.0.1",
        "0x7f000001",
        "0x7f.0.0.1",
        "host\0.test",
        "fe80::1%0",
        "fe80::1%",
        "127.0.0.1%en0",
        "::1%a/b",
        "::1%4294967296",
    ] {
        assert!(classify_host(s).is_none(), "{s:?}");
    }
    for s in [
        "[bad::ip]:443",
        "::1:443",
        "localhost:0",
        "localhost:65536",
        "[127.0.0.1]:123",
    ] {
        assert!(split_endpoint(s, false).is_none(), "{s}");
    }
    assert_eq!(
        split_endpoint("127.0.0.1:8080", true).map(|(_, port)| port),
        Some(8080)
    );
    assert!(split_endpoint("127.0.0.1", true).is_none());
    assert_eq!(
        classify_host("xn--caf-dma.test."),
        Some(Host::Name("xn--caf-dma.test."))
    );
    assert_eq!(
        dial::bind_target("[fe80::1%1]:0").unwrap().to_string(),
        "[fe80::1%1]:0"
    );
}

#[test]
fn dual_stack_peer_roundtrip_and_prompt_fallback() {
    let rt = one_worker();
    let test = rt
        .spawn(|| {
            for bind in ["127.0.0.1:0", "[::1]:0"] {
                let local = dial::bind_target(bind).unwrap();
                let listener = Listener::bind(local).unwrap();
                let target = SocketAddr::new(local.ip(), listener.local_port());
                let socket = Socket::connect(target).unwrap();
                let peer = listener.accept().unwrap();
                assert_eq!(socket.peer_addr().unwrap(), target);
                assert!(peer.peer_addr().unwrap().ip().is_loopback());
                socket.write_all(&[254]).unwrap();
                assert_eq!(peer.read_byte(), Ok(254));
                socket.close();
                peer.close();
                listener.close();
                assert_eq!(socket.native_close_count(), 1);
                assert_eq!(listener.native_close_count(), 1);
            }
            let live = Listener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            // Hold a port without listening, so that it refuses connections.
            // A closed port could go to another process before the dial.
            let held = socket2::Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
            let any = SocketAddr::from((Ipv6Addr::LOCALHOST, 0));
            held.bind(&any.into()).unwrap();
            let bad = held.local_addr().unwrap().as_socket().unwrap();
            let good = SocketAddr::from((Ipv4Addr::LOCALHOST, live.local_port()));
            let stream = dial::tcp(&[bad, good], Deadline::new(1500).unwrap()).unwrap();
            assert_eq!(stream.peer_addr().unwrap(), good);
            drop(stream);
            live.accept().unwrap().close();
            live.close();
        })
        .unwrap();
    assert_eq!(test.join_blocking(), TaskTerminal::Completed);
    rt.shutdown();
}

#[test]
fn cancelled_capacity_grant_wakes_the_next_waiter_without_polling() {
    let runtime = one_worker();
    let pool = Arc::new(BlockingPool::new(1, 1));
    let (release, held) = mpsc::channel();
    let executing = pool
        .submit(move || {
            held.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .unwrap();
    wait(|| pool.active_jobs() == 1);
    let ticket = pool.admission();
    assert!(ticket.ready());
    let queued = ticket.submit(|| 42u8).unwrap();
    let (answers, received) = mpsc::channel();
    let launch = |id: u8| {
        let pool = pool.clone();
        let answers = answers.clone();
        runtime
            .spawn(move || {
                let limit = Deadline::new(3000).unwrap();
                let result = blocking_call::run(&pool, Some(limit), || move || id);
                answers.send((id, result)).unwrap();
            })
            .unwrap()
    };
    let first = launch(1);
    wait(|| pool.waiting_submitters() == 1);
    let second = launch(2);
    wait(|| pool.waiting_submitters() == 2);
    // Both lookups are parked. Hold the only task runner while the
    // vacancy wakes the first waiter, then cancel it before resumption.
    let (running, entered) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let runner = runtime
        .spawn(move || {
            running.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(3)).unwrap();
        })
        .unwrap();
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    pool.cancel_queued(&queued);
    assert_eq!(queued.wait_blocking(), None);
    assert_eq!(pool.queued_jobs(), 0);
    assert!(matches!(
        pool.submit(|| 0),
        Err(crate::sched::blocking_pool::BlockingError::QueueFull)
    ));
    runtime.cancel(&first, 87);
    resume.send(()).unwrap();
    assert_eq!(runner.join_blocking(), TaskTerminal::Completed);
    assert_eq!(first.join_blocking(), TaskTerminal::Completed);
    assert_eq!(received.recv().unwrap(), (1, Err(BlockingError::Cancelled)));
    wait(|| pool.queued_jobs() == 1 && pool.waiting_submitters() == 0);
    release.send(()).unwrap();
    assert_eq!(executing.wait_blocking(), Some(()));
    assert_eq!(second.join_blocking(), TaskTerminal::Completed);
    assert_eq!(received.recv().unwrap(), (2, Ok(2)));
    pool.shutdown();
    assert_eq!(pool.skipped_cancelled_jobs(), 1);
    assert_eq!(pool.completed_jobs(), 2);
    runtime.shutdown();
}

#[test]
fn shutdown_releases_all_pending_admissions() {
    let runtime = one_worker();
    let pool = Arc::new(BlockingPool::new(1, 1));
    let (resume, paused) = mpsc::channel();
    let running = pool
        .submit(move || paused.recv_timeout(Duration::from_secs(5)).unwrap())
        .unwrap();
    wait(|| pool.active_jobs() == 1);
    let queued = pool.submit(|| 23).unwrap();
    let pending: Vec<_> = (0..3)
        .map(|_| {
            let pool = pool.clone();
            runtime
                .spawn(move || {
                    let limit = Deadline::new(3000).unwrap();
                    let result = blocking_call::run(&pool, Some(limit), || || 0);
                    assert_eq!(result, Err(BlockingError::ShutDown));
                })
                .unwrap()
        })
        .collect();
    wait(|| pool.waiting_submitters() == 3);
    let closing = pool.clone();
    let shutdown = std::thread::spawn(move || closing.shutdown());
    for task in pending {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    assert_eq!(pool.waiting_submitters(), 0);
    resume.send(()).unwrap();
    shutdown.join().unwrap();
    assert_eq!(running.wait_blocking(), Some(()));
    assert_eq!(queued.wait_blocking(), Some(23));
    runtime.shutdown();
}
#[test]
fn udp_preserves_boundaries_and_filters_peers_in_both_families() {
    let runtime = one_worker();
    let task = runtime
        .spawn(|| {
            for bind in ["127.0.0.1:0", "[::1]:0"] {
                let local = dial::bind_target(bind).unwrap();
                assert!(UdpSocket::connect(local).is_err());
                let server = UdpSocket::bind(local).unwrap();
                let address = server.local_addr().unwrap();
                let client = UdpSocket::connect(address).unwrap();
                assert_eq!(client.peer_addr(), Ok(address));
                let client_addr = client.local_addr().unwrap();
                let outsider = UdpSocket::bind(local).unwrap();
                let deadline = Some(Deadline::new(2000).unwrap());
                outsider.send_to(&[42], client_addr).unwrap();
                server.send_to(&[1, 2], client_addr).unwrap();
                assert_eq!(client.receive_until(2, deadline), Ok((vec![1, 2], address)));
                assert_eq!(client.send_to(&[], address), Err(IoError::InvalidInput));
                assert_eq!(server.send(&[]), Err(IoError::InvalidInput));
                assert_eq!(server.send_to(&[], local), Err(IoError::InvalidInput));
                assert_eq!(
                    client.send(&vec![0; 65536]),
                    Err(IoError::Os(libc::EMSGSIZE))
                );
                for bytes in [&[0, 255, 1][..], &[], &[3], &[4]] {
                    client.send(bytes).unwrap();
                }
                assert_eq!(
                    server.receive_until(2, deadline),
                    Err(IoError::Os(libc::EMSGSIZE))
                );
                assert_eq!(server.receive_until(0, deadline), Ok((vec![], client_addr)));
                assert_eq!(
                    server.receive_until(0, deadline),
                    Err(IoError::Os(libc::EMSGSIZE))
                );
                assert_eq!(
                    server.receive_until(usize::MAX, deadline),
                    Ok((vec![4], client_addr))
                );
                let short = Some(Deadline::new(5).unwrap());
                assert_eq!(server.receive_until(1, short), Err(IoError::TimedOut));
                client.send(&[0]).unwrap();
                assert_eq!(
                    server.receive_until(1, deadline),
                    Ok((vec![0], client_addr))
                );
                client.clone().close();
                client.close();
                assert_eq!(client.send(&[]), Err(IoError::Closed));
                assert_eq!(client.local_addr(), Err(IoError::Closed));
                assert_eq!(client.peer_addr(), Err(IoError::Closed));
                assert_eq!(client.receive(1), Err(IoError::Closed));
            }
        })
        .unwrap();
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

#[test]
fn udp_single_worker_cancellation_passes_the_turn_and_close_wakes_all_aliases() {
    let runtime = one_worker();
    let (opened, endpoint) = mpsc::channel();
    let owner = runtime
        .spawn(move || {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            opened.send(socket).unwrap();
        })
        .unwrap();
    assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
    let delay = Duration::from_secs(3);
    let socket = endpoint.recv_timeout(delay).unwrap();
    let address = socket.local_addr().unwrap();
    let (done, results) = mpsc::channel();
    let start = |id| {
        let (start, running) = mpsc::channel();
        let done = done.clone();
        let receiver = socket.clone();
        let task = runtime
            .spawn(move || {
                start.send(()).unwrap();
                let packet = receiver.receive_until(1, Some(Deadline::new(2000).unwrap()));
                done.send((id, packet.map(|(data, _)| data))).unwrap();
            })
            .unwrap();
        // On one worker, the next receiver only runs once this one yields.
        running.recv_timeout(delay).unwrap();
        task
    };
    let first = start(1);
    let second = start(2);
    let third = start(3);
    runtime.cancel(&second, 20);
    assert_eq!(
        results.recv_timeout(delay).unwrap(),
        (2, Err(IoError::Cancelled))
    );
    runtime.cancel(&first, 21);
    assert_eq!(
        results.recv_timeout(delay).unwrap(),
        (1, Err(IoError::Cancelled))
    );
    let sender = runtime
        .spawn(move || {
            UdpSocket::connect(address).unwrap().send(&[9]).unwrap();
        })
        .unwrap();
    assert_eq!(results.recv_timeout(delay).unwrap(), (3, Ok(vec![9])));
    let fourth = start(4);
    let fifth = start(5);
    let alias = socket.clone();
    let closer = runtime
        .spawn(move || {
            alias.close();
            alias.close();
        })
        .unwrap();
    let mut ids = vec![];
    for _ in 0..2 {
        let (id, result) = results.recv_timeout(delay).unwrap();
        assert_eq!(result, Err(IoError::Closed));
        ids.push(id);
    }
    ids.sort();
    assert_eq!(ids, [4, 5]);
    for task in [first, second, third, sender, fourth, fifth, closer] {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    runtime.shutdown();
}

/// macOS allows only 128 by default, so this burst needs Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_burst_before_the_first_accept_waits_in_the_kernel() {
    let limit = std::fs::read_to_string("/proc/sys/net/core/somaxconn").unwrap();
    let count = limit.trim().parse::<usize>().unwrap().min(300);
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_port()));
    let clients: Vec<_> = (0..count)
        .map(|_| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).unwrap())
        .collect();
    for _ in &clients {
        listener.accept().unwrap();
    }
}

/// Open two sockets with a runtime and give them to the test, which can then
/// send while no task reads.
fn udp_pair(runtime: &Runtime) -> (UdpSocket, UdpSocket) {
    let (opened, sockets) = mpsc::channel();
    let owner = runtime
        .spawn(move || {
            let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
            let client = UdpSocket::connect(server.local_addr().unwrap()).unwrap();
            opened.send((server, client)).unwrap();
        })
        .unwrap();
    assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
    sockets.recv().unwrap()
}

/// Read until nothing arrives for a while, and count.
fn drain(runtime: &Runtime, socket: &UdpSocket) -> usize {
    let (counted, count) = mpsc::channel();
    let socket = socket.clone();
    let reader = runtime
        .spawn(move || {
            let mut packets = 0;
            while socket
                .receive_until(2000, Some(Deadline::new(300).unwrap()))
                .is_ok()
            {
                packets += 1;
            }
            counted.send(packets).unwrap();
        })
        .unwrap();
    assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    count.recv().unwrap()
}

#[test]
fn udp_buffers_have_the_size_that_was_given() {
    let runtime = one_worker();
    let (server, client) = udp_pair(&runtime);
    let plain = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let doubled = if cfg!(target_os = "linux") { 2 } else { 1 };
    let system = socket2::SockRef::from(&plain).recv_buffer_size().unwrap() / doubled;
    for socket in [&server, &client] {
        let usual = socket.buffer_size(BufferSide::Receive).unwrap();
        let most = socket
            .set_buffer_size(BufferSide::Receive, USUAL_RECEIVE_BUFFER)
            .unwrap();
        assert_eq!(usual, most.max(system));
    }
    for side in [BufferSide::Receive, BufferSide::Send] {
        for size in [50_000, 20_000, 60_000] {
            assert_eq!(server.set_buffer_size(side, size), Ok(size));
            assert_eq!(server.buffer_size(side), Ok(size));
        }
        // Whatever the limit is, the answer names the size that is in use.
        let given = server.set_buffer_size(side, i32::MAX as usize).unwrap();
        assert_eq!(server.buffer_size(side), Ok(given));
        #[cfg(target_os = "linux")]
        {
            let name = match side {
                BufferSide::Receive => "rmem_max",
                BufferSide::Send => "wmem_max",
            };
            let path = format!("/proc/sys/net/core/{name}");
            let limit = std::fs::read_to_string(path).unwrap();
            let limit = limit.trim().parse::<usize>().unwrap();
            assert_eq!(given, limit.min(i32::MAX as usize / 2));
        }
    }
    server.close();
    assert_eq!(
        server.buffer_size(BufferSide::Receive),
        Err(IoError::Closed)
    );
    assert_eq!(server.dropped_packets(), Err(IoError::Closed));
    runtime.shutdown();
}

/// Linux says exactly how many packets did not fit.
#[test]
fn udp_loss_is_counted_where_the_system_counts_it() {
    let runtime = one_worker();
    let (server, client) = udp_pair(&runtime);
    server.set_buffer_size(BufferSide::Receive, 20_000).unwrap();
    let before = server.dropped_packets().unwrap();
    let sent = (0..200).filter(|_| client.send(&[7; 1000]).is_ok()).count();
    let arrived = drain(&runtime, &server);
    let after = server.dropped_packets().unwrap();
    if cfg!(target_os = "linux") {
        assert_eq!(before, Some(0));
        assert!(arrived < sent, "200,000 bytes do not fit in 20,000");
        assert_eq!(after, Some((sent - arrived) as u32));
    } else {
        assert_eq!((before, after), (None, None));
    }
    runtime.shutdown();
}

/// Reading what has already arrived never goes back to the scheduler.
#[test]
fn udp_reads_waiting_packets_in_one_turn() {
    let runtime = one_worker();
    let (server, client) = udp_pair(&runtime);
    let reader = runtime
        .spawn(move || {
            let task = current_task().unwrap();
            for _ in 0..50 {
                client.send(&[7; 100]).unwrap();
            }
            // Wait for the last packet, which macOS can deliver a little later.
            sleep_current_task(Duration::from_millis(100));
            let turn = task.dispatch_epoch();
            for _ in 0..50 {
                assert_eq!(server.receive(100).unwrap().0.len(), 100);
            }
            assert_eq!(task.dispatch_epoch(), turn);
        })
        .unwrap();
    assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

/// Once its packet has arrived, a reader waits for one turn of each computing
/// task on its worker. Count the turns, since time says nothing on a busy
/// machine. The computing tasks see when the poller makes the reader ready.
#[test]
fn a_ready_udp_reader_waits_one_turn_of_each_computing_task() {
    const COMPUTING: usize = 3;
    const PACKETS: usize = 10;
    let runtime = one_worker();
    let (server, client) = udp_pair(&runtime);
    let limit = Duration::from_secs(20);
    // Turns of computing tasks since the reader became ready.
    let turns = Arc::new(AtomicUsize::new(0));
    let (started, reader_task) = mpsc::channel();
    let (read, waits) = mpsc::channel();
    let counted = turns.clone();
    let reader = runtime
        .spawn(move || {
            started.send(current_task().unwrap()).unwrap();
            for _ in 0..PACKETS {
                server.receive(1).unwrap();
                read.send(counted.swap(0, Ordering::SeqCst)).unwrap();
            }
        })
        .unwrap();
    let waiting = reader_task.recv_timeout(limit).unwrap();
    let running = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let computing: Vec<_> = (0..COMPUTING)
        .map(|_| {
            let (turns, running, stop) = (turns.clone(), running.clone(), stop.clone());
            let waiting = waiting.clone();
            runtime
                .spawn(move || {
                    let task = current_task().unwrap();
                    running.fetch_add(1, Ordering::SeqCst);
                    let mut counted = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let turn = task.dispatch_epoch();
                        if turn != counted && waiting.park.state() == ParkState::Runnable {
                            counted = turn;
                            turns.fetch_add(1, Ordering::SeqCst);
                        }
                        interrupted_at_poll();
                    }
                })
                .unwrap()
        })
        .collect();
    wait(|| running.load(Ordering::SeqCst) == COMPUTING);
    let mut most = 0;
    for _ in 0..PACKETS {
        client.send(&[1]).unwrap();
        most = most.max(waits.recv_timeout(limit).unwrap());
    }
    stop.store(true, Ordering::SeqCst);
    for task in computing {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
    println!("the reader waited for at most {most} turns of {COMPUTING} computing tasks");
    // The poller marks the reader ready just before it joins the queue. A
    // second round covers a switch between the two.
    assert!((1..=2 * COMPUTING).contains(&most), "{most} turns");
}

fn payloads(batch: &super::socket::batch::Batch) -> Vec<(Vec<u8>, SocketAddr)> {
    let packets = batch.packets().into_iter();
    packets
        .map(|(parts, from)| (parts.concat(), from))
        .collect()
}

#[test]
fn udp_batch_keeps_order_senders_and_large_packets_in_both_families() {
    let runtime = one_worker();
    let task = runtime
        .spawn(|| {
            for bind in ["127.0.0.1:0", "[::1]:0"] {
                let local = dial::bind_target(bind).unwrap();
                let server = UdpSocket::bind(local).unwrap();
                let to = server.local_addr().unwrap();
                // macOS sends more than 9,216 bytes only with a larger buffer.
                let one = UdpSocket::connect(to).unwrap();
                one.set_buffer_size(BufferSide::Send, 100_000).unwrap();
                let two = UdpSocket::connect(to).unwrap();
                let mut sent = vec![];
                let largest = if local.is_ipv4() { 65_507 } else { 65_527 };
                for (len, from) in [
                    (1, &one),
                    (2048, &two),
                    (largest, &one),
                    (0, &one),
                    (2049, &two),
                ] {
                    let bytes: Vec<u8> = (0..len).map(|at: usize| (at * 7 + len) as u8).collect();
                    from.send(&bytes).unwrap();
                    sent.push((bytes, from.local_addr().unwrap()));
                }
                // macOS can deliver a little later than it accepts.
                sleep_current_task(Duration::from_millis(100));
                let limit = || Some(Deadline::new(2000).unwrap());
                let first = payloads(&server.receive_many(2, limit()).unwrap());
                assert_eq!(first, sent[..2]);
                let rest = payloads(&server.receive_many(usize::MAX, limit()).unwrap());
                assert_eq!(rest, sent[2..]);
                let short = Some(Deadline::new(5).unwrap());
                assert!(matches!(
                    server.receive_many(9, short),
                    Err(IoError::TimedOut)
                ));
            }
        })
        .unwrap();
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

/// Four readers take turns, with and without batches, and are cancelled all
/// the time. Every packet still comes out exactly once.
#[test]
fn udp_batches_lose_and_repeat_nothing_when_readers_are_cancelled() {
    const PACKETS: u32 = 4000;
    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 4,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let (server, client) = udp_pair(&runtime);
    let (found, numbers) = mpsc::channel::<Vec<u32>>();
    let read = |batched: bool| {
        let (server, found) = (server.clone(), found.clone());
        runtime
            .spawn(move || {
                let number = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap());
                // A cancelled task gets no new time limit.
                while let Ok(limit) = Deadline::new(10_000).map(Some) {
                    let got = if batched {
                        let batch = server.receive_many(5, limit);
                        batch.map(|b| payloads(&b).iter().map(|(p, _)| number(p)).collect())
                    } else {
                        server
                            .receive_until(4, limit)
                            .map(|(p, _)| vec![number(&p)])
                    };
                    let Ok(got) = got else { break };
                    found.send(got).unwrap();
                    if current_task().unwrap().park.is_cancel_active() {
                        break;
                    }
                }
            })
            .unwrap()
    };
    let mut seen = vec![0; PACKETS as usize];
    let mut sent = 0;
    let mut readers =
        std::collections::VecDeque::from([read(true), read(false), read(true), read(true)]);
    let mut done = vec![];
    let mut total = 0;
    while total < PACKETS {
        // Keep few enough in flight that no buffer runs over.
        while sent < PACKETS && sent < total + 200 {
            client.send(&sent.to_le_bytes()).unwrap();
            sent += 1;
        }
        let reader = readers.pop_front().unwrap();
        runtime.cancel(&reader, 1);
        done.push(reader);
        readers.push_back(read(!done.len().is_multiple_of(4)));
        let first = numbers.recv_timeout(Duration::from_secs(10));
        let mut got = Some(first.expect("a packet was lost"));
        while let Some(batch) = got {
            for number in batch {
                seen[number as usize] += 1;
                total += 1;
            }
            got = numbers.try_recv().ok();
        }
    }
    assert!(seen.iter().all(|&count| count == 1));
    server.close();
    for task in done.into_iter().chain(readers) {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    runtime.shutdown();
}
