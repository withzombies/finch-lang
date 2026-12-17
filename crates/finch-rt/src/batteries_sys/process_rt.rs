//! Cross-platform child process execution, native multi-stage piping,
//! interactive stdio streaming, and host environment / `which` C-ABI runtime
//! (`rt_batt_process_run`, `rt_batt_process_spawn`, `rt_batt_process_child_io`,
//! `rt_batt_process_env_op`) for Finch (`stdlib/process/process.finch`).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    WIRE_OK, WireReader, WireWriter, alloc_err_wire, alloc_ok_wire, read_bytes_handle,
    read_string_handle, validate_no_nul,
};

/// Process wire error codes returned in `[0u8, err_code_u8, ..utf8_msg]`.
pub const PROC_ERR_NOT_FOUND: u8 = 1;
pub const PROC_ERR_PERMISSION_DENIED: u8 = 2;
pub const PROC_ERR_INVALID_INPUT: u8 = 3;
pub const PROC_ERR_CLOSED: u8 = 4;
pub const PROC_ERR_IO: u8 = 5;

/// Stdin mode tags in `specWire`.
pub const STDIN_MODE_NULL: u8 = 0;
pub const STDIN_MODE_INHERIT: u8 = 1;
pub const STDIN_MODE_PIPED: u8 = 2;

/// Stdout mode tags in `specWire`.
pub const STDOUT_MODE_PIPED: u8 = 0;
pub const STDOUT_MODE_NULL: u8 = 1;
pub const STDOUT_MODE_INHERIT: u8 = 2;

/// Stderr mode tags in `specWire`.
pub const STDERR_MODE_PIPED: u8 = 0;
pub const STDERR_MODE_NULL: u8 = 1;
pub const STDERR_MODE_INHERIT: u8 = 2;
pub const STDERR_MODE_MERGE_TO_STDOUT: u8 = 3;

/// Maximum number of pipeline stages accepted in one `specWire`.
pub const MAX_PIPELINE_STAGES: usize = 64;
/// Maximum number of arguments accepted for a single stage.
pub const MAX_STAGE_ARGS: usize = 4096;
/// Maximum number of environment overrides/removals per stage.
pub const MAX_STAGE_ENVS: usize = 4096;

/// Single parsed process stage specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedStageSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub clear_env: bool,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// Complete parsed specification for `rt_batt_process_run` / `rt_batt_process_spawn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedProcessSpec {
    pub timeout_ms: i64,
    pub stdin_mode: u8,
    pub stdin_bytes: Vec<u8>,
    pub stdout_mode: u8,
    pub stderr_mode: u8,
    pub stages: Vec<ParsedStageSpec>,
}

/// Maps a `std::io::ErrorKind` into a canonical Finch `ProcessError` wire code.
#[inline]
pub(crate) const fn map_io_error_kind_code(kind: std::io::ErrorKind) -> u8 {
    match kind {
        std::io::ErrorKind::NotFound => PROC_ERR_NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => PROC_ERR_PERMISSION_DENIED,
        std::io::ErrorKind::InvalidInput => PROC_ERR_INVALID_INPUT,
        std::io::ErrorKind::BrokenPipe => PROC_ERR_CLOSED,
        _ => PROC_ERR_IO,
    }
}

/// Clamps `max_bytes` for interactive pipe reads (`1..=16 MiB`, default `4096`).
#[inline]
pub(crate) const fn clamp_pipe_read_max(max_bytes: i64) -> usize {
    const DEFAULT_CHUNK: usize = 4096;
    const MAX_CHUNK: i64 = 16 * 1024 * 1024;
    if max_bytes <= 0 {
        DEFAULT_CHUNK
    } else if max_bytes > MAX_CHUNK {
        MAX_CHUNK as usize
    } else {
        max_bytes as usize
    }
}

/// Parses `specWire` into a validated [`ParsedProcessSpec`].
pub(crate) fn parse_process_spec_wire(
    wire: &[u8],
) -> Result<ParsedProcessSpec, (u8, &'static str)> {
    let mut r = WireReader::new(wire);
    let stage_count = r.read_u32_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))? as usize;
    if stage_count == 0 || stage_count > MAX_PIPELINE_STAGES {
        return Err((
            PROC_ERR_INVALID_INPUT,
            "pipeline stage count must be in 1..=64",
        ));
    }
    let timeout_ms = r.read_i64_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    let stdin_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if stdin_mode > STDIN_MODE_PIPED {
        return Err((PROC_ERR_INVALID_INPUT, "invalid stdin mode"));
    }
    let stdin_bytes = r
        .read_len_prefixed_bytes()
        .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?
        .to_vec();
    let stdout_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if stdout_mode > STDOUT_MODE_INHERIT {
        return Err((PROC_ERR_INVALID_INPUT, "invalid stdout mode"));
    }
    let stderr_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if stderr_mode > STDERR_MODE_MERGE_TO_STDOUT {
        return Err((PROC_ERR_INVALID_INPUT, "invalid stderr mode"));
    }

    let mut stages = Vec::with_capacity(stage_count);
    for _ in 0..stage_count {
        let program = r
            .read_len_prefixed_str()
            .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
        if program.is_empty() {
            return Err((PROC_ERR_INVALID_INPUT, "process program must not be empty"));
        }
        validate_no_nul(program).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;

        let arg_count = r.read_u32_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))? as usize;
        if arg_count > MAX_STAGE_ARGS {
            return Err((PROC_ERR_INVALID_INPUT, "too many process arguments"));
        }
        let mut args = Vec::with_capacity(arg_count);
        for _ in 0..arg_count {
            let arg = r
                .read_len_prefixed_str()
                .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            validate_no_nul(arg).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            args.push(arg.to_owned());
        }

        let has_cwd = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
        let cwd = if has_cwd == 1 {
            let dir = r
                .read_len_prefixed_str()
                .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            validate_no_nul(dir).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            Some(dir.to_owned())
        } else if has_cwd == 0 {
            None
        } else {
            return Err((PROC_ERR_INVALID_INPUT, "invalid has_cwd flag"));
        };

        let clear_env_flag = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
        if clear_env_flag > 1 {
            return Err((PROC_ERR_INVALID_INPUT, "invalid clear_env flag"));
        }
        let clear_env = clear_env_flag == 1;

        let env_set_count = r.read_u32_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))? as usize;
        if env_set_count > MAX_STAGE_ENVS {
            return Err((PROC_ERR_INVALID_INPUT, "too many env overrides"));
        }
        let mut env_set = Vec::with_capacity(env_set_count);
        for _ in 0..env_set_count {
            let k = r
                .read_len_prefixed_str()
                .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            validate_no_nul(k).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            let v = r
                .read_len_prefixed_str()
                .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            validate_no_nul(v).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            env_set.push((k.to_owned(), v.to_owned()));
        }

        let env_rem_count = r.read_u32_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))? as usize;
        if env_rem_count > MAX_STAGE_ENVS {
            return Err((PROC_ERR_INVALID_INPUT, "too many env removals"));
        }
        let mut env_remove = Vec::with_capacity(env_rem_count);
        for _ in 0..env_rem_count {
            let k = r
                .read_len_prefixed_str()
                .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            validate_no_nul(k).map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
            env_remove.push(k.to_owned());
        }

        stages.push(ParsedStageSpec {
            program: program.to_owned(),
            args,
            cwd,
            clear_env,
            env_set,
            env_remove,
        });
    }

    if r.remaining() != 0 {
        return Err((
            PROC_ERR_INVALID_INPUT,
            "trailing bytes in process spec wire",
        ));
    }

    Ok(ParsedProcessSpec {
        timeout_ms,
        stdin_mode,
        stdin_bytes,
        stdout_mode,
        stderr_mode,
        stages,
    })
}

/// Encodes `rt_batt_process_run` wire response:
/// `[1, term_kind_u8, code_or_sig_i32_be, timed_out_u8, stdout_len_u32_be, ..stdout, stderr_len_u32_be, ..stderr]`.
pub(crate) fn encode_process_run_wire(
    term_kind: u8,
    code_or_sig: i32,
    timed_out: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let mut w = WireWriter::with_capacity(15 + stdout.len() + stderr.len());
    w.push_u8(WIRE_OK);
    w.push_u8(term_kind);
    w.push_bytes(&code_or_sig.to_be_bytes());
    w.push_u8(u8::from(timed_out));
    w.push_len_prefixed_bytes(stdout)?;
    w.push_len_prefixed_bytes(stderr)?;
    Ok(w.into_vec())
}

/// Encodes `rt_batt_process_spawn` wire response: `[1, child_id_i64_be, os_pid_u32_be]`.
pub(crate) fn encode_process_spawn_wire(child_id: i64, os_pid: u32) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(13);
    w.push_u8(WIRE_OK);
    w.push_i64_be(child_id);
    w.push_u32_be(os_pid);
    w.into_vec()
}

/// Encodes `try_wait` / `wait` status payload: `[1, flag_u8, term_kind_u8, code_or_sig_i32_be]`.
pub(crate) fn encode_process_wait_wire(flag: u8, term_kind: u8, code_or_sig: i32) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(7);
    w.push_u8(WIRE_OK);
    w.push_u8(flag);
    w.push_u8(term_kind);
    w.push_bytes(&code_or_sig.to_be_bytes());
    w.into_vec()
}

/// Encodes `op = 0` host info: `[1, os_len_u32_be, ..os, pid_u32_be, cwd_len_u32_be, ..cwd]`.
pub(crate) fn encode_host_info_wire(
    os_name: &str,
    pid: u32,
    cwd: &str,
) -> Result<Vec<u8>, &'static str> {
    let mut w = WireWriter::with_capacity(13 + os_name.len() + cwd.len());
    w.push_u8(WIRE_OK);
    w.push_len_prefixed_str(os_name)?;
    w.push_u32_be(pid);
    w.push_len_prefixed_str(cwd)?;
    Ok(w.into_vec())
}

/// Builds Windows `PATHEXT` candidate filenames (or `[name]` on Unix / when `name` already has an extension).
pub(crate) fn which_candidate_names(
    binary_name: &str,
    pathext_opt: Option<&str>,
    is_windows: bool,
) -> Vec<String> {
    if !is_windows {
        return vec![binary_name.to_owned()];
    }
    let mut out = vec![binary_name.to_owned()];
    let pathext = pathext_opt.unwrap_or(".COM;.EXE;.BAT;.CMD");
    for ext in pathext.split(';') {
        let trimmed = ext.trim();
        if !trimmed.is_empty() {
            let dot_ext = if trimmed.starts_with('.') {
                trimmed.to_owned()
            } else {
                format!(".{trimmed}")
            };
            out.push(format!("{binary_name}{dot_ext}"));
        }
    }
    out
}

#[cfg(not(any(miri, kani)))]
mod os_impl {
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    struct PipeBuffer {
        data: VecDeque<u8>,
        eof: bool,
    }

    impl PipeBuffer {
        fn new(eof: bool) -> Self {
            Self {
                data: VecDeque::new(),
                eof,
            }
        }
    }

    struct ManagedChild {
        os_pid: u32,
        child: Mutex<Option<Child>>,
        cached_status: Mutex<Option<(u8, i32)>>,
        stdin: Mutex<Option<ChildStdin>>,
        stdout_buf: Arc<(Mutex<PipeBuffer>, Condvar)>,
        stderr_buf: Arc<(Mutex<PipeBuffer>, Condvar)>,
    }

    static NEXT_CHILD_ID: AtomicI64 = AtomicI64::new(1);
    static CHILDREN: OnceLock<Mutex<BTreeMap<i64, Arc<ManagedChild>>>> = OnceLock::new();

    fn child_table() -> &'static Mutex<BTreeMap<i64, Arc<ManagedChild>>> {
        CHILDREN.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    fn decode_exit_status(status: ExitStatus) -> (u8, i32) {
        if let Some(code) = status.code() {
            return (0u8, code);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return (1u8, sig);
            }
        }
        (0u8, -1)
    }

    fn build_stage_command(stage: &ParsedStageSpec) -> Command {
        let mut cmd = Command::new(&stage.program);
        cmd.args(&stage.args);
        if let Some(cwd) = &stage.cwd {
            cmd.current_dir(cwd);
        }
        if stage.clear_env {
            cmd.env_clear();
        }
        for k in &stage.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &stage.env_set {
            cmd.env(k, v);
        }
        cmd
    }

    fn spawn_pipe_reader<R: Read + Send + 'static>(
        mut reader: R,
        dest: Arc<(Mutex<PipeBuffer>, Condvar)>,
    ) {
        let _ = thread::Builder::new()
            .name("finch-proc-reader".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = dest.0.lock() {
                                guard.data.extend(&buf[..n]);
                                dest.1.notify_all();
                            } else {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Ok(mut guard) = dest.0.lock() {
                    guard.eof = true;
                    dest.1.notify_all();
                }
            });
    }

    fn spawn_vec_reader<R: Read + Send + 'static>(
        mut reader: R,
        dest: Arc<Mutex<Vec<u8>>>,
    ) -> Option<thread::JoinHandle<()>> {
        thread::Builder::new()
            .name("finch-proc-capture".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = dest.lock() {
                                guard.extend_from_slice(&buf[..n]);
                            } else {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok()
    }

    pub(super) fn run_spec(spec: ParsedProcessSpec) -> Result<Vec<u8>, (u8, String)> {
        let stage_count = spec.stages.len();
        let mut children: Vec<Child> = Vec::with_capacity(stage_count);
        let mut prev_stdout: Option<std::process::ChildStdout> = None;

        for (idx, stage) in spec.stages.iter().enumerate() {
            let is_first = idx == 0;
            let is_last = idx + 1 == stage_count;
            let mut cmd = build_stage_command(stage);

            if is_first {
                match spec.stdin_mode {
                    STDIN_MODE_NULL => {
                        cmd.stdin(Stdio::null());
                    }
                    STDIN_MODE_INHERIT => {
                        cmd.stdin(Stdio::inherit());
                    }
                    _ => {
                        cmd.stdin(Stdio::piped());
                    }
                }
            } else if let Some(out) = prev_stdout.take() {
                cmd.stdin(Stdio::from(out));
            } else {
                cmd.stdin(Stdio::null());
            }

            if !is_last {
                cmd.stdout(Stdio::piped());
                cmd.stderr(Stdio::null());
            } else {
                match spec.stdout_mode {
                    STDOUT_MODE_PIPED => {
                        cmd.stdout(Stdio::piped());
                    }
                    STDOUT_MODE_NULL => {
                        cmd.stdout(Stdio::null());
                    }
                    _ => {
                        cmd.stdout(Stdio::inherit());
                    }
                }
                match spec.stderr_mode {
                    STDERR_MODE_PIPED | STDERR_MODE_MERGE_TO_STDOUT => {
                        cmd.stderr(Stdio::piped());
                    }
                    STDERR_MODE_NULL => {
                        cmd.stderr(Stdio::null());
                    }
                    _ => {
                        cmd.stderr(Stdio::inherit());
                    }
                }
            }

            match cmd.spawn() {
                Ok(mut child) => {
                    if !is_last {
                        prev_stdout = child.stdout.take();
                    }
                    children.push(child);
                }
                Err(e) => {
                    for c in &mut children {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    return Err((map_io_error_kind_code(e.kind()), e.to_string()));
                }
            }
        }

        // Feed stdin asynchronously on stage 0 so large payloads never deadlock OS pipes.
        let stdin_handle = if spec.stdin_mode == STDIN_MODE_PIPED {
            if let Some(first) = children.first_mut() {
                if let Some(mut child_stdin) = first.stdin.take() {
                    let bytes = spec.stdin_bytes;
                    thread::Builder::new()
                        .name("finch-proc-stdin".to_owned())
                        .spawn(move || {
                            if !bytes.is_empty() {
                                let _ = child_stdin.write_all(&bytes);
                            }
                            let _ = child_stdin.flush();
                            drop(child_stdin);
                        })
                        .ok()
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let stdout_acc = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_acc = if spec.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT {
            Arc::clone(&stdout_acc)
        } else {
            Arc::new(Mutex::new(Vec::<u8>::new()))
        };

        let mut reader_handles = Vec::new();
        if let Some(last) = children.last_mut() {
            if let Some(out) = last.stdout.take()
                && let Some(h) = spawn_vec_reader(out, Arc::clone(&stdout_acc))
            {
                reader_handles.push(h);
            }
            if let Some(err) = last.stderr.take()
                && let Some(h) = spawn_vec_reader(err, Arc::clone(&stderr_acc))
            {
                reader_handles.push(h);
            }
        }

        let mut timed_out = false;
        let final_status: ExitStatus = if spec.timeout_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(spec.timeout_ms as u64);
            let mut got_status: Option<ExitStatus> = None;
            loop {
                if let Some(last) = children.last_mut() {
                    match last.try_wait() {
                        Ok(Some(st)) => {
                            got_status = Some(st);
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            for c in &mut children {
                                let _ = c.kill();
                                let _ = c.wait();
                            }
                            return Err((map_io_error_kind_code(e.kind()), e.to_string()));
                        }
                    }
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    for c in &mut children {
                        let _ = c.kill();
                    }
                    if let Some(last) = children.last_mut()
                        && let Ok(st) = last.wait()
                    {
                        got_status = Some(st);
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            match got_status {
                Some(st) => st,
                None => {
                    return Err((
                        PROC_ERR_IO,
                        "failed to collect child exit status".to_owned(),
                    ));
                }
            }
        } else if let Some(last) = children.last_mut() {
            match last.wait() {
                Ok(st) => st,
                Err(e) => {
                    for c in &mut children {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    return Err((map_io_error_kind_code(e.kind()), e.to_string()));
                }
            }
        } else {
            return Err((PROC_ERR_INVALID_INPUT, "empty pipeline".to_owned()));
        };

        // Reap all upstream pipeline stages cleanly so no zombies remain.
        let upstream_len = children.len().saturating_sub(1);
        for c in children.iter_mut().take(upstream_len) {
            if timed_out {
                let _ = c.kill();
            }
            let _ = c.wait();
        }

        if let Some(h) = stdin_handle {
            let _ = h.join();
        }
        for h in reader_handles {
            let _ = h.join();
        }

        let (term_kind, code_or_sig) = decode_exit_status(final_status);
        let stdout_bytes = stdout_acc.lock().map(|g| g.clone()).unwrap_or_default();
        let stderr_bytes = if spec.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT {
            Vec::new()
        } else {
            stderr_acc.lock().map(|g| g.clone()).unwrap_or_default()
        };

        encode_process_run_wire(
            term_kind,
            code_or_sig,
            timed_out,
            &stdout_bytes,
            &stderr_bytes,
        )
        .map_err(|msg| (PROC_ERR_IO, msg.to_owned()))
    }

    pub(super) fn spawn_spec(spec: ParsedProcessSpec) -> Result<Vec<u8>, (u8, String)> {
        let Some(stage) = spec.stages.first() else {
            return Err((
                PROC_ERR_INVALID_INPUT,
                "spawn requires exactly one command stage".to_owned(),
            ));
        };
        let mut cmd = build_stage_command(stage);
        match spec.stdin_mode {
            STDIN_MODE_NULL => {
                cmd.stdin(Stdio::null());
            }
            STDIN_MODE_INHERIT => {
                cmd.stdin(Stdio::inherit());
            }
            _ => {
                cmd.stdin(Stdio::piped());
            }
        }
        match spec.stdout_mode {
            STDOUT_MODE_PIPED => {
                cmd.stdout(Stdio::piped());
            }
            STDOUT_MODE_NULL => {
                cmd.stdout(Stdio::null());
            }
            _ => {
                cmd.stdout(Stdio::inherit());
            }
        }
        match spec.stderr_mode {
            STDERR_MODE_PIPED | STDERR_MODE_MERGE_TO_STDOUT => {
                cmd.stderr(Stdio::piped());
            }
            STDERR_MODE_NULL => {
                cmd.stderr(Stdio::null());
            }
            _ => {
                cmd.stderr(Stdio::inherit());
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| (map_io_error_kind_code(e.kind()), e.to_string()))?;
        let os_pid = child.id();
        let mut child_stdin = child.stdin.take();
        if !spec.stdin_bytes.is_empty()
            && let Some(stdin_ref) = child_stdin.as_mut()
        {
            let _ = stdin_ref.write_all(&spec.stdin_bytes);
            let _ = stdin_ref.flush();
        }

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_buf = Arc::new((
            Mutex::new(PipeBuffer::new(stdout_pipe.is_none())),
            Condvar::new(),
        ));
        let stderr_buf = if spec.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT {
            Arc::new((Mutex::new(PipeBuffer::new(true)), Condvar::new()))
        } else {
            Arc::new((
                Mutex::new(PipeBuffer::new(stderr_pipe.is_none())),
                Condvar::new(),
            ))
        };

        if let Some(out) = stdout_pipe {
            spawn_pipe_reader(out, Arc::clone(&stdout_buf));
        }
        if let Some(err) = stderr_pipe {
            if spec.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT {
                spawn_pipe_reader(err, Arc::clone(&stdout_buf));
            } else {
                spawn_pipe_reader(err, Arc::clone(&stderr_buf));
            }
        }

        let managed = Arc::new(ManagedChild {
            os_pid,
            child: Mutex::new(Some(child)),
            cached_status: Mutex::new(None),
            stdin: Mutex::new(child_stdin),
            stdout_buf,
            stderr_buf,
        });

        let child_id = NEXT_CHILD_ID.fetch_add(1, Ordering::Relaxed);
        let Ok(mut table) = child_table().lock() else {
            return Err((PROC_ERR_IO, "process child table poisoned".to_owned()));
        };
        table.insert(child_id, managed);
        Ok(encode_process_spawn_wire(child_id, os_pid))
    }

    fn read_pipe_bytes(
        pipe: &(Mutex<PipeBuffer>, Condvar),
        max_bytes: usize,
    ) -> Result<Vec<u8>, (u8, String)> {
        let Ok(mut guard) = pipe.0.lock() else {
            return Err((PROC_ERR_IO, "pipe buffer mutex poisoned".to_owned()));
        };
        while guard.data.is_empty() && !guard.eof {
            match pipe.1.wait(guard) {
                Ok(g) => guard = g,
                Err(_) => return Err((PROC_ERR_IO, "pipe buffer condvar poisoned".to_owned())),
            }
        }
        let take = guard.data.len().min(max_bytes);
        let mut out = Vec::with_capacity(1 + take);
        let is_eof = take == 0 && guard.eof;
        out.push(WIRE_OK);
        out.push(u8::from(is_eof));
        for _ in 0..take {
            if let Some(b) = guard.data.pop_front() {
                out.push(b);
            }
        }
        Ok(out)
    }

    fn read_pipe_line(pipe: &(Mutex<PipeBuffer>, Condvar)) -> Result<Vec<u8>, (u8, String)> {
        let Ok(mut guard) = pipe.0.lock() else {
            return Err((PROC_ERR_IO, "pipe buffer mutex poisoned".to_owned()));
        };
        let newline_pos = loop {
            if let Some(pos) = guard.data.iter().position(|&b| b == b'\n') {
                break Some(pos);
            }
            if guard.eof {
                break None;
            }
            match pipe.1.wait(guard) {
                Ok(g) => guard = g,
                Err(_) => return Err((PROC_ERR_IO, "pipe buffer condvar poisoned".to_owned())),
            }
        };

        let mut line = Vec::new();
        match newline_pos {
            Some(pos) => {
                for _ in 0..pos {
                    if let Some(b) = guard.data.pop_front() {
                        line.push(b);
                    }
                }
                let _ = guard.data.pop_front(); // consume '\n'
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let mut out = Vec::with_capacity(2 + line.len());
                out.push(WIRE_OK);
                out.push(1u8);
                out.extend_from_slice(&line);
                Ok(out)
            }
            None => {
                if guard.data.is_empty() {
                    Ok(vec![WIRE_OK, 0u8])
                } else {
                    while let Some(b) = guard.data.pop_front() {
                        line.push(b);
                    }
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    let mut out = Vec::with_capacity(2 + line.len());
                    out.push(WIRE_OK);
                    out.push(1u8);
                    out.extend_from_slice(&line);
                    Ok(out)
                }
            }
        }
    }

    fn try_wait_managed(m: &ManagedChild) -> Result<Option<(u8, i32)>, (u8, String)> {
        if let Ok(cached) = m.cached_status.lock()
            && let Some(st) = *cached
        {
            return Ok(Some(st));
        }
        let Ok(mut guard) = m.child.lock() else {
            return Err((PROC_ERR_IO, "child handle mutex poisoned".to_owned()));
        };
        let Some(child) = guard.as_mut() else {
            return Ok(Some((0, 0)));
        };
        match child.try_wait() {
            Ok(Some(st)) => {
                let decoded = decode_exit_status(st);
                if let Ok(mut cached) = m.cached_status.lock() {
                    *cached = Some(decoded);
                }
                Ok(Some(decoded))
            }
            Ok(None) => Ok(None),
            Err(e) => Err((map_io_error_kind_code(e.kind()), e.to_string())),
        }
    }

    pub(super) fn child_io(
        child_id: i64,
        op: i64,
        data: &[u8],
        param: i64,
    ) -> Result<Vec<u8>, (u8, String)> {
        if op == 10 {
            let removed = child_table()
                .lock()
                .ok()
                .and_then(|mut t| t.remove(&child_id));
            if let Some(m) = removed {
                if let Ok(mut stdin_g) = m.stdin.lock() {
                    let _ = stdin_g.take();
                }
                if let Ok(mut child_g) = m.child.lock()
                    && let Some(mut child) = child_g.take()
                {
                    let already_done = matches!(child.try_wait(), Ok(Some(_)));
                    if !already_done {
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                }
            }
            return Ok(vec![WIRE_OK]);
        }

        let managed = {
            let Ok(table) = child_table().lock() else {
                return Err((PROC_ERR_IO, "process child table poisoned".to_owned()));
            };
            match table.get(&child_id) {
                Some(m) => Arc::clone(m),
                None => return Err((PROC_ERR_CLOSED, "unknown or freed child handle".to_owned())),
            }
        };

        match op {
            1 => {
                // write_stdin
                let Ok(mut stdin_g) = managed.stdin.lock() else {
                    return Err((PROC_ERR_IO, "child stdin mutex poisoned".to_owned()));
                };
                let Some(stdin) = stdin_g.as_mut() else {
                    return Err((PROC_ERR_CLOSED, "child stdin is closed".to_owned()));
                };
                stdin
                    .write_all(data)
                    .map_err(|e| (map_io_error_kind_code(e.kind()), e.to_string()))?;
                stdin
                    .flush()
                    .map_err(|e| (map_io_error_kind_code(e.kind()), e.to_string()))?;
                Ok(vec![WIRE_OK])
            }
            2 => {
                // close_stdin
                if let Ok(mut stdin_g) = managed.stdin.lock() {
                    let _ = stdin_g.take();
                }
                Ok(vec![WIRE_OK])
            }
            3 => read_pipe_bytes(&managed.stdout_buf, clamp_pipe_read_max(param)),
            4 => read_pipe_line(&managed.stdout_buf),
            5 => read_pipe_bytes(&managed.stderr_buf, clamp_pipe_read_max(param)),
            6 => read_pipe_line(&managed.stderr_buf),
            7 => match try_wait_managed(&managed)? {
                Some((kind, code)) => Ok(encode_process_wait_wire(1, kind, code)),
                None => Ok(encode_process_wait_wire(0, 0, 0)),
            },
            8 => {
                // wait(timeout_ms = param)
                if let Some((kind, code)) = try_wait_managed(&managed)? {
                    return Ok(encode_process_wait_wire(0, kind, code));
                }
                if param <= 0 {
                    let Ok(mut guard) = managed.child.lock() else {
                        return Err((PROC_ERR_IO, "child handle mutex poisoned".to_owned()));
                    };
                    let Some(child) = guard.as_mut() else {
                        return Ok(encode_process_wait_wire(0, 0, 0));
                    };
                    let st = child
                        .wait()
                        .map_err(|e| (map_io_error_kind_code(e.kind()), e.to_string()))?;
                    let (kind, code) = decode_exit_status(st);
                    if let Ok(mut cached) = managed.cached_status.lock() {
                        *cached = Some((kind, code));
                    }
                    Ok(encode_process_wait_wire(0, kind, code))
                } else {
                    let deadline = Instant::now() + Duration::from_millis(param as u64);
                    loop {
                        if let Some((kind, code)) = try_wait_managed(&managed)? {
                            return Ok(encode_process_wait_wire(0, kind, code));
                        }
                        if Instant::now() >= deadline {
                            return Ok(encode_process_wait_wire(1, 0, 0));
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            9 => {
                // terminate(graceful = param)
                if try_wait_managed(&managed)?.is_some() {
                    return Ok(vec![WIRE_OK]);
                }
                #[cfg(unix)]
                if param == 1 {
                    let pid = managed.os_pid as libc::pid_t;
                    if pid > 0 {
                        // SAFETY: `pid` is a positive live child OS PID owned by this process.
                        // KANI: proof_batt_sys_process_wire_and_validation
                        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
                        if rc == 0 {
                            return Ok(vec![WIRE_OK]);
                        }
                    }
                }
                let Ok(mut guard) = managed.child.lock() else {
                    return Err((PROC_ERR_IO, "child handle mutex poisoned".to_owned()));
                };
                if let Some(child) = guard.as_mut() {
                    let _ = child.kill();
                }
                Ok(vec![WIRE_OK])
            }
            _ => Err((PROC_ERR_INVALID_INPUT, "unknown child_io op".to_owned())),
        }
    }

    fn is_executable_file(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o111) != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    fn resolve_which(binary_name: &str) -> Option<String> {
        if binary_name.is_empty() {
            return None;
        }
        let is_win = cfg!(windows);
        let pathext_var = std::env::var("PATHEXT").ok();
        let candidates = which_candidate_names(binary_name, pathext_var.as_deref(), is_win);
        if binary_name.contains('/') || binary_name.contains('\\') {
            for cand in candidates {
                let p = PathBuf::from(&cand);
                if is_executable_file(&p) {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
            return None;
        }
        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            for cand in &candidates {
                let full = dir.join(cand);
                if is_executable_file(&full) {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }
        None
    }

    pub(super) fn env_op(op: i64, key: &str) -> Result<Vec<u8>, (u8, String)> {
        match op {
            0 => {
                let os_name = std::env::consts::OS;
                let pid = std::process::id();
                let cwd = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                encode_host_info_wire(os_name, pid, &cwd).map_err(|e| (PROC_ERR_IO, e.to_owned()))
            }
            1 => {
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
            2 => {
                let vars: Vec<(String, String)> = std::env::vars().collect();
                let mut w = WireWriter::with_capacity(64);
                w.push_u8(WIRE_OK);
                let count = u32::try_from(vars.len())
                    .map_err(|_| (PROC_ERR_IO, "env count exceeds u32".to_owned()))?;
                w.push_u32_be(count);
                for (k, v) in vars {
                    w.push_len_prefixed_str(&k)
                        .map_err(|e| (PROC_ERR_IO, e.to_owned()))?;
                    w.push_len_prefixed_str(&v)
                        .map_err(|e| (PROC_ERR_IO, e.to_owned()))?;
                }
                Ok(w.into_vec())
            }
            3 => {
                let args: Vec<String> = std::env::args().collect();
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
            4 => {
                validate_no_nul(key).map_err(|e| (PROC_ERR_INVALID_INPUT, e.to_owned()))?;
                match resolve_which(key) {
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
            _ => Err((PROC_ERR_INVALID_INPUT, "unknown process env_op".to_owned())),
        }
    }
}

/// Runs a single command or native multi-stage pipeline with optional timeout,
/// stdin payload, and stdout/stderr capture or merging.
///
/// # Safety
/// `spec_wire` must be null or a valid live Finch `[UInt8]` `BufferHeader`.
// KANI: proof_batt_sys_process_wire_and_validation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_batt_process_run(spec_wire: *const ObjHeader) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `spec_wire` is null or a live Finch `BufferHeader`.
    // KANI: proof_batt_sys_process_wire_and_validation
    let wire = unsafe { read_bytes_handle(spec_wire) };
    let spec = match parse_process_spec_wire(&wire) {
        Ok(s) => s,
        Err((code, msg)) => return alloc_err_wire(code, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        let result = {
            let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
            os_impl::run_spec(spec)
        };
        match result {
            Ok(bytes) => alloc_ok_wire(&bytes[1..]),
            Err((code, msg)) => alloc_err_wire(code, &msg),
        }
    }
    #[cfg(any(miri, kani))]
    {
        let _ = spec;
        alloc_err_wire(PROC_ERR_IO, "process execution unavailable under miri/kani")
    }
}

/// Spawns an interactive child process with piped stdio reader threads.
///
/// # Safety
/// `spec_wire` must be null or a valid live Finch `[UInt8]` `BufferHeader`.
// KANI: proof_batt_sys_process_wire_and_validation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_batt_process_spawn(spec_wire: *const ObjHeader) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `spec_wire` is null or a live Finch `BufferHeader`.
    // KANI: proof_batt_sys_process_wire_and_validation
    let wire = unsafe { read_bytes_handle(spec_wire) };
    let spec = match parse_process_spec_wire(&wire) {
        Ok(s) => s,
        Err((code, msg)) => return alloc_err_wire(code, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        match os_impl::spawn_spec(spec) {
            Ok(bytes) => alloc_ok_wire(&bytes[1..]),
            Err((code, msg)) => alloc_err_wire(code, &msg),
        }
    }
    #[cfg(any(miri, kani))]
    {
        let _ = spec;
        alloc_err_wire(PROC_ERR_IO, "process spawn unavailable under miri/kani")
    }
}

/// Executes an interactive I/O, wait, terminate, or reap operation on a spawned child handle.
///
/// # Safety
/// `data` must be null or a valid live Finch `[UInt8]` `BufferHeader`.
// KANI: proof_batt_sys_process_wire_and_validation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_batt_process_child_io(
    child_id: i64,
    op: i64,
    data: *const ObjHeader,
    param: i64,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `data` is null or a live Finch `BufferHeader`.
    // KANI: proof_batt_sys_process_wire_and_validation
    let payload = unsafe { read_bytes_handle(data) };
    #[cfg(not(any(miri, kani)))]
    {
        let result = {
            let _foreign = matches!(op, 1 | 3..=6 | 8 | 10)
                .then(crate::sched::worker::WorkerForeignGuard::enter);
            os_impl::child_io(child_id, op, &payload, param)
        };
        match result {
            Ok(bytes) => alloc_ok_wire(&bytes[1..]),
            Err((code, msg)) => alloc_err_wire(code, &msg),
        }
    }
    #[cfg(any(miri, kani))]
    {
        let _ = (child_id, op, payload, param);
        if op == 10 {
            return alloc_ok_wire(&[]);
        }
        alloc_err_wire(PROC_ERR_CLOSED, "child handle unavailable under miri/kani")
    }
}

/// Queries host OS/PID/CWD (`op=0`), env var (`op=1`), all env vars (`op=2`),
/// CLI args (`op=3`), or cross-platform `which` (`op=4`).
///
/// # Safety
/// `key` must be null or a valid live Finch `String` `BufferHeader`.
// KANI: proof_batt_sys_process_wire_and_validation
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_batt_process_env_op(op: i64, key: *const ObjHeader) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `key` is null or a live Finch `BufferHeader`.
    // KANI: proof_batt_sys_process_wire_and_validation
    let key_str = match unsafe { read_string_handle(key) } {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(PROC_ERR_INVALID_INPUT, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        match os_impl::env_op(op, &key_str) {
            Ok(bytes) => alloc_ok_wire(&bytes[1..]),
            Err((code, msg)) => alloc_err_wire(code, &msg),
        }
    }
    #[cfg(any(miri, kani))]
    {
        let _ = (op, key_str);
        alloc_err_wire(PROC_ERR_IO, "env_op unavailable under miri/kani")
    }
}
