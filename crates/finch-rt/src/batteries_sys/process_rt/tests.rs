//! Real children exercise launch, pipe pressure, cleanup and scheduling.
//! No shell is used for direct invocation tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::owner::{Job, Mode};
use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Set by the test that runs all others again in a process with a raised limit.
pub(super) const RAISED: &str = "FINCH_TEST_RAISED_OPEN_FILES";

pub(super) fn stage(program: &str, args: &[&str]) -> ParsedStageSpec {
    if std::env::var_os(RAISED).is_some() {
        crate::sched::open_files::raise_limit();
    }
    ParsedStageSpec {
        stderr_mode: STDERR_MODE_PIPED,
        program: program.to_owned(),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        clear_env: false,
        env_set: Vec::new(),
        env_remove: Vec::new(),
    }
}

pub(super) fn script(text: &str) -> ParsedStageSpec {
    stage("/bin/sh", &["-c", text])
}

pub(super) fn spec(first: ParsedStageSpec) -> ParsedProcessSpec {
    ParsedProcessSpec {
        timeout_ms: 8000,
        max_output_bytes: 8 * 1024 * 1024,
        stdin_mode: STDIN_MODE_NULL,
        stdin_bytes: Vec::new(),
        stdout_mode: STDOUT_MODE_PIPED,
        stages: vec![first],
    }
}

pub(super) fn single(wire: &[u8]) -> (&[u8], &[u8]) {
    let mut r = WireReader::new(wire);
    assert_eq!(r.read_u8().unwrap(), 1);
    assert_eq!(r.read_u32_be().unwrap(), 1);
    assert_eq!(r.read_u32_be().unwrap(), 0);
    assert_eq!(r.read_u8().unwrap(), 0);
    assert_eq!(r.read_u32_be().unwrap(), 0);
    let stderr = r.read_len_prefixed_bytes().unwrap();
    let stdout = r.read_len_prefixed_bytes().unwrap();
    assert_eq!(r.remaining(), 0);
    (stdout, stderr)
}

/// How a program ended that a test ran, and what it wrote.
pub(crate) struct Ended {
    pub(crate) success: bool,
    pub(crate) out: String,
    pub(crate) err: String,
}

/// Run a program for a test of this crate. Do not use `std::process::Command` here:
/// on macOS it can inherit the pipe that another test is creating at that moment,
/// and hold it open.
pub(crate) fn run_program(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    input: &[u8],
) -> Ended {
    let mut run = spec(stage(program, args));
    run.stages[0].env_set = env
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    run.timeout_ms = 60_000;
    run.stdin_mode = STDIN_MODE_PIPED;
    run.stdin_bytes = input.to_vec();
    let mut wire = os_impl::run_spec(run).unwrap();
    // How the only stage ended, and its number.
    let success = wire[9..14] == [0; 5];
    wire[9..14].fill(0);
    let (out, err) = single(&wire);
    let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
    Ended {
        success,
        out: text(out),
        err: text(err),
    }
}

/// The program of this test, for a test that needs a process of its own.
pub(crate) fn this_program() -> String {
    let path = std::env::current_exe().unwrap();
    path.into_os_string().into_string().unwrap()
}

fn reaped(pid: u32) {
    use rustix::process::{Pid, WaitOptions, waitpid};
    assert!(pid > 0);
    let status = waitpid(Pid::from_raw(pid as i32), WaitOptions::NOHANG);
    assert!(
        matches!(status, Err(rustix::io::Errno::CHILD)),
        "{status:?}"
    );
}

/// A child that gets another limit starts in another way on macOS. All rules for
/// children hold there too, so run the other tests of this file once more.
#[test]
fn children_get_the_old_limit_and_every_other_rule_still_holds() {
    use rustix::process::{Resource, getrlimit};
    if std::env::var_os(RAISED).is_none() {
        let run = "ulimit -Sn 250 && exec \"$0\" batteries_sys::process_rt::tests";
        let args = ["-c", run, &this_program()];
        let ended = run_program("/bin/sh", &args, &[(RAISED, "1")], b"");
        assert!(ended.success, "{}\n{}", ended.out, ended.err);
        return;
    }
    let wire = os_impl::run_spec(spec(script("ulimit -Sn"))).unwrap();
    assert_eq!(single(&wire).0, b"250\n");
    assert!(getrlimit(Resource::Nofile).current > Some(250));
}

#[test]
fn a_child_starts_without_blocked_or_ignored_signals() {
    use nix::sys::signal::SigSet;
    let before = SigSet::thread_get_mask().unwrap();
    for signal in ["PIPE", "INT", "TERM", "USR1"] {
        let kill = format!("kill -{signal} $$; echo survived");
        let wire = os_impl::run_spec(spec(script(&kill))).unwrap();
        assert!(
            !String::from_utf8_lossy(&wire).contains("survived"),
            "{signal}"
        );
    }
    // A failed start restores the signals of this thread as well.
    assert!(os_impl::run_spec(spec(stage("/dev/null", &[]))).is_err());
    assert_eq!(SigSet::thread_get_mask().unwrap(), before);
}

#[test]
fn launch_uses_child_directory_absolute_search_and_no_shell_retry() {
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("tool with spaces");
    // A sibling test can fork while fs::write holds a writable descriptor.
    // On Linux that child can keep the executable busy until exec (ETXTBSY).
    // Only the short-lived copy process ever opens the executable for writing.
    let install = |contents: &[u8]| {
        let source = dir.path().join("source");
        fs::write(&source, contents).unwrap();
        let paths = [source.to_str().unwrap(), tool.to_str().unwrap()];
        assert!(run_program("/bin/cp", &paths, &[], b"").success);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    };
    install(b"#!/bin/sh\nprintf '%s' \"$1\"");
    let word = "a b; $(literal) && x";
    let mut cmd = stage("tool with spaces", &[word]);
    cmd.clear_env = true;
    cmd.cwd = Some(dir.path().to_str().unwrap().to_owned());
    let run = |cmd: &ParsedStageSpec| os_impl::run_spec(spec(cmd.clone()));
    assert!(matches!(
        run(&cmd),
        Err(Fault::Launch(0, PROC_ERR_NOT_FOUND, _))
    ));
    for relative in [".", ":/bin", "../missing:."] {
        cmd.env_set = vec![("PATH".into(), relative.to_owned())];
        assert!(matches!(
            run(&cmd),
            Err(Fault::Launch(0, PROC_ERR_PERMISSION_DENIED, _))
        ));
    }
    cmd.env_set = vec![("PATH".into(), cmd.cwd.clone().unwrap())];
    assert_eq!(single(&run(&cmd).unwrap()).0, word.as_bytes());
    cmd.env_set.clear();
    cmd.program = "./tool with spaces".to_owned();
    assert_eq!(single(&run(&cmd).unwrap()).0, word.as_bytes());
    // An executable text file with no interpreter must fail to start.
    install(b"printf unexpected > implicit-shell");
    assert!(matches!(run(&cmd), Err(Fault::Launch(0, _, _))));
    assert!(!dir.path().join("implicit-shell").exists());
}

#[test]
fn capture_reserves_space_for_every_stage_and_the_final_stdout_length() {
    let mut run = spec(script("printf abc; printf one >&2"));
    run.stages.push(script("cat; printf two >&2"));
    run.max_output_bytes = 9;
    let wire = os_impl::run_spec(run).unwrap();
    assert_eq!(wire.len(), 44);
    assert!(wire.ends_with(b"two\x00\x00\x00\x03abc"));
    let reserved = WireWriter::with_capacity(wire.len()).into_vec();
    assert_eq!(wire.capacity(), reserved.capacity());
}

// Simulate the interval between pipe(2) and setting FD_CLOEXEC on Darwin.
// Isolate it from the test runner's other child processes and exercise
// all three inherited standard streams with real descriptors.
#[cfg(target_os = "macos")]
#[test]
fn unrelated_child_does_not_hold_another_jobs_pipe_open() {
    use rustix::fs::{OFlags, fcntl_setfl};
    use rustix::io::{FdFlags, fcntl_setfd};
    use std::io::Read;

    const HELPER: &str = "FINCH_TEST_DARWIN_PIPE_WINDOW";
    if std::env::var_os(HELPER).is_none() {
        let name = "batteries_sys::process_rt::tests::unrelated_child_does_not_hold_another_jobs_pipe_open";
        let args = ["--exact", name, "--nocapture"];
        let input = b"from-parent\n";
        let Ended { success, out, err } =
            run_program(&this_program(), &args, &[(HELPER, "1")], input);
        assert!(success, "{out}\n{err}");
        assert!(out.contains("out-from-parent"), "{out}");
        assert!(err.contains("err-from-parent"), "{err}");
        return;
    }

    let (mut reader, writer) = std::io::pipe().unwrap();
    fcntl_setfl(&reader, OFlags::NONBLOCK).unwrap();
    fcntl_setfd(&writer, FdFlags::empty()).unwrap();
    // The unrelated job cannot finish while we own its input.
    let mut child = spec(stage("/bin/cat", &[]));
    child.stdin_mode = STDIN_MODE_INTERACTIVE;
    let held = Job::begin(child, Mode::Interactive).unwrap();
    drop(writer);
    // A fork that becomes the program closes its descriptors one after another, and
    // `begin` returns when one of them is closed. So this one can close a little
    // later. If the program inherits it, it stays open as long as `held` lives.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut eof = reader.read(&mut [0; 1]);
    while eof.is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
        eof = reader.read(&mut [0; 1]);
    }
    drop(held);
    assert!(
        matches!(eof, Ok(0)),
        "an unrelated child holds the writer: {eof:?}"
    );

    let mut inherited = spec(script("read line && echo out-$line && echo err-$line >&2"));
    inherited.stdin_mode = STDIN_MODE_INHERIT;
    inherited.stdout_mode = STDOUT_MODE_INHERIT;
    inherited.stages[0].stderr_mode = STDERR_MODE_INHERIT;
    single(&os_impl::run_spec(inherited).unwrap());
}

#[test]
fn finite_input_large_duplex_output_and_split_scalar() {
    // Both streams fill before the child starts reading its input.
    let mut job = spec(script(
        "dd if=/dev/zero bs=16384 count=32 2>/dev/null\ndd if=/dev/zero bs=16384 count=32 >&2 2>/dev/null\ncat",
    ));
    job.stdin_mode = STDIN_MODE_PIPED;
    job.stdin_bytes = vec![17; 2 * 1024 * 1024];
    let wire = os_impl::run_spec(job).unwrap();
    let (out, err) = single(&wire);
    assert_eq!(err.len(), 512 * 1024);
    assert_eq!(out.len(), 512 * 1024 + 2 * 1024 * 1024);
    assert!(out[512 * 1024..].iter().all(|b| *b == 17));

    let start = os_impl::spawn_spec(spec(script("printf '\\360\\237\\220\\246'"))).unwrap();
    let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
    let mut bytes = Vec::new();
    for _ in 0..4 {
        let one = os_impl::read_stdout(id, 1).unwrap();
        assert_eq!(one.len(), 3);
        bytes.push(one[2]);
    }
    assert_eq!(bytes, "🐦".as_bytes());
    assert_eq!(os_impl::read_stdout(id, 1).unwrap(), [1, 0]);
    os_impl::finish_child(id).unwrap();
}

#[test]
fn interactive_writes_and_eof_reach_the_child_before_the_owner_polls() {
    let mut run = spec(script("cat; printf done >&2"));
    run.stdin_mode = STDIN_MODE_INTERACTIVE;
    let job = Job::begin(run, Mode::Interactive).unwrap();
    let shared = job.shared.clone();
    let writer = shared.clone();
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        for text in [b"hello".as_slice(), b" ", b"world"] {
            os_impl::write_input(&writer, text).unwrap();
        }
        os_impl::close_input(&writer).unwrap();
        tx.send(()).unwrap();
    });
    // Deliberately hold the owner at its poll boundary. No output drain is
    // needed to fit this whole conversation in the kernel's stdin pipe.
    let completed = rx.recv_timeout(Duration::from_secs(2));
    job.monitor();
    thread.join().unwrap();
    completed.expect("writing waited for the owner to poll");
    let state = shared.lock();
    assert!(matches!(state.done, Some(Ok((0, 0)))));
    assert_eq!(state.stdout, b"hello world".as_slice());
    assert_eq!(state.stderr, b"done".as_slice());
}

#[test]
fn interactive_backpressure_drains_both_outputs_and_closes_once() {
    let mut run = spec(script(
        "dd if=/dev/zero bs=16384 count=16 >&2 2>/dev/null\ncat",
    ));
    run.stdin_mode = STDIN_MODE_INTERACTIVE;
    let start = os_impl::spawn_spec(run).unwrap();
    let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
    let data = vec![31; 16 * owner::CHUNK + 1];
    os_impl::write_stdin(id, &data).unwrap();
    os_impl::close_stdin(id).unwrap();
    os_impl::close_stdin(id).unwrap();
    assert!(matches!(
        os_impl::write_stdin(id, b"late"),
        Err(Fault::System(PROC_ERR_CLOSED, _))
    ));
    os_impl::wait(id).unwrap();
    let stdout = os_impl::read_stdout(id, i64::MAX).unwrap();
    let stderr = os_impl::read_stderr(id, i64::MAX).unwrap();
    os_impl::finish_child(id).unwrap();
    assert_eq!(&stdout[2..], &data);
    assert_eq!(&stderr[2..], vec![0; 16 * 16384]);
}

#[test]
fn full_interactive_pipe_observes_cancellation_and_close_during_poll() {
    use crate::sched::sysmon::RuntimeConfig;
    use crate::sched::task::TaskTerminal;
    use crate::sched::worker::Runtime;
    use std::sync::Arc;

    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    for cancel in [true, false] {
        let mut run = spec(stage("sleep", &["10"]));
        run.stdin_mode = STDIN_MODE_INTERACTIVE;
        let job = Job::begin(run, Mode::Interactive).unwrap();
        let pid = job.pid();
        let writer = job.shared.clone();
        let (tx, rx) = mpsc::channel();
        let task = runtime
            .spawn(move || {
                // Linux arm64 pipes can hold 16 pages of 64 KiB each.
                let data = vec![42; owner::CHUNK];
                let result =
                    (0..256).try_for_each(|_| os_impl::write_input(&writer, &data).map(drop));
                tx.send(result).unwrap();
            })
            .unwrap();
        // Only a parked writer holds a second descriptor claim.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Arc::strong_count(job.shared.lock().interactive.as_ref().unwrap()) == 1 {
            assert!(
                Instant::now() < deadline,
                "writer did not reach backpressure"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let target = task.task().clone();
        let input = job.shared.clone();
        let peer = runtime
            .spawn(move || {
                if cancel {
                    crate::sched::worker::active_runtime_inner()
                        .unwrap()
                        .cancel_task(&target, 0);
                } else {
                    os_impl::close_input(&input).unwrap();
                }
            })
            .unwrap();
        let result = rx.recv_timeout(Duration::from_secs(2));
        runtime.cancel(&task, 0);
        drop(job);
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
        reaped(pid);
        let Err(Fault::System(code, message)) = result.unwrap() else {
            panic!("expected an interrupted write")
        };
        if cancel {
            assert_eq!(message, "task cancelled");
        } else {
            assert_eq!(code, PROC_ERR_CLOSED);
        }
    }
    runtime.shutdown();
}

#[test]
fn completed_input_is_acknowledged_even_after_the_child_quits() {
    for _ in 0..10 {
        let mut run = spec(stage("head", &["-n", "1"]));
        run.stdin_mode = STDIN_MODE_INTERACTIVE;
        let start = os_impl::spawn_spec(run).unwrap();
        let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
        os_impl::write_stdin(id, b"hello\n").unwrap();
        assert_eq!(&os_impl::read_stdout_line(id).unwrap()[2..], b"hello");
        os_impl::wait(id).unwrap();
        os_impl::finish_child(id).unwrap();
    }
}

#[test]
fn drain_grace_ends_an_inherited_pipe_but_waits_for_slow_callbacks() {
    let spec_with_descendant = spec(script("sleep 1 &\nexit 0"));
    assert!(matches!(
        os_impl::run_spec(spec_with_descendant),
        Err(Fault::Incomplete)
    ));
    let start = os_impl::stream_spec(spec(script(
        "dd if=/dev/zero bs=16384 count=96 2>/dev/null",
    )))
    .unwrap();
    let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
    std::thread::sleep(Duration::from_millis(350));
    let mut total = 0;
    loop {
        let chunk = os_impl::next_chunk(id).unwrap();
        if chunk[1] == 0 {
            break;
        }
        total += chunk.len() - 2;
    }
    assert_eq!(total, 96 * 16384);
    os_impl::finish_child(id).unwrap();
}

#[test]
fn timeout_stops_upstream_after_fast_last_stage_and_collects_once() {
    let mut spec = spec(stage("sleep", &["10"]));
    spec.stages.push(stage("true", &[]));
    // The start itself must fit into this time, also on a busy machine.
    spec.timeout_ms = 2000;
    let job = Job::begin(spec, Mode::Capture).unwrap();
    let pid = job.pid();
    assert!(matches!(job.collect(), Err(Fault::Timeout(2000))));
    reaped(pid);
}

#[test]
fn one_permit_full_streams_stop_and_reap_without_blocking_other_tasks() {
    use crate::sched::sysmon::RuntimeConfig;
    use crate::sched::task::TaskTerminal;
    use crate::sched::worker::{Runtime, WorkerForeignGuard};

    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 2,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = runtime
        .spawn(move || {
            let _guard = WorkerForeignGuard::enter();
            let data = "x".repeat(2048);
            let job = Job::begin(
                spec(script(&format!(
                    "trap '' TERM\nwhile :; do printf %s {data}; printf %s {data} >&2; done"
                ))),
                Mode::Stream,
            )
            .unwrap();
            let shared = job.shared.clone();
            let pid = job.pid();
            let monitor = std::thread::spawn(move || job.monitor());
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                if shared.lock().queued == [4, 4] {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(shared.lock().queued, [4, 4]);
            tx.send((pid, shared.clone())).unwrap();
            monitor.join().unwrap();
            let state = shared.lock();
            assert!(
                matches!(&state.done, Some(Err(Fault::System(code, _))) if *code == PROC_ERR_CLOSED)
            );
            assert_eq!(state.events.len(), 8);
            assert!(
                state
                    .events
                    .iter()
                    .all(|(_, chunk)| chunk.len() <= owner::CHUNK)
            );
        })
        .unwrap();
    let (pid, shared) = rx.recv_timeout(Duration::from_secs(6)).unwrap();
    let (progress, ack) = mpsc::channel();
    let peer = runtime.spawn(move || progress.send(()).unwrap()).unwrap();
    let advanced = ack.recv_timeout(Duration::from_secs(3));
    shared.lock().stop = true;
    shared.changed.notify_all();
    assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
    reaped(pid);
    assert!(advanced.is_ok());
    runtime.shutdown();
}

/// The rest of the output waits in the pipe after the child has ended. Another
/// task takes the only worker for longer than the limit before each read of it.
#[test]
fn a_busy_program_still_reads_all_that_an_ended_child_wrote() {
    use crate::sched::worker::yield_current_task;
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal, current_task};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let ended = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let done = ended.clone();
    let reader = rt
        .spawn(move || {
            tx.send(current_task().unwrap()).unwrap();
            let run = os_impl::run_spec(spec(script("head -c 49152 /dev/zero")));
            done.store(true, Ordering::Release);
            assert_eq!(single(&run.unwrap()).0.len(), 49152);
        })
        .unwrap();
    let task = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let stop = ended.clone();
    let asks = std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            task.request_yield_for_epoch(task.dispatch_epoch());
        }
    });
    let busy = rt
        .spawn(move || {
            while !ended.load(Ordering::Acquire) {
                let start = Instant::now();
                while start.elapsed() < Duration::from_millis(300) {
                    std::hint::spin_loop();
                }
                yield_current_task();
            }
        })
        .unwrap();
    assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
    assert_eq!(busy.join_blocking(), TaskTerminal::Completed);
    asks.join().unwrap();
    rt.shutdown();
}

/// A `withTimeout` in the starting task raises the same signal for a moment.
#[test]
fn a_started_child_outlives_a_cancellation_of_the_starting_task() {
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};

    let rt = Runtime::with_config(RuntimeConfig::default()).unwrap();
    for mode in [Mode::Interactive, Mode::Stream] {
        let (tx, rx) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let starter = rt
            .spawn(move || {
                let job = Job::begin(spec(stage("sleep", &["15"])), mode).unwrap();
                tx.send(job).unwrap();
                // Stay alive and cancelled while the monitor looks.
                finished.recv().unwrap();
            })
            .unwrap();
        let job = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (pid, shared) = (job.pid(), job.shared.clone());
        rt.cancel(&starter, 0);
        let monitor = std::thread::spawn(move || job.monitor());
        std::thread::sleep(Duration::from_millis(100));
        assert!(shared.lock().done.is_none(), "the child still runs");
        shared.lock().stop = true;
        shared.changed.notify_all();
        monitor.join().unwrap();
        reaped(pid);
        finish.send(()).unwrap();
        assert_eq!(starter.join_blocking(), TaskTerminal::Completed);
    }
    rt.shutdown();
}

#[test]
fn process_waits_leave_the_only_worker_free_for_the_cancelling_peer() {
    use crate::sched::park::ParkState;
    use crate::sched::worker::active_runtime_inner;
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();

    // A silent child cannot make the read or wait succeed before the
    // cancelling peer runs. The host's timeout bounds a regression.
    for operation in 0..5 {
        let run = spec(stage("sleep", &["15"]));
        let start = if operation == 4 {
            os_impl::stream_spec(run)
        } else {
            os_impl::spawn_spec(run)
        }
        .unwrap();
        let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
        let pid = u32::from_be_bytes(start[9..13].try_into().unwrap());
        let (entered, ready) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let reader = rt
            .spawn(move || {
                entered.send(()).unwrap();
                let result = match operation {
                    0 => os_impl::read_stdout_line(id),
                    1 => os_impl::read_stderr(id, 1),
                    2 => os_impl::wait(id),
                    3 => os_impl::wait_timeout(id, 10_000),
                    _ => os_impl::next_chunk(id),
                };
                tx.send(result).unwrap();
            })
            .unwrap();
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let task = reader.task().clone();
        let peer = rt
            .spawn(move || {
                assert!(matches!(task.park.state(), ParkState::Parked { .. }));
                active_runtime_inner().unwrap().cancel_task(&task, 0);
            })
            .unwrap();
        let result = rx.recv_timeout(Duration::from_secs(2));
        // Always clean up the child, even if a blocked worker missed the deadline.
        rt.cancel(&reader, 0);
        os_impl::finish_child(id).unwrap();
        reaped(pid);
        assert_eq!(reader.join_blocking(), TaskTerminal::Completed);
        assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
        assert!(
            matches!(result, Ok(Err(Fault::System(_, message))) if message == "task cancelled")
        );
    }
    rt.shutdown();
}

#[test]
fn child_timeout_retires_the_old_wait_before_a_reply_and_eof() {
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let mut run = spec(stage("cat", &[]));
    run.stdin_mode = STDIN_MODE_INTERACTIVE;
    let start = os_impl::spawn_spec(run).unwrap();
    let id = i64::from_be_bytes(start[1..9].try_into().unwrap());
    let pid = u32::from_be_bytes(start[9..13].try_into().unwrap());
    let task = rt
        .spawn(move || {
            // Wait-timeout does not stop a child or invalidate its pipes.
            for _ in 0..8 {
                assert_eq!(
                    os_impl::wait_timeout(id, 2).unwrap(),
                    encode_process_wait_wire(1, 0, 0)
                );
                os_impl::write_stdin(id, b"ready\n").unwrap();
                assert_eq!(&os_impl::read_stdout_line(id).unwrap()[2..], b"ready");
            }
            os_impl::close_stdin(id).unwrap();
            assert_eq!(os_impl::read_stdout_line(id).unwrap(), [WIRE_OK, 0]);
            assert_eq!(
                os_impl::wait_timeout(id, 3_000).unwrap(),
                encode_process_wait_wire(0, 0, 0)
            );
        })
        .unwrap();
    let terminal = task.join_blocking();
    os_impl::finish_child(id).unwrap();
    reaped(pid);
    assert_eq!(terminal, TaskTerminal::Completed);
    rt.shutdown();
}

#[test]
fn waiting_for_a_silent_pipeline_yields_to_a_peer_before_the_child_exits() {
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let (started, waiting) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    let handle = rt
        .spawn(move || {
            let job = Job::begin(spec(stage("sleep", &["15"])), Mode::Capture).unwrap();
            started.send(job.pid()).unwrap();
            tx.send(job.collect()).unwrap();
        })
        .unwrap();
    let pid = waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    let target = handle.task().clone();
    let peer = rt
        .spawn(move || {
            crate::sched::worker::active_runtime_inner()
                .unwrap()
                .cancel_task(&target, 0);
        })
        .unwrap();
    let result = rx.recv_timeout(Duration::from_secs(2));
    rt.cancel(&handle, 0);
    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
    reaped(pid);
    assert!(matches!(result, Ok(Err(Fault::System(_, message))) if message == "task cancelled"));
    rt.shutdown();
}
