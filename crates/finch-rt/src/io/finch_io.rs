//! High-level Finch C ABI wrappers for `Listener`, `Socket`, `File`, and `Reader`
//! backed by the real `kqueue`-based [`Listener`], [`Socket`], [`File`], and [`FileReader`].
//!
//! Fallible wrappers use a uniform status convention:
//! - `-1`: `.ok(val)` — 64-bit ok value written into `*out_ok` (handle pointer, `String`, `Array<UInt8>`, `i64`, or `0` for `Void`)
//! - `-2`: task cancelled (`CallStatus::Cancel`)
//! - `0`: `IOError.closed`
//! - `1`: `IOError.unsupported`
//! - `2`: `IOError.notFound`
//! - `3`: `IOError.other(msg)` — newly owned Finch `String` handle written into `*out_err_msg`

use super::dial;

use crate::arc::rt_handle::{destroy_boxed, handle_desc, handle_ref, new_handle};
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc};
use std::sync::Mutex;

use crate::batteries::wire::alloc_u8_array;
use crate::collections::string::string_from_str as alloc_finch_string;
use crate::ffi::{Input, read_finch_string, write_out_slot};
use crate::io::file::{File, FileReader};
use crate::io::socket::{IoError, Listener, Socket};

// Each handle owns a native value. Explicit close is observable through
// all aliases and consumes no claim. Final ARC release drops the wrapper
// and closes any descriptor still open.
static LISTENER: TypeDesc = handle_desc(0x4649_4E43_494F_0001, destroy_boxed::<Listener>);
static SOCKET: TypeDesc = handle_desc(0x4649_4E43_494F_0002, destroy_boxed::<Socket>);
static FILE: TypeDesc = handle_desc(0x4649_4E43_494F_0003, destroy_boxed::<File>);
type ReaderSlot = Mutex<Option<FileReader>>;
static READER: TypeDesc = handle_desc(0x4649_4E43_494F_0004, destroy_boxed::<ReaderSlot>);

/// Readers are task-local. Transfer the cursor temporarily to this stack
/// so no lock or mutable borrow into the handle spans a suspension.
fn with_reader<T>(
    slot: &ReaderSlot,
    read: impl FnOnce(&mut FileReader) -> Result<T, IoError>,
) -> Result<T, IoError> {
    let mut reader = slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or(IoError::WouldBlock)?;
    let result = read(&mut reader);
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader);
    result
}

pub(crate) const STATUS_OK: i32 = -1;
pub(crate) const STATUS_CANCEL: i32 = -2;
pub(crate) const IOERR_CLOSED: i32 = 0;
pub(crate) const IOERR_UNSUPPORTED: i32 = 1;
pub(crate) const IOERR_NOT_FOUND: i32 = 2;
pub(crate) const IOERR_OTHER: i32 = 3;

/// Pure status-code classifier for `IoError` used by `encode_io_err`.
pub(crate) const fn io_error_status_code(err: IoError) -> i32 {
    match err {
        IoError::Cancelled => STATUS_CANCEL,
        IoError::Closed => IOERR_CLOSED,
        IoError::Unsupported => IOERR_UNSUPPORTED,
        IoError::Os(libc::ENOENT) => IOERR_NOT_FOUND,
        _ => IOERR_OTHER,
    }
}

/// Clamps signed Finch `max_bytes` into a non-negative allocation length.
pub(crate) const fn clamp_finch_io_cap(max_bytes: i64) -> usize {
    if max_bytes <= 0 {
        0
    } else {
        max_bytes as usize
    }
}

pub(crate) fn alloc_finch_u8_array(bytes: &[u8]) -> *mut BufferHeader {
    alloc_u8_array(bytes).cast()
}

/// Encodes an [`IoError`] into the Finch `IOError` status code and optional message string.
///
/// # Safety
/// If `out_err_msg` is non-null, it must point to writable aligned `*mut BufferHeader` storage.
// KANI: proof_finch_io_string_and_error_encoding
pub(crate) unsafe fn encode_io_err(err: IoError, out_err_msg: *mut *mut BufferHeader) -> i32 {
    let code = io_error_status_code(err);
    if code == IOERR_OTHER && !out_err_msg.is_null() {
        let msg = alloc_finch_string(&format!("{err:?}"));
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_finch_io_string_and_error_encoding
        unsafe { *out_err_msg = msg };
    }
    code
}

/// Binds a non-blocking `kqueue`-backed TCP `Listener` to `addr` (`"127.0.0.1:0"` etc.).
///
/// # Safety
/// - `addr` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_bind(
    addr: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: Caller guarantees `addr` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let addr_str = unsafe { read_finch_string(addr) };
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    let sock_addr = match dial::bind_target(&addr_str) {
        Ok(a) => a,
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
    };
    match Listener::bind(sock_addr) {
        Ok(listener) => {
            let raw = new_handle(&LISTENER, listener) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Accepts one incoming TCP connection on `listener`, parking cooperatively on `kqueue`.
///
/// # Safety
/// - `listener` must be a live handle returned by `rt_finch_listener_bind`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_accept(
    listener: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if listener.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(listener_ref) = (unsafe { handle_ref::<Listener>(listener, &LISTENER) }) else {
        return IOERR_CLOSED;
    };
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    match listener_ref.accept() {
        Ok(sock) => {
            let raw = new_handle(&SOCKET, sock) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Returns the bound local TCP port of `listener`.
///
/// # Safety
/// `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_local_port(listener: *mut ObjHeader) -> i64 {
    if listener.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(listener_ref) = (unsafe { handle_ref::<Listener>(listener, &LISTENER) }) else {
        return 0;
    };
    i64::from(listener_ref.local_port())
}

/// Closes `listener` idempotently without parking (exit-action safe).
///
/// # Safety
/// `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_close(listener: *mut ObjHeader) {
    if listener.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(listener_ref) = (unsafe { handle_ref::<Listener>(listener, &LISTENER) }) else {
        return;
    };
    listener_ref.close();
}

/// Connects a non-blocking `kqueue`-backed TCP `Socket` to `addr`.
///
/// # Safety
/// - `addr` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_connect(
    addr: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: Caller guarantees `addr` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let addr_str = unsafe { read_finch_string(addr) };
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    // SAFETY: Both output slots have the required ABI layout.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    unsafe { connect_result(dial::connect_text(&addr_str), out_ok, out_err_msg) }
}

/// Connect to a host using a single timeout across lookup and TCP attempts.
///
/// # Safety
/// Host is a live Finch String, and the two optional outputs are writable, disjoint slots.
// SAFETY: The typed Finch ABI supplies the input buffer and output slots.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_connect_host(
    host: *const BufferHeader,
    port: i64,
    timeout_ms: i64,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    // SAFETY: The caller owns a live immutable host buffer for this call.
    // KANI: proof_finch_io_string_and_error_encoding
    let name = unsafe { read_finch_string(host) };
    let result = dial::connect_host(&name, port, timeout_ms);
    // SAFETY: Both output slots have the required ABI layout.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    unsafe { connect_result(result, out_ok, out_err_msg) }
}

/// # Safety
/// out_ok is writable. A non-null error slot is disjoint and writable.
// SAFETY: The caller has checked both slots before connecting.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
unsafe fn connect_result(
    result: Result<Socket, IoError>,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    match result {
        Ok(sock) => {
            let raw = new_handle(&SOCKET, sock) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Read a numeric peer endpoint for Socket.peerAddress().
///
/// # Safety
/// Non-null pointers are a live Finch socket and two disjoint writable slots.
// SAFETY: The caller retains a socket claim through this call.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_peer_endpoint(
    sock: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() || out_ok.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: The caller supplies a live handle, checked non-null.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(socket) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    match socket.peer_addr() {
        Ok(address) => {
            let text = alloc_finch_string(&address.to_string());
            // SAFETY: The slot is writable and receives ownership of the string.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, text as u64) };
            STATUS_OK
        }
        // SAFETY: The error slot is nullable or writable.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads up to `max_bytes` bytes from `sock`, returning a Finch `Array<UInt8>`.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read(
    sock: *mut ObjHeader,
    max_bytes: i64,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    let cap = clamp_finch_io_cap(max_bytes);
    if cap == 0 {
        // SAFETY: Caller guarantees `out_ok` is writable when non-null.
        // KANI: proof_finch_io_string_and_error_encoding
        unsafe { write_out_slot(out_ok, EMPTY_BUFFER_HANDLE as u64) };
        return STATUS_OK;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    let mut buf = vec![0u8; cap];
    match sock_ref.read(&mut buf) {
        Ok(n) => {
            let arr = alloc_finch_u8_array(&buf[..n]);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, arr as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads one byte from `sock`, returning its unsigned value as `i64`.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read_byte(
    sock: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    match sock_ref.read_byte() {
        Ok(b) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, u64::from(b)) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Read a UTF-8 line without LF or CRLF. Keep a final lone CR at EOF.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read_line(
    sock: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    let mut bytes = Vec::new();
    loop {
        match sock_ref.read_byte() {
            Ok(b'\n') => {
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
                break;
            }
            Ok(b) => bytes.push(b),
            Err(IoError::Closed) if !bytes.is_empty() => break,
            // SAFETY: `out_err_msg` validity guaranteed by caller.
            // KANI: proof_finch_io_string_and_error_encoding
            Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
        }
    }
    match String::from_utf8(bytes) {
        Ok(line) => {
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, s as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(_) => unsafe { encode_io_err(IoError::InvalidInput, out_err_msg) },
    }
}

/// Writes all UTF-8 bytes of `text` to `sock`.
///
/// # Safety
/// - `sock` must be null or a live `Socket` handle.
/// - `text` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_write_all(
    sock: *mut ObjHeader,
    text: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    // SAFETY: Caller guarantees `text` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let s = unsafe { read_finch_string(text) };
    match sock_ref.write_all(s.as_bytes()) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, 0) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Writes all raw bytes of `bytes` (`[UInt8]` or `String`) to `sock`.
///
/// # Safety
/// - `sock` must be null or a live `Socket` handle.
/// - `bytes` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_write_bytes(
    sock: *mut ObjHeader,
    bytes: *const finch_abi::ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return IOERR_CLOSED;
    };
    // SAFETY: The caller keeps this byte buffer immutable until the write returns.
    // KANI: proof_battery_input_adapter
    let slice = unsafe { Input::from_slot(&bytes) }.bytes();
    match sock_ref.write_all(slice) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, 0) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Closes `sock` idempotently without parking (exit-action safe).
///
/// # Safety
/// `sock` must be null or a live `Socket` handle.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_close(sock: *mut ObjHeader) {
    if sock.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(sock_ref) = (unsafe { handle_ref::<Socket>(sock, &SOCKET) }) else {
        return;
    };
    sock_ref.close();
}

/// Opens a file at `path` (tries `O_RDWR`, falling back to `O_RDONLY` on read-only files).
///
/// # Safety
/// - `path` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_open(
    path: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: Caller guarantees `path` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let path_str = unsafe { read_finch_string(path) };
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    let res = match File::open(&path_str, libc::O_RDWR, 0o644) {
        Ok(f) => Ok(f),
        Err(IoError::Os(libc::EACCES | libc::EROFS)) => File::open(&path_str, libc::O_RDONLY, 0),
        Err(e) => Err(e),
    };
    // SAFETY: Caller supplied the writable output slots.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    unsafe { open_result(res, out_ok, out_err_msg) }
}

/// Open a file without ever requesting write access.
///
/// # Safety
/// The path is null or a live string and outputs are writable and disjoint.
// SAFETY: The typed Finch ABI supplies buffers valid for this call.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_open_read_only(
    path: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    // SAFETY: Path is null or points to a live Finch string.
    // KANI: proof_finch_io_string_and_error_encoding
    let name = unsafe { read_finch_string(path) };
    let result = File::open(&name, libc::O_RDONLY, 0);
    // SAFETY: Caller supplied the writable output slots.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    unsafe { open_result(result, out_ok, out_err_msg) }
}

/// # Safety
/// Result slots are disjoint and writable. out_ok is non-null.
// SAFETY: Called only by validated file-opening adapters.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
unsafe fn open_result(
    res: Result<File, IoError>,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    match res {
        Ok(file) => {
            let raw = new_handle(&FILE, file) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads the next `\n`-terminated UTF-8 line from `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_read_line(
    file: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return IOERR_CLOSED;
    };
    match file_ref.read_line() {
        Ok(opt_line) => {
            let line = opt_line.unwrap_or_default();
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, s as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads all remaining UTF-8 bytes from `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_read_all(
    file: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return IOERR_CLOSED;
    };
    let mut all = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match file_ref.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => all.extend_from_slice(&chunk[..n]),
            // SAFETY: `out_err_msg` validity guaranteed by caller.
            // KANI: proof_finch_io_string_and_error_encoding
            Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
        }
    }
    match String::from_utf8(all) {
        Ok(content) => {
            let s = alloc_finch_string(&content);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, s as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(_) => unsafe { encode_io_err(IoError::InvalidInput, out_err_msg) },
    }
}

/// Writes all UTF-8 bytes of `text` to `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `text` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_write_all(
    file: *mut ObjHeader,
    text: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return IOERR_CLOSED;
    };
    // SAFETY: Caller guarantees `text` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let s = unsafe { read_finch_string(text) };
    match file_ref.write_all(s.as_bytes()) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, 0) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Writes all raw bytes of `bytes` (`[UInt8]` or `String`) to `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `bytes` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_write_bytes(
    file: *mut ObjHeader,
    bytes: *const finch_abi::ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return IOERR_CLOSED;
    };
    // SAFETY: The caller keeps this byte buffer immutable until the write returns.
    // KANI: proof_battery_input_adapter
    let slice = unsafe { Input::from_slot(&bytes) }.bytes();
    match file_ref.write_all(slice) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, 0) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Creates an independent positional [`FileReader`] cursor on `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_reader(
    file: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return IOERR_CLOSED;
    };
    if out_ok.is_null() {
        return IOERR_OTHER;
    }
    match file_ref.reader() {
        Ok(reader) => {
            let raw = new_handle(&READER, Mutex::new(Some(reader))) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Closes `file` idempotently without parking (exit-action safe).
///
/// # Safety
/// `file` must be null or a live `File` handle.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_close(file: *mut ObjHeader) {
    if file.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `file` is a live `File` ARC handle.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(file_ref) = (unsafe { handle_ref::<File>(file, &FILE) }) else {
        return;
    };
    file_ref.close();
}

/// Reads the next `\n`-terminated UTF-8 line from `reader` using its independent position.
///
/// # Safety
/// - `reader` must be null or a live `FileReader` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_reader_read_line(
    reader: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if reader.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `reader` is a live `FileReader` ARC handle (task-local).
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(reader_mut) = (unsafe { handle_ref::<ReaderSlot>(reader, &READER) }) else {
        return IOERR_CLOSED;
    };
    match with_reader(reader_mut, FileReader::read_line) {
        Ok(opt_line) => {
            let line = opt_line.unwrap_or_default();
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, s as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads up to `max_bytes` bytes from `reader`, returning a Finch `Array<UInt8>`.
///
/// # Safety
/// - `reader` must be null or a live `FileReader` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_reader_read_bytes(
    reader: *mut ObjHeader,
    max_bytes: i64,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if reader.is_null() {
        return IOERR_CLOSED;
    }
    let cap = clamp_finch_io_cap(max_bytes);
    if cap == 0 {
        // SAFETY: Caller guarantees `out_ok` is writable when non-null.
        // KANI: proof_finch_io_string_and_error_encoding
        unsafe { write_out_slot(out_ok, EMPTY_BUFFER_HANDLE as u64) };
        return STATUS_OK;
    }
    // SAFETY: Caller guarantees `reader` is a live `FileReader` ARC handle (task-local).
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let Some(reader_mut) = (unsafe { handle_ref::<ReaderSlot>(reader, &READER) }) else {
        return IOERR_CLOSED;
    };
    let mut buf = vec![0u8; cap];
    match with_reader(reader_mut, |r| r.read(&mut buf)) {
        Ok(n) => {
            let arr = alloc_finch_u8_array(&buf[..n]);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_slot(out_ok, arr as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}
