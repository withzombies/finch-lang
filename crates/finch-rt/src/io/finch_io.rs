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

use std::net::{Ipv4Addr, SocketAddrV4};

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use crate::collections::array::{array_elem_ops_copy, rt_array_push};
use crate::collections::string::{rt_string_byte_len, rt_string_bytes_ptr, rt_string_from_utf8};
use crate::io::file::{File, FileReader};
use crate::io::socket::{IoError, Listener, Socket};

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

/// Writes `val` to `out_ok` when `out_ok` is non-null.
///
/// # Safety
/// If `out_ok` is non-null, it must point to writable aligned `u64` storage.
// KANI: proof_finch_io_string_and_error_encoding
pub(crate) unsafe fn write_out_u64(out_ok: *mut u64, val: u64) {
    if !out_ok.is_null() {
        // SAFETY: Caller guarantees `out_ok` is writable when non-null.
        // KANI: proof_finch_io_string_and_error_encoding
        unsafe { *out_ok = val };
    }
}

/// Reads a Finch `String` buffer handle into an owned Rust `String`.
///
/// # Safety
/// `handle` must be null or a valid live Finch `String` buffer header.
// KANI: proof_finch_io_string_and_error_encoding
pub(crate) unsafe fn read_finch_string(handle: *const BufferHeader) -> String {
    if handle.is_null() {
        return String::new();
    }
    // SAFETY: Caller guarantees `handle` is null or a valid live Finch `String` buffer.
    // KANI: proof_finch_io_string_and_error_encoding
    let len = unsafe { rt_string_byte_len(handle) };
    if len == 0 {
        return String::new();
    }
    // SAFETY: `handle` is valid and `len > 0` guarantees a valid byte slice.
    // KANI: proof_finch_io_string_and_error_encoding
    let ptr = unsafe { rt_string_bytes_ptr(handle) };
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Finch strings always store valid UTF-8 bytes of length `len` at non-null `ptr`.
    // KANI: proof_finch_io_string_and_error_encoding
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(slice).into_owned()
}

pub(crate) fn alloc_finch_string(s: &str) -> *mut BufferHeader {
    if s.is_empty() {
        return EMPTY_BUFFER_HANDLE;
    }
    let mut out = EMPTY_BUFFER_HANDLE;
    // SAFETY: `s.as_ptr()` is valid UTF-8 for `s.len()` bytes and `&mut out` is valid.
    // KANI: proof_finch_io_string_and_error_encoding
    let _ = unsafe { rt_string_from_utf8(s.as_ptr(), s.len(), &mut out) };
    out
}

pub(crate) fn alloc_finch_u8_array(bytes: &[u8]) -> *mut BufferHeader {
    let ops = array_elem_ops_copy::<u8>();
    let mut arr = EMPTY_BUFFER_HANDLE;
    for &b in bytes {
        // SAFETY: `&b` points to a valid `u8` matching `array_elem_ops_copy::<u8>()`.
        // KANI: proof_finch_io_string_and_error_encoding
        arr = unsafe { rt_array_push(arr, (&b as *const u8).cast::<u8>(), &ops) };
    }
    arr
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

pub(crate) fn parse_ipv4_addr(addr: &str) -> Result<SocketAddrV4, IoError> {
    if let Ok(parsed) = addr.parse::<SocketAddrV4>() {
        return Ok(parsed);
    }
    if let Some((host, port_str)) = addr.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        let ip = match host {
            "localhost" => Ipv4Addr::LOCALHOST,
            "" | "0.0.0.0" => Ipv4Addr::UNSPECIFIED,
            other => other
                .parse::<Ipv4Addr>()
                .map_err(|_| IoError::InvalidInput)?,
        };
        return Ok(SocketAddrV4::new(ip, port));
    }
    Err(IoError::InvalidInput)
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
    let sock_addr = match parse_ipv4_addr(&addr_str) {
        Ok(a) => a,
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
    };
    match Listener::bind_ipv4(sock_addr) {
        Ok(listener) => {
            let raw = Box::into_raw(Box::new(listener)) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, raw) };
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
    listener: *mut Listener,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if listener.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let listener_ref = unsafe { &*listener };
    match listener_ref.accept() {
        Ok(sock) => {
            let raw = Box::into_raw(Box::new(sock)) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, raw) };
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
pub unsafe extern "C" fn rt_finch_listener_local_port(listener: *mut Listener) -> i64 {
    if listener.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let listener_ref = unsafe { &*listener };
    i64::from(listener_ref.local_port())
}

/// Closes `listener` idempotently without parking (exit-action safe).
///
/// # Safety
/// `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_close(listener: *mut Listener) {
    if listener.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `listener` is a live `Listener` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let listener_ref = unsafe { &*listener };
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
    let sock_addr = match parse_ipv4_addr(&addr_str) {
        Ok(a) => a,
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
    };
    match Socket::connect_ipv4(sock_addr) {
        Ok(sock) => {
            let raw = Box::into_raw(Box::new(sock)) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, raw) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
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
    sock: *mut Socket,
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
        unsafe { write_out_u64(out_ok, EMPTY_BUFFER_HANDLE as u64) };
        return STATUS_OK;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
    let mut buf = vec![0u8; cap];
    match sock_ref.read(&mut buf) {
        Ok(n) => {
            let arr = alloc_finch_u8_array(&buf[..n]);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, arr as u64) };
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
    sock: *mut Socket,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
    match sock_ref.read_byte() {
        Ok(b) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, u64::from(b)) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}

/// Reads one `\n`-terminated UTF-8 line (excluding `\n`) from `sock`.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_finch_io_c_abi_null_and_zero_len_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read_line(
    sock: *mut Socket,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
    let mut bytes = Vec::new();
    loop {
        match sock_ref.read_byte() {
            Ok(b'\n') => break,
            Ok(b) => bytes.push(b),
            Err(IoError::Closed) if !bytes.is_empty() => break,
            // SAFETY: `out_err_msg` validity guaranteed by caller.
            // KANI: proof_finch_io_string_and_error_encoding
            Err(e) => return unsafe { encode_io_err(e, out_err_msg) },
        }
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    match String::from_utf8(bytes) {
        Ok(line) => {
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, s as u64) };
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
    sock: *mut Socket,
    text: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
    // SAFETY: Caller guarantees `text` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let s = unsafe { read_finch_string(text) };
    match sock_ref.write_all(s.as_bytes()) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, 0) };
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
    sock: *mut Socket,
    bytes: *const finch_abi::ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if sock.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
    // SAFETY: Caller guarantees `bytes` is null or a live Finch `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let slice = unsafe { crate::batteries::wire::read_bytes_obj(bytes) };
    match sock_ref.write_all(slice) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, 0) };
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
pub unsafe extern "C" fn rt_finch_socket_close(sock: *mut Socket) {
    if sock.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `sock` is a live `Socket` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let sock_ref = unsafe { &*sock };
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
    let res = match File::open(&path_str, libc::O_RDWR, 0o644) {
        Ok(f) => Ok(f),
        Err(IoError::Os(libc::EACCES | libc::EROFS)) => File::open(&path_str, libc::O_RDONLY, 0),
        Err(e) => Err(e),
    };
    match res {
        Ok(file) => {
            let raw = Box::into_raw(Box::new(file)) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, raw) };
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
    file: *mut File,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
    match file_ref.read_line() {
        Ok(opt_line) => {
            let line = opt_line.unwrap_or_default();
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, s as u64) };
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
    file: *mut File,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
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
            unsafe { write_out_u64(out_ok, s as u64) };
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
    file: *mut File,
    text: *const BufferHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
    // SAFETY: Caller guarantees `text` is a valid Finch `String` handle.
    // KANI: proof_finch_io_string_and_error_encoding
    let s = unsafe { read_finch_string(text) };
    match file_ref.write_all(s.as_bytes()) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, 0) };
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
    file: *mut File,
    bytes: *const finch_abi::ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
    // SAFETY: Caller guarantees `bytes` is null or a live Finch `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let slice = unsafe { crate::batteries::wire::read_bytes_obj(bytes) };
    match file_ref.write_all(slice) {
        Ok(()) => {
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, 0) };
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
    file: *mut File,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if file.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
    match file_ref.reader() {
        Ok(reader) => {
            let raw = Box::into_raw(Box::new(reader)) as u64;
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, raw) };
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
pub unsafe extern "C" fn rt_finch_file_close(file: *mut File) {
    if file.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `file` is a live `File` box pointer.
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let file_ref = unsafe { &*file };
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
    reader: *mut FileReader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if reader.is_null() {
        return IOERR_CLOSED;
    }
    // SAFETY: Caller guarantees `reader` is a live `FileReader` box pointer (task-local).
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let reader_mut = unsafe { &mut *reader };
    match reader_mut.read_line() {
        Ok(opt_line) => {
            let line = opt_line.unwrap_or_default();
            let s = alloc_finch_string(&line);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, s as u64) };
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
    reader: *mut FileReader,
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
        unsafe { write_out_u64(out_ok, EMPTY_BUFFER_HANDLE as u64) };
        return STATUS_OK;
    }
    // SAFETY: Caller guarantees `reader` is a live `FileReader` box pointer (task-local).
    // KANI: proof_finch_io_c_abi_null_and_zero_len_guards
    let reader_mut = unsafe { &mut *reader };
    let mut buf = vec![0u8; cap];
    match reader_mut.read(&mut buf) {
        Ok(n) => {
            let arr = alloc_finch_u8_array(&buf[..n]);
            // SAFETY: Caller guarantees `out_ok` is writable when non-null.
            // KANI: proof_finch_io_string_and_error_encoding
            unsafe { write_out_u64(out_ok, arr as u64) };
            STATUS_OK
        }
        // SAFETY: `out_err_msg` validity guaranteed by caller.
        // KANI: proof_finch_io_string_and_error_encoding
        Err(e) => unsafe { encode_io_err(e, out_err_msg) },
    }
}
