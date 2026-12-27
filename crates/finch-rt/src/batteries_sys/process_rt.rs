//! Cross-platform child process execution, native multi-stage piping,
//! interactive stdio streaming, and host environment / `which` C-ABI runtime
//! for Finch (`stdlib/process/process.finch`).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Input, NewBytes, buffer_export};
use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    WIRE_OK, WireReader, WireWriter, alloc_err_wire, validate_no_nul,
};

type WireResult = Result<Vec<u8>, Fault>;

#[cfg_attr(any(kani, miri), allow(dead_code))]
#[derive(Debug, Clone)]
enum Fault {
    System(u8, String),
    Launch(u32, u8, String),
    Timeout(i64),
    Limit(i64),
    Incomplete,
}

#[cfg_attr(any(kani, miri), allow(dead_code))]
impl Fault {
    fn invalid(message: &str) -> Self {
        Self::System(PROC_ERR_INVALID_INPUT, message.to_owned())
    }
    fn closed() -> Self {
        Self::System(PROC_ERR_CLOSED, String::new())
    }
    fn system(message: &str) -> Self {
        Self::System(PROC_ERR_IO, message.to_owned())
    }
    fn cancelled() -> Self {
        Self::system("task cancelled")
    }
    fn launch(index: usize, error: std::io::Error) -> Self {
        Self::Launch(
            index as u32,
            map_io_error_kind_code(error.kind()),
            error.to_string(),
        )
    }
    fn wire(self) -> Vec<u8> {
        let mut w = WireWriter::with_capacity(32);
        w.push_u8(0);
        match self {
            Self::System(code, msg) => {
                w.push_u8(code);
                w.push_bytes(msg.as_bytes());
            }
            Self::Launch(index, code, msg) => {
                w.push_u8(6);
                w.push_u32_be(index);
                w.push_u8(code);
                w.push_bytes(msg.as_bytes());
            }
            Self::Timeout(ms) => {
                w.push_u8(7);
                w.push_i64_be(ms);
            }
            Self::Limit(bytes) => {
                w.push_u8(8);
                w.push_i64_be(bytes);
            }
            Self::Incomplete => w.push_u8(9),
        }
        w.into_vec()
    }
}

impl From<(u8, String)> for Fault {
    fn from((code, detail): (u8, String)) -> Self {
        Self::System(code, detail)
    }
}

impl From<std::io::ErrorKind> for Fault {
    fn from(kind: std::io::ErrorKind) -> Self {
        std::io::Error::from(kind).into()
    }
}

impl From<std::io::Error> for Fault {
    fn from(error: std::io::Error) -> Self {
        Self::System(map_io_error_kind_code(error.kind()), error.to_string())
    }
}

/// Return the new total only if this read fits without overflow.
pub(crate) fn charge(used: usize, count: usize, limit: usize) -> Option<usize> {
    used.checked_add(count).filter(|n| *n <= limit)
}

/// Isolate the one file action not exposed by nix. The function pointer
/// lets the harness test the real pointer and errno handoff without a fork.
///
/// # Safety
/// actions must point to the live, exclusively borrowed action object
/// expected by append. append may access the C string only during the call.
// SAFETY: Only the launch binding and the bounded harness supply this operation.
// KANI: proof_spawn_directory_action
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) unsafe fn directory_action(
    actions: *mut libc::posix_spawn_file_actions_t,
    path: &std::ffi::CStr,
    append: unsafe extern "C" fn(
        *mut libc::posix_spawn_file_actions_t,
        *const libc::c_char,
    ) -> libc::c_int,
) -> Result<(), i32> {
    if actions.is_null() || path.to_bytes().is_empty() {
        return Err(libc::EINVAL);
    }
    // SAFETY: exclusive object and live C string as required by this function.
    // KANI: proof_spawn_directory_action
    let code = unsafe { append(actions, path.as_ptr()) };
    if code == 0 { Ok(()) } else { Err(code) }
}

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
pub const STDIN_MODE_INTERACTIVE: u8 = 3;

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
    pub stderr_mode: u8,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub clear_env: bool,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// Complete parsed specification for `rt_process_run` / `rt_process_spawn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedProcessSpec {
    pub timeout_ms: i64,
    pub max_output_bytes: i64,
    pub stdin_mode: u8,
    pub stdin_bytes: Vec<u8>,
    pub stdout_mode: u8,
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
    let version = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if version != 1 {
        return Err((PROC_ERR_INVALID_INPUT, "unsupported process wire version"));
    }
    let stage_count = r.read_u32_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))? as usize;
    if stage_count == 0 || stage_count > MAX_PIPELINE_STAGES {
        return Err((
            PROC_ERR_INVALID_INPUT,
            "pipeline stage count must be in 1..=64",
        ));
    }
    let timeout_ms = r.read_i64_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    let max_output_bytes = r.read_i64_be().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if timeout_ms < 0 || max_output_bytes < 0 {
        return Err((PROC_ERR_INVALID_INPUT, "negative deadline or output limit"));
    }
    let stdin_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if stdin_mode > STDIN_MODE_INTERACTIVE {
        return Err((PROC_ERR_INVALID_INPUT, "invalid stdin mode"));
    }
    let stdin_bytes = r
        .read_len_prefixed_bytes()
        .map_err(|e| (PROC_ERR_INVALID_INPUT, e))?
        .to_vec();
    if stdin_mode != STDIN_MODE_PIPED && !stdin_bytes.is_empty() {
        return Err((
            PROC_ERR_INVALID_INPUT,
            "input supplied without finite stdin",
        ));
    }
    let stdout_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
    if stdout_mode > STDOUT_MODE_INHERIT {
        return Err((PROC_ERR_INVALID_INPUT, "invalid stdout mode"));
    }
    let mut stages = Vec::with_capacity(stage_count);
    for index in 0..stage_count {
        let stderr_mode = r.read_u8().map_err(|e| (PROC_ERR_INVALID_INPUT, e))?;
        if stderr_mode > STDERR_MODE_MERGE_TO_STDOUT
            || (stderr_mode == STDERR_MODE_MERGE_TO_STDOUT
                && (index + 1 != stage_count || stdout_mode != STDOUT_MODE_PIPED))
        {
            return Err((PROC_ERR_INVALID_INPUT, "invalid stage stderr mode"));
        }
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
            if dir.is_empty() {
                return Err((PROC_ERR_INVALID_INPUT, "empty working directory"));
            }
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
            if k.is_empty() || k.contains('=') {
                return Err((PROC_ERR_INVALID_INPUT, "invalid environment key"));
            }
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
            if k.is_empty() || k.contains('=') {
                return Err((PROC_ERR_INVALID_INPUT, "invalid environment key"));
            }
            env_remove.push(k.to_owned());
        }

        stages.push(ParsedStageSpec {
            stderr_mode,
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
        max_output_bytes,
        stages,
    })
}

/// Encodes `rt_process_spawn` wire response: `[1, child_id_i64_be, os_pid_u32_be]`.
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

/// Encodes host information as `[1, os_len_u32_be, ..os, pid_u32_be, cwd_len_u32_be, ..cwd]`.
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

#[cfg(all(test, not(any(miri, kani))))]
mod held_tests;
#[cfg(not(any(miri, kani)))]
mod launch;
#[cfg(not(any(miri, kani)))]
mod os_impl;
#[cfg(not(any(miri, kani)))]
mod owner;
#[cfg(all(target_os = "linux", not(any(miri, kani))))]
#[path = "process_rt/start_linux.rs"]
mod start;
#[cfg(all(target_os = "macos", not(any(miri, kani))))]
#[path = "process_rt/start_macos.rs"]
mod start;
#[cfg(not(any(miri, kani)))]
mod starting;
#[cfg(all(test, not(any(miri, kani))))]
pub(crate) mod tests;
#[cfg(not(any(miri, kani)))]
mod wait;

buffer_export! {
    /// Runs a single command or native multi-stage pipeline with optional timeout,
    /// stdin payload, and stdout/stderr capture or merging.
    #[builtin("process", Wait)]
    fn rt_process_run(spec_wire: raw_bytes) -> NewBytes => process_run;
}

fn process_run(spec_wire: Input<'_>) -> *mut ObjHeader {
    let spec = match parse_process_spec_wire(spec_wire.bytes()) {
        Ok(s) => s,
        Err((code, msg)) => return alloc_err_wire(code, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        encode(os_impl::run_spec(spec))
    }
    #[cfg(any(miri, kani))]
    {
        let _ = spec;
        alloc_err_wire(PROC_ERR_IO, "process execution unavailable under miri/kani")
    }
}

buffer_export! {
    /// Spawns an interactive child with bounded unread output.
    #[builtin("process", Blocking)]
    fn rt_process_spawn(spec_wire: raw_bytes) -> NewBytes => process_spawn;
}

fn process_spawn(spec_wire: Input<'_>) -> *mut ObjHeader {
    let spec = match parse_process_spec_wire(spec_wire.bytes()) {
        Ok(s) => s,
        Err((code, msg)) => return alloc_err_wire(code, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        encode(crate::sched::native::foreign(|| os_impl::spawn_spec(spec)))
    }
    #[cfg(any(miri, kani))]
    {
        let _ = spec;
        alloc_err_wire(PROC_ERR_IO, "process spawn unavailable under miri/kani")
    }
}

buffer_export! {
    /// Spawns an output stream with bounded per-pipe queues.
    #[builtin("process", Blocking)]
    fn rt_process_stream(spec_wire: raw_bytes) -> NewBytes => process_stream;
}

fn process_stream(spec_wire: Input<'_>) -> *mut ObjHeader {
    let spec = match parse_process_spec_wire(spec_wire.bytes()) {
        Ok(s) => s,
        Err((code, msg)) => return alloc_err_wire(code, msg),
    };
    #[cfg(not(any(miri, kani)))]
    {
        encode(crate::sched::native::foreign(|| os_impl::stream_spec(spec)))
    }
    #[cfg(any(miri, kani))]
    {
        let _ = spec;
        alloc_err_wire(PROC_ERR_IO, "process spawn unavailable under miri/kani")
    }
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_next_chunk(id: i64) -> NewBytes => process_next_chunk;
}
fn process_next_chunk(id: i64) -> *mut ObjHeader {
    encode(os_impl::next_chunk(id))
}

buffer_export! {
    #[builtin("process", Release)]
    fn rt_process_finish_child(id: i64) -> NewBytes => process_finish_child;
}
fn process_finish_child(id: i64) -> *mut ObjHeader {
    response(|| os_impl::finish_child(id))
}

#[cfg(any(miri, kani))]
mod os_impl {
    use super::*;

    macro_rules! unavailable {
        ($name:ident($($arg:ty),*) => $code:ident) => {
            pub(super) fn $name($(_: $arg),*) -> WireResult {
                Err(Fault::System($code,"process operation unavailable under Miri/Kani".to_owned()))
            }
        };
    }

    pub(super) fn dispose_child(_child_id: i64) {}

    unavailable!(next_chunk(i64) => PROC_ERR_CLOSED);
    unavailable!(finish_child(i64) => PROC_ERR_CLOSED);
    unavailable!(write_stdin(i64, &[u8]) => PROC_ERR_CLOSED);
    unavailable!(close_stdin(i64) => PROC_ERR_CLOSED);
    unavailable!(read_stdout(i64, i64) => PROC_ERR_CLOSED);
    unavailable!(read_stdout_line(i64) => PROC_ERR_CLOSED);
    unavailable!(read_stderr(i64, i64) => PROC_ERR_CLOSED);
    unavailable!(read_stderr_line(i64) => PROC_ERR_CLOSED);
    unavailable!(try_wait(i64) => PROC_ERR_CLOSED);
    unavailable!(wait(i64) => PROC_ERR_CLOSED);
    unavailable!(wait_timeout(i64, i64) => PROC_ERR_CLOSED);
    unavailable!(request_terminate(i64) => PROC_ERR_CLOSED);
    unavailable!(kill(i64) => PROC_ERR_CLOSED);
    unavailable!(host_info() => PROC_ERR_IO);
    unavailable!(env_var(Input<'_>) => PROC_ERR_IO);
    unavailable!(env_map() => PROC_ERR_IO);
    unavailable!(args() => PROC_ERR_IO);
    unavailable!(which(Input<'_>) => PROC_ERR_IO);
}

fn response(operation: impl FnOnce() -> WireResult) -> *mut ObjHeader {
    let result = {
        let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
        operation()
    };
    encode(result)
}

// A call that can park must stay in the scheduler's Running state until
// it switches. Never hold a WorkerForeignGuard across a green-thread wait.
fn encode(result: WireResult) -> *mut ObjHeader {
    crate::batteries_sys::wire_sys::alloc_u8_array_handle(&result.unwrap_or_else(Fault::wire))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_write_stdin(id: i64, data: bytes) -> NewBytes => write_stdin;
}

fn write_stdin(id: i64, data: &[u8]) -> *mut ObjHeader {
    encode(os_impl::write_stdin(id, data))
}

buffer_export! {
    #[builtin("process", Release)]
    fn rt_process_close_stdin(id: i64) -> NewBytes => close_stdin;
}

fn close_stdin(id: i64) -> *mut ObjHeader {
    response(|| os_impl::close_stdin(id))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_read_stdout(id: i64, limit: i64) -> NewBytes => read_stdout;
}

fn read_stdout(id: i64, limit: i64) -> *mut ObjHeader {
    encode(os_impl::read_stdout(id, limit))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_read_stdout_line(id: i64) -> NewBytes => read_stdout_line;
}

fn read_stdout_line(id: i64) -> *mut ObjHeader {
    encode(os_impl::read_stdout_line(id))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_read_stderr(id: i64, limit: i64) -> NewBytes => read_stderr;
}

fn read_stderr(id: i64, limit: i64) -> *mut ObjHeader {
    encode(os_impl::read_stderr(id, limit))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_read_stderr_line(id: i64) -> NewBytes => read_stderr_line;
}

fn read_stderr_line(id: i64) -> *mut ObjHeader {
    encode(os_impl::read_stderr_line(id))
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_try_wait(id: i64) -> NewBytes => try_wait;
}

fn try_wait(id: i64) -> *mut ObjHeader {
    response(|| os_impl::try_wait(id))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_wait(id: i64) -> NewBytes => wait;
}

fn wait(id: i64) -> *mut ObjHeader {
    encode(os_impl::wait(id))
}

buffer_export! {
    #[builtin("process", Wait)]
    fn rt_process_wait_timeout(id: i64, timeout_ms: i64) -> NewBytes => wait_timeout;
}

fn wait_timeout(id: i64, timeout_ms: i64) -> *mut ObjHeader {
    encode(os_impl::wait_timeout(id, timeout_ms))
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_request_terminate(id: i64) -> NewBytes => request_terminate;
}

fn request_terminate(id: i64) -> *mut ObjHeader {
    response(|| os_impl::request_terminate(id))
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_kill(id: i64) -> NewBytes => kill;
}

fn kill(id: i64) -> *mut ObjHeader {
    response(|| os_impl::kill(id))
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_host_info() -> NewBytes => host_info;
}

fn host_info() -> *mut ObjHeader {
    response(os_impl::host_info)
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_env_var(key: raw_text) -> NewBytes => env_var;
}

fn env_var(key: Input<'_>) -> *mut ObjHeader {
    response(|| os_impl::env_var(key))
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_env_map() -> NewBytes => env_map;
}

fn env_map() -> *mut ObjHeader {
    response(os_impl::env_map)
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_args() -> NewBytes => args;
}

fn args() -> *mut ObjHeader {
    response(os_impl::args)
}

buffer_export! {
    #[builtin("process", Blocking)]
    fn rt_process_which(key: raw_text) -> NewBytes => which;
}

fn which(key: Input<'_>) -> *mut ObjHeader {
    response(|| os_impl::which(key))
}

#[builtin("process", Cleanup)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_process_dispose_child(id: i64) -> i64 {
    os_impl::dispose_child(id);
    0
}
