//! Local-only network and scheduler integration. Fake native calls retain
//! their worker slots until the test explicitly releases them.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::deadline::Deadline;
use super::resolver::{ResolveError, resolve_with};
use super::{File, Listener, Socket, dial};
use crate::sched::blocking_pool::BlockingPool;
use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, sleep_current_task};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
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
    let pool = Arc::new(BlockingPool::new(2, 1));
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
    let launch = |millis| {
        let release = release.clone();
        let pool = pool.clone();
        let probe = Arc::new(Probe(drops.clone()));
        let calls = calls.clone();
        let tx = tx.clone();
        runtime
            .spawn(move || {
                let answer = resolve_with(
                    &pool,
                    "birds.test.",
                    Deadline::new(millis).unwrap(),
                    move |name| {
                        let _probe = probe;
                        assert_eq!(name, "birds.test.");
                        calls.fetch_add(1, Ordering::SeqCst);
                        let (lock, cv) = &*release;
                        let (guard, _) = cv
                            .wait_timeout_while(
                                lock.lock().unwrap(),
                                Duration::from_secs(5),
                                |open| !*open,
                            )
                            .unwrap();
                        assert!(*guard);
                        Ok(vec![(Ipv4Addr::LOCALHOST, 0).into()])
                    },
                );
                tx.send(answer).unwrap();
            })
            .unwrap()
    };
    let running = launch(4_000);
    wait(|| pool.active_jobs() == 1);
    let timeout = launch(100);
    wait(|| pool.active_jobs() == 2);
    let queued = launch(4_000);
    wait(|| pool.queued_jobs() == 1);
    let saturated = launch(30);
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
    assert_eq!(pool.waiting_submitters(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    wait(|| drops.load(Ordering::SeqCst) == 4);
    pool.shutdown();
    assert_eq!(pool.completed_jobs(), 2);
    assert_eq!(pool.skipped_cancelled_jobs(), 1);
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
            let ipv6 = Listener::bind((Ipv6Addr::LOCALHOST, 0).into()).unwrap();
            let bad = SocketAddr::from((Ipv6Addr::LOCALHOST, ipv6.local_port()));
            ipv6.close();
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

/// A matching transaction and question are insufficient when an answer
/// comes from a different socket. Exercise the real connected UDP path on
/// both loopback families, then repeat the query with the expected source.
#[cfg(feature = "batteries")]
#[test]
fn direct_dns_uses_the_configured_endpoint_on_both_families() {
    use std::net::UdpSocket;
    let runtime = one_worker();
    for local in [
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
    ] {
        let server = UdpSocket::bind(local).unwrap();
        let other = UdpSocket::bind(local).unwrap();
        let endpoint = server.local_addr().unwrap().to_string();
        let fixture = std::thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            for source in [&other, &server] {
                let mut packet = [0; 512];
                let (n, client) = server.recv_from(&mut packet).unwrap();
                assert!(n >= 12);
                packet[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
                assert_eq!(source.send_to(&packet[..n], client).unwrap(), n);
            }
        });
        let check = runtime
            .spawn(move || {
                let query = |ms| {
                    super::dns::query::<false>(
                        &endpoint,
                        "birds.test.",
                        28,
                        Deadline::new(ms).unwrap(),
                    )
                };
                assert_eq!(query(150), Err(ResolveError::TimedOut));
                assert_eq!(query(1500), Ok(Vec::new()));
            })
            .unwrap();
        assert_eq!(check.join_blocking(), TaskTerminal::Completed);
        fixture.join().unwrap();
    }
    runtime.shutdown();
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
                let result = resolve_with(
                    &pool,
                    "birds.test",
                    Deadline::new(3000).unwrap(),
                    move |_| Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, u16::from(id)))]),
                );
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
    assert_eq!(received.recv().unwrap(), (1, Err(ResolveError::Cancelled)));
    wait(|| pool.queued_jobs() == 1 && pool.waiting_submitters() == 0);
    release.send(()).unwrap();
    assert_eq!(executing.wait_blocking(), Some(()));
    assert_eq!(second.join_blocking(), TaskTerminal::Completed);
    assert_eq!(
        received.recv().unwrap(),
        (2, Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 2))]))
    );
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
                    let result =
                        resolve_with(&pool, "birds.test", Deadline::new(3000).unwrap(), |_| {
                            Ok(vec![])
                        });
                    assert_eq!(result, Err(ResolveError::ResolverFailure(libc::EIO)));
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
    use super::{IoError, UdpSocket};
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
    use super::{IoError, UdpSocket};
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
