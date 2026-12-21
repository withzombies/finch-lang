//! Interaction with a running owner. State locks never span an OS wait
//! or callback. Only the owner signals and reaps PIDs.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::signal::Signal;

use super::owner::{CHUNK, Job, Mode, Shared, State};
use super::*;

struct Managed {
    shared: Arc<Shared>,
    worker: JoinHandle<()>,
}

struct Children {
    serial: i64,
    live: BTreeMap<i64, Managed>,
}
static TABLE: Mutex<Children> = Mutex::new(Children {
    serial: 0,
    live: BTreeMap::new(),
});

fn children() -> MutexGuard<'static, Children> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn get(id: i64) -> Result<Arc<Shared>, Fault> {
    children()
        .live
        .get(&id)
        .map(|m| m.shared.clone())
        .ok_or_else(Fault::closed)
}

pub(super) fn run_spec(spec: ParsedProcessSpec) -> WireResult {
    Job::begin(spec, Mode::Capture)?.collect()
}

pub(super) fn spawn_spec(spec: ParsedProcessSpec) -> WireResult {
    start(spec, Mode::Interactive)
}

pub(super) fn stream_spec(spec: ParsedProcessSpec) -> WireResult {
    start(spec, Mode::Stream)
}

fn start(spec: ParsedProcessSpec, mode: Mode) -> WireResult {
    let id = {
        let mut table = children();
        table.serial = table
            .serial
            .checked_add(1)
            .ok_or_else(|| Fault::system("child handle limit"))?;
        table.serial
    };
    let job = Job::begin(spec, mode)?;
    let pid = job.pid();
    let shared = job.shared.clone();
    let worker = thread::Builder::new()
        .name("finch-process".into())
        .spawn(move || job.monitor())?;
    children().live.insert(id, Managed { shared, worker });
    Ok(encode_process_spawn_wire(id, pid))
}

fn stop(id: i64) -> Option<Managed> {
    let handle = children().live.remove(&id)?;
    handle.shared.lock().stop = true;
    handle.shared.changed.notify_all();
    Some(handle)
}

pub(super) fn dispose_child(id: i64) {
    if let Some(handle) = stop(id) {
        // Signalling is bounded. Wait after a Finch cleanup boundary.
        super::super::dispose::defer(move || {
            let _ = handle.worker.join();
        });
    }
}

pub(super) fn finish_child(id: i64) -> WireResult {
    if let Some(handle) = stop(id) {
        handle
            .worker
            .join()
            .map_err(|_| Fault::system("process owner stopped unexpectedly"))?;
        match handle.shared.lock().error() {
            Err(Fault::System(PROC_ERR_CLOSED, _)) | Ok(()) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(vec![WIRE_OK])
}

fn wait_for<'a>(
    shared: &'a Shared,
    state: MutexGuard<'a, State>,
    end: Option<Instant>,
) -> Result<MutexGuard<'a, State>, Fault> {
    if crate::sched::current_task().is_some_and(|t| t.park.is_cancel_active()) {
        return Err(Fault::cancelled());
    }
    let slice = Duration::from_millis(10);
    let duration = end.map_or(slice, |end| {
        end.saturating_duration_since(Instant::now()).min(slice)
    });
    Ok(shared
        .changed
        .wait_timeout(state, duration)
        .unwrap_or_else(|e| e.into_inner())
        .0)
}

pub(super) fn write_stdin(id: i64, bytes: &[u8]) -> WireResult {
    write_input(get(id)?.as_ref(), bytes)
}

pub(super) fn write_input(shared: &Shared, mut bytes: &[u8]) -> WireResult {
    loop {
        if crate::sched::current_task().is_some_and(|t| t.park.is_cancel_active()) {
            return Err(Fault::cancelled());
        }
        // Serialize one bounded, nonblocking write with close. The owner
        // can be polling for output, so waiting for it to relay each chunk
        // would cost a poll timeout on every request.
        let mut state = shared.lock();
        state.error()?;
        let input = state.interactive.as_ref().ok_or_else(Fault::closed)?;
        if bytes.is_empty() {
            break;
        }
        match input.as_ref().write(&bytes[..bytes.len().min(CHUNK)]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) if n == bytes.len() => break,
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                // Keep the descriptor alive only for this bounded poll.
                // The next write rechecks closure and cancellation.
                let waiting = Arc::clone(input);
                drop(state);
                let mut fds = [PollFd::new(waiting.as_fd(), PollFlags::POLLOUT)];
                if let Err(e) = poll(&mut fds, 5_u16)
                    && e != Errno::EINTR
                {
                    return Err(io::Error::from(e).into());
                }
            }
            Err(e) => {
                state.interactive = None;
                return Err(e.into());
            }
        }
    }
    Ok(vec![WIRE_OK])
}

pub(super) fn close_stdin(id: i64) -> WireResult {
    close_input(get(id)?.as_ref())
}

pub(super) fn close_input(shared: &Shared) -> WireResult {
    let mut state = shared.lock();
    state.error()?;
    state.interactive = None;
    Ok(vec![WIRE_OK])
}

fn read(id: i64, slot: usize, bytes: Option<i64>) -> WireResult {
    let shared = get(id)?;
    let mut state = shared.lock();
    let mut scanned = 0;
    loop {
        state.error()?;
        let eof = state.eof[slot];
        let pipe = if slot == 0 {
            &mut state.stdout
        } else {
            &mut state.stderr
        };
        let take = if let Some(max) = bytes {
            if !pipe.is_empty() {
                Some(pipe.len().min(clamp_pipe_read_max(max)))
            } else {
                None
            }
        } else {
            let found = pipe
                .range(scanned..)
                .position(|&b| b == b'\n')
                .map(|n| scanned + n + 1);
            scanned = pipe.len();
            found.or_else(|| (eof && !pipe.is_empty()).then_some(pipe.len()))
        };
        if let Some(n) = take {
            let mut out = Vec::with_capacity(2 + n);
            out.extend_from_slice(&[WIRE_OK, 1]);
            out.extend(pipe.drain(..n));
            if bytes.is_none() && out.last() == Some(&b'\n') {
                out.pop();
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
            }
            return Ok(out);
        }
        if eof {
            return Ok(vec![WIRE_OK, 0]);
        }
        state = wait_for(&shared, state, None)?;
    }
}

pub(super) fn read_stdout(id: i64, limit: i64) -> WireResult {
    read(id, 0, Some(limit))
}
pub(super) fn read_stderr(id: i64, limit: i64) -> WireResult {
    read(id, 1, Some(limit))
}
pub(super) fn read_stdout_line(id: i64) -> WireResult {
    read(id, 0, None)
}
pub(super) fn read_stderr_line(id: i64) -> WireResult {
    read(id, 1, None)
}

pub(super) fn next_chunk(id: i64) -> WireResult {
    let shared = get(id)?;
    let mut state = shared.lock();
    loop {
        state.error()?;
        if let Some((slot, chunk)) = state.events.pop_front() {
            state.queued[slot] -= 1;
            drop(state);
            shared.changed.notify_one();
            let mut out = Vec::with_capacity(2 + chunk.len());
            out.extend_from_slice(&[WIRE_OK, 1 + slot as u8]);
            out.extend_from_slice(&chunk);
            return Ok(out);
        }
        if state.done.is_some() {
            return Ok(vec![WIRE_OK, 0]);
        }
        state = wait_for(&shared, state, None)?;
    }
}

fn status(id: i64, poll: bool, end: Option<Instant>) -> WireResult {
    let shared = get(id)?;
    let mut state = shared.lock();
    loop {
        if let Some(done) = state.done.clone() {
            let (kind, code) = done?;
            return Ok(encode_process_wait_wire(u8::from(poll), kind, code));
        }
        if poll || end.is_some_and(|limit| Instant::now() >= limit) {
            return Ok(encode_process_wait_wire(u8::from(!poll), 0, 0));
        }
        state = wait_for(&shared, state, end)?;
    }
}

pub(super) fn try_wait(id: i64) -> WireResult {
    status(id, true, None)
}
pub(super) fn wait(id: i64) -> WireResult {
    status(id, false, None)
}
pub(super) fn wait_timeout(id: i64, timeout: i64) -> WireResult {
    if timeout < 0 {
        return Err(Fault::invalid("negative wait timeout"));
    }
    let end = Instant::now()
        .checked_add(Duration::from_millis(timeout as u64))
        .ok_or_else(|| Fault::invalid("wait timeout too large"))?;
    status(id, false, Some(end))
}

fn send(id: i64, signal: Signal) -> WireResult {
    let shared = get(id)?;
    let mut state = shared.lock();
    state.error()?;
    if state.done.is_none() && state.signal != Some(Signal::SIGKILL) {
        state.signal = Some(signal);
    }
    Ok(vec![WIRE_OK])
}

pub(super) fn request_terminate(id: i64) -> WireResult {
    send(id, Signal::SIGTERM)
}
pub(super) fn kill(id: i64) -> WireResult {
    send(id, Signal::SIGKILL)
}

pub(super) fn host_info() -> WireResult {
    let os_name = std::env::consts::OS;
    let pid = std::process::id();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    encode_host_info_wire(os_name, pid, &cwd).map_err(Fault::system)
}

pub(super) fn env_var(key: Input<'_>) -> WireResult {
    let key = key.text().map_err(|_| {
        (
            PROC_ERR_INVALID_INPUT,
            "invalid UTF-8 in process argument".to_owned(),
        )
    })?;
    validate_no_nul(key).map_err(|e| (PROC_ERR_INVALID_INPUT, e.to_owned()))?;
    match std::env::var(key) {
        Ok(val) => {
            let mut out = Vec::with_capacity(2 + val.len());
            out.push(WIRE_OK);
            out.push(1u8);
            out.extend_from_slice(val.as_bytes());
            Ok(out)
        }
        Err(_) => Ok(vec![WIRE_OK, 0u8]),
    }
}

pub(super) fn env_map() -> WireResult {
    let vars: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let mut w = WireWriter::with_capacity(64);
    w.push_u8(WIRE_OK);
    let count =
        u32::try_from(vars.len()).map_err(|_| (PROC_ERR_IO, "env count exceeds u32".to_owned()))?;
    w.push_u32_be(count);
    for (k, v) in vars {
        w.push_len_prefixed_str(&k)
            .map_err(|e| (PROC_ERR_IO, e.to_owned()))?;
        w.push_len_prefixed_str(&v)
            .map_err(|e| (PROC_ERR_IO, e.to_owned()))?;
    }
    Ok(w.into_vec())
}

pub(super) fn args() -> WireResult {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut w = WireWriter::with_capacity(64);
    w.push_u8(WIRE_OK);
    let count = u32::try_from(args.len())
        .map_err(|_| (PROC_ERR_IO, "args count exceeds u32".to_owned()))?;
    w.push_u32_be(count);
    for a in args {
        w.push_len_prefixed_str(&a)
            .map_err(|e| (PROC_ERR_IO, e.to_owned()))?;
    }
    Ok(w.into_vec())
}

pub(super) fn which(key: Input<'_>) -> WireResult {
    let key = key.text().map_err(|_| {
        (
            PROC_ERR_INVALID_INPUT,
            "invalid UTF-8 in process argument".to_owned(),
        )
    })?;
    validate_no_nul(key).map_err(|e| (PROC_ERR_INVALID_INPUT, e.to_owned()))?;
    match launch::which(key) {
        Some(found) => {
            let mut out = Vec::with_capacity(2 + found.len());
            out.push(WIRE_OK);
            out.push(1u8);
            out.extend_from_slice(found.as_bytes());
            Ok(out)
        }
        None => Ok(vec![WIRE_OK, 0u8]),
    }
}
