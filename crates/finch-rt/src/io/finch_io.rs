//! High-level Finch C ABI wrappers for `Listener`, `Socket`, `File`, and `Reader`
//! backed by the platform poller and the native file implementation.
//!
//! Each success uses one aligned machine word. Keep handle results typed
//! as pointers through Rust so that the caller receives their provenance.
//! Reads consume and validate input even if the result slot is omitted.
//! Only a present slot receives an owned Finch buffer. An operation
//! that would create a handle rejects a missing destination without
//! publishing a diagnostic or acquiring the resource.
//!
//! Fallible wrappers use a uniform status convention:
//! - `-1`: `.ok(val)` — 64-bit ok value written into `*out_ok` (handle pointer, `String`, `Array<UInt8>`, `i64`, or `0` for `Void`)
//! - `-2`: task cancelled (`CallStatus::Cancel`)
//! - `0`: `IOError.closed`
//! - `1`: `IOError.unsupported`
//! - `2`: `IOError.notFound`
//! - `3`: `IOError.other(msg)` — newly owned Finch `String` handle written into `*out_err_msg`
//! - `4`: `IOError.limitExceeded`

use super::dial;

use crate::arc::rt_handle::{HandleDesc, handle_ref, new_handle};
#[cfg(kani)]
use crate::kani_proofs::serial::Mutex;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};
#[cfg(not(kani))]
use std::sync::Mutex;

use crate::collections::array::alloc_u8_array;
use crate::collections::string::string_from_str as alloc_finch_string;
use crate::ffi::{Input, borrow_finch_string, write_out_slot, write_out_slot_with};
use crate::io::file::{File, FileReader};
use crate::io::socket::read::{READ_SCRATCH, chunk_len};
use crate::io::socket::{IoError, Listener, Socket};

// Each handle owns a native value. Explicit close is observable through
// all aliases and consumes no claim. Final ARC release drops the wrapper
// and closes any descriptor still open.
static LISTENER: HandleDesc<Listener> = HandleDesc::new(0x4649_4E43_494F_0001);
static SOCKET: HandleDesc<Socket> = HandleDesc::new(0x4649_4E43_494F_0002);
pub(crate) static FILE: HandleDesc<File> = HandleDesc::new(0x4649_4E43_494F_0003);
pub(crate) type ReaderSlot = Mutex<Option<FileReader>>;
pub(crate) static READER: HandleDesc<ReaderSlot> = HandleDesc::new(0x4649_4E43_494F_0004);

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

pub(crate) const STATUS_OK: i32 = finch_abi::CHECKED_CALL_OK;
pub(crate) const STATUS_CANCEL: i32 = finch_abi::CHECKED_CALL_CANCELLED;
pub(crate) use finch_abi::status::{
    IO_ERROR_CLOSED as IOERR_CLOSED, IO_ERROR_LIMIT_EXCEEDED as IOERR_LIMIT_EXCEEDED,
    IO_ERROR_NOT_FOUND as IOERR_NOT_FOUND, IO_ERROR_OTHER as IOERR_OTHER,
    IO_ERROR_UNSUPPORTED as IOERR_UNSUPPORTED,
};

/// Status code returned by the Finch I/O entry points.
pub(crate) const fn io_error_status_code(err: IoError) -> i32 {
    match err {
        IoError::Cancelled => STATUS_CANCEL,
        IoError::Closed => IOERR_CLOSED,
        IoError::Unsupported => IOERR_UNSUPPORTED,
        IoError::Os(libc::ENOENT) => IOERR_NOT_FOUND,
        IoError::LimitExceeded => IOERR_LIMIT_EXCEEDED,
        _ => IOERR_OTHER,
    }
}

/// Convert a signed Finch limit to a non-negative byte count.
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

// Keep the raw output words behind one boundary. Borrow the argument
// slots, not their contents. Only the chosen destination is accessed,
// after I/O has completed and any borrowed input is no longer needed.
pub(super) mod call {
    use super::*;

    // Copy a fixed text directly into the owned Finch string instead of
    // formatting and allocating a temporary Rust string.
    pub(in crate::io) fn diagnostic(error: IoError) -> *mut BufferHeader {
        match error.fixed_text() {
            Some(text) => alloc_finch_string(text),
            None => dynamic_diagnostic(error),
        }
    }

    fn dynamic_diagnostic(error: IoError) -> *mut BufferHeader {
        alloc_finch_string(&error.to_string())
    }

    pub(super) struct Reply<'a, T> {
        ok: &'a *mut T,
        error: &'a *mut *mut BufferHeader,
    }

    impl<T: Copy> Reply<'_, T> {
        pub(super) fn requested(&self) -> bool {
            !self.ok.is_null()
        }

        pub(super) fn success(&self, make: impl FnOnce() -> T) -> i32 {
            // SAFETY: The constructor ties a writable result to this
            // call. The producer receives no access to the raw slot.
            // KANI: proof_io_reader_limits
            unsafe { write_out_slot_with(*self.ok, make) };
            STATUS_OK
        }

        pub(super) fn failure(&self, err: IoError) -> i32 {
            let code = io_error_status_code(err);
            if code == IOERR_OTHER && !self.error.is_null() {
                let message = diagnostic(err);
                // SAFETY: As for success, only the selected pointer
                // is written. Do not allocate an unclaimed message.
                // KANI: proof_io_reader_error
                unsafe { write_out_slot(*self.error, message) };
            }
            code
        }

        /// Reading, validation and cursor movement happen even with
        /// no recipient. Only building the result is conditional.
        pub(super) fn finish<U>(
            &self,
            result: Result<U, IoError>,
            make: impl FnOnce(U) -> T,
        ) -> i32 {
            match result {
                Ok(value) => self.success(|| make(value)),
                Err(error) => self.failure(error),
            }
        }
    }

    /// # Safety
    /// The handle is null or live throughout the argument borrow.
    /// Each non-null destination is exclusively writable for one result.
    // KANI: proof_io_reader_limits
    pub(super) unsafe fn request<'a, H, T>(
        handle: &'a *mut ObjHeader,
        desc: &'static HandleDesc<H>,
        ok: &'a *mut T,
        error: &'a *mut *mut BufferHeader,
    ) -> Option<(&'a H, Reply<'a, T>)> {
        // SAFETY: The caller retains the handle for this borrow. The
        // descriptor check ties H to the actual boxed payload.
        // KANI: proof_io_reader_limits
        let resource = unsafe { handle_ref(*handle, desc) }?;
        Some((resource, Reply { ok, error }))
    }

    /// A request that has nothing to return but an error.
    ///
    /// # Safety
    /// The handle is null or live throughout the argument borrow.
    /// A non-null destination is exclusively writable for one error.
    // KANI: proof_io_file_write
    pub(super) unsafe fn effect<'a, H>(
        handle: &'a *mut ObjHeader,
        desc: &'static HandleDesc<H>,
        error: &'a *mut *mut BufferHeader,
    ) -> Option<(&'a H, Reply<'a, ()>)> {
        const NOWHERE: *mut () = std::ptr::null_mut();
        // SAFETY: The caller holds the handle and lends the slot. There is
        // no other destination.
        // KANI: proof_io_file_write
        unsafe { request(handle, desc, &NOWHERE, error) }
    }

    /// Borrow a string or byte array for a complete write. Only the place
    /// for an error is optional. The write does not depend on it.
    ///
    /// # Safety
    /// The resource is null or live. The input is null or an immutable,
    /// live Finch string or byte array for the call. A non-null destination
    /// is exclusively writable for one error.
    // KANI: proof_io_file_write
    pub(super) unsafe fn write<H>(
        handle: *mut ObjHeader,
        desc: &'static HandleDesc<H>,
        bytes: *const BufferHeader,
        error: *mut *mut BufferHeader,
        write_all: impl FnOnce(&H, &[u8]) -> Result<(), IoError>,
    ) -> i32 {
        let bytes = bytes.cast();
        // SAFETY: All argument slots are local. Their resource and
        // buffer stay borrowed and the destination stays writable.
        // KANI: proof_io_file_write
        let (Some((resource, reply)), input) =
            (unsafe { (effect(&handle, desc, &error), Input::from_slot(&bytes)) })
        else {
            return IOERR_CLOSED;
        };
        reply.finish(write_all(resource, input.bytes()), |()| ())
    }

    /// # Safety
    /// The string is null or immutable and live for the argument borrow.
    /// Each non-null destination is exclusively writable for one result.
    // KANI: proof_io_missing_destinations
    pub(super) unsafe fn acquisition<'a>(
        name: &'a *const BufferHeader,
        ok: &'a *mut *mut ObjHeader,
        error: &'a *mut *mut BufferHeader,
    ) -> Option<(&'a str, Reply<'a, *mut ObjHeader>)> {
        if ok.is_null() {
            return None;
        }
        // SAFETY: The string stays live and immutable for the slot borrow.
        // KANI: proof_io_file_open
        let text = unsafe { borrow_finch_string(name) };
        Some((text, Reply { ok, error }))
    }

    #[cfg(test)]
    #[test]
    fn diagnostic_preserves_the_existing_error_text() {
        for error in [
            IoError::WouldBlock,
            IoError::TimedOut,
            IoError::InvalidInput,
            IoError::ConnectionRefused,
            IoError::BrokenPipe,
            IoError::Lookup(crate::io::resolver::ResolveError::Refused(7)),
            IoError::Os(libc::EACCES),
        ] {
            assert_eq!(io_error_status_code(error), IOERR_OTHER);
            let text = diagnostic(error);
            // SAFETY: The diagnostic owns one string claim until release.
            unsafe {
                assert_eq!(
                    crate::collections::string::string_as_str(text),
                    error.to_string()
                );
                crate::arc::rt_rc_dec(text.cast());
            }
        }
    }
}

/// Binds a non-blocking TCP `Listener` to `addr` (`"127.0.0.1:0"` etc.).
///
/// # Safety
/// - `addr` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_missing_destinations
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_bind(
    addr: *const BufferHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends an immutable name and writable
    // output slots. Acquiring a resource requires a recipient.
    // KANI: proof_io_missing_destinations
    let Some((text, reply)) = (unsafe { call::acquisition(&addr, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    let result = dial::bind_target(text).and_then(Listener::bind);
    reply.finish(result, |listener| new_handle(&LISTENER, listener))
}

/// Accepts one incoming TCP connection on `listener`, parking cooperatively.
///
/// # Safety
/// - `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_listener
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_accept(
    listener: *mut ObjHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_listener
    let Some((resource, reply)) =
        (unsafe { call::request(&listener, &LISTENER, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    if !reply.requested() {
        return IOERR_OTHER;
    }
    reply.finish(resource.accept(), |socket| new_handle(&SOCKET, socket))
}

/// Returns the bound local TCP port of `listener`.
///
/// # Safety
/// `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
// KANI: proof_io_absent_listener
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_local_port(listener: *mut ObjHeader) -> i64 {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_listener
    let Some(resource) = (unsafe { handle_ref(listener, &LISTENER) }) else {
        return 0;
    };
    resource.local_port().into()
}

/// Writes the bound address of `listener` as text.
///
/// # Safety
/// Non-null pointers are a live Finch listener and two disjoint writable slots.
// SAFETY: The caller retains a listener claim through this call.
// KANI: proof_io_absent_listener
#[runtime(fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_local_endpoint(
    listener: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_listener
    let request = unsafe { call::request(&listener, &LISTENER, &out_ok, &out_err_msg) };
    let Some((resource, reply)) = request else {
        return IOERR_CLOSED;
    };
    reply.finish(Ok(resource.local_addr()), |address| {
        alloc_finch_string(&address.to_string())
    })
}

/// Closes `listener` idempotently without parking (exit-action safe).
///
/// # Safety
/// `listener` must be null or a live handle returned by `rt_finch_listener_bind`.
// KANI: proof_io_absent_listener
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_listener_close(listener: *mut ObjHeader) {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_listener
    let Some(resource) = (unsafe { handle_ref(listener, &LISTENER) }) else {
        return;
    };
    resource.close()
}

/// Connects a non-blocking TCP `Socket` to `addr`.
///
/// # Safety
/// - `addr` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_missing_destinations
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_connect(
    addr: *const BufferHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends an immutable name and writable
    // output slots. Acquiring a resource requires a recipient.
    // KANI: proof_io_missing_destinations
    let Some((text, reply)) = (unsafe { call::acquisition(&addr, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    reply.finish(dial::connect_text(text), |socket| {
        new_handle(&SOCKET, socket)
    })
}

/// Connect to a host using a single timeout across lookup and TCP attempts.
///
/// # Safety
/// Host is null or a live Finch String, and the two optional outputs are writable, disjoint slots.
// SAFETY: The typed Finch ABI supplies the input buffer and output slots.
// KANI: proof_io_missing_destinations
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_connect_host(
    host: *const BufferHeader,
    port: i64,
    timeout_ms: i64,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends an immutable name and writable
    // output slots. Acquiring a resource requires a recipient.
    // KANI: proof_io_missing_destinations
    let Some((text, reply)) = (unsafe { call::acquisition(&host, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    reply.finish(dial::connect_host(text, port, timeout_ms), |socket| {
        new_handle(&SOCKET, socket)
    })
}

/// Read a numeric peer endpoint for Socket.peerAddress().
///
/// # Safety
/// Non-null pointers are a live Finch socket and two disjoint writable slots.
// SAFETY: The caller retains a socket claim through this call.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_peer_endpoint(
    sock: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_socket
    let Some((resource, reply)) = (unsafe { call::request(&sock, &SOCKET, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    if !reply.requested() {
        return IOERR_CLOSED;
    }
    reply.finish(resource.peer_addr(), |address| {
        alloc_finch_string(&address.to_string())
    })
}

/// Whether the peer has neither closed nor sent something unread. Never waits.
/// An absent socket is not quiet.
///
/// # Safety
/// `sock` must be null or a live `Socket` handle.
// KANI: proof_io_absent_socket
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_is_quiet(sock: *mut ObjHeader) -> bool {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_socket
    unsafe { handle_ref(sock, &SOCKET) }.is_some_and(Socket::is_quiet)
}

/// How many written bytes the peer's system has not confirmed. Never waits.
/// An absent socket has none.
///
/// # Safety
/// `sock` must be null or a live `Socket` handle.
// KANI: proof_io_absent_socket
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_unconfirmed(sock: *mut ObjHeader) -> i64 {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_socket
    unsafe { handle_ref(sock, &SOCKET) }.map_or(0, |socket| i64::from(socket.unconfirmed()))
}

/// Reads up to `max_bytes` bytes from `sock`, returning a Finch `Array<UInt8>`.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read(
    sock: *mut ObjHeader,
    max_bytes: i64,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_socket
    let Some((resource, reply)) = (unsafe { call::request(&sock, &SOCKET, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    let cap = clamp_finch_io_cap(max_bytes);
    if cap == 0 {
        return reply.success(|| EMPTY_BUFFER_HANDLE);
    }
    // A parked read keeps its scratch space in its own stable task frame.
    // Only a larger request needs a bounded temporary heap buffer.
    let mut scratch = [0u8; READ_SCRATCH];
    let mut large;
    let buf = if cap <= READ_SCRATCH {
        &mut scratch[..cap]
    } else {
        large = vec![0u8; chunk_len(cap)];
        large.as_mut_slice()
    };
    reply.finish(resource.read(buf), |n| alloc_finch_u8_array(&buf[..n]))
}

/// Reads one byte from `sock`, returning its unsigned value as `i64`.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read_byte(
    sock: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_socket
    let Some((resource, reply)) = (unsafe { call::request(&sock, &SOCKET, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    reply.finish(resource.read_byte(), u64::from)
}

/// Read a UTF-8 line without LF or CRLF. Keep a final lone CR at EOF.
/// An interrupted or too long line stays with the socket for the next read.
///
/// # Safety
/// - `sock` must be null or a live handle returned by `rt_finch_socket_connect`/`accept`.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_read_line(
    sock: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_socket
    let Some((resource, reply)) = (unsafe { call::request(&sock, &SOCKET, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    let mut scratch = [0u8; READ_SCRATCH];
    reply.finish(resource.read_line(&mut scratch), |line| {
        alloc_finch_string(&line)
    })
}

/// Writes all UTF-8 bytes of `text` to `sock`.
///
/// # Safety
/// - `sock` must be null or a live `Socket` handle.
/// - `text` must be null or a valid live Finch `String` handle.
/// - `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_write_all(
    sock: *mut ObjHeader,
    text: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: String bytes stay borrowed throughout the delegated call.
    // KANI: proof_io_absent_socket
    unsafe { rt_finch_socket_write_bytes(sock, text, out_err_msg) }
}

/// Writes all raw bytes of `bytes` (`[UInt8]` or `String`) to `sock`.
///
/// # Safety
/// - `sock` must be null or a live `Socket` handle.
/// - `bytes` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
/// - `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_write_bytes(
    sock: *mut ObjHeader,
    bytes: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller retains the handle and input through the
    // write and lends the slot for the error exclusively.
    // KANI: proof_io_absent_socket
    unsafe { call::write(sock, &SOCKET, bytes, out_err_msg, Socket::write_all) }
}

/// Ends the sending direction of `sock` after the writes that wait now.
///
/// # Safety
/// - `sock` must be null or a live `Socket` handle.
/// - `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_socket
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_finish(
    sock: *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends the slot for the error exclusively.
    // KANI: proof_io_absent_socket
    let Some((resource, reply)) = (unsafe { call::effect(&sock, &SOCKET, &out_err_msg) }) else {
        return IOERR_CLOSED;
    };
    reply.finish(resource.finish(), |()| ())
}

/// Closes `sock` idempotently without parking (exit-action safe).
///
/// # Safety
/// `sock` must be null or a live `Socket` handle.
// KANI: proof_io_absent_socket
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_close(sock: *mut ObjHeader) {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_socket
    let Some(resource) = (unsafe { handle_ref(sock, &SOCKET) }) else {
        return;
    };
    resource.close()
}

/// Closes `sock` without delivering what is still queued, so that the peer sees a
/// broken connection. Never parks (exit-action safe).
///
/// # Safety
/// `sock` must be null or a live `Socket` handle.
// KANI: proof_io_absent_socket
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_socket_reset(sock: *mut ObjHeader) {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_absent_socket
    let Some(resource) = (unsafe { handle_ref(sock, &SOCKET) }) else {
        return;
    };
    resource.reset()
}

/// Opens a file at `path` (tries `O_RDWR`, falling back to `O_RDONLY` on read-only files).
///
/// # Safety
/// - `path` must be null or a valid live Finch `String` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_file_open
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_open(
    path: *const BufferHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends an immutable name and writable
    // output slots. Acquiring a resource requires a recipient.
    // KANI: proof_io_file_open
    let Some((text, reply)) = (unsafe { call::acquisition(&path, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    let result = match File::open(text, libc::O_RDWR, 0o644) {
        Err(IoError::Os(libc::EACCES | libc::EROFS)) => File::open(text, libc::O_RDONLY, 0),
        other => other,
    };
    reply.finish(result, |file| new_handle(&FILE, file))
}

/// Open a file without ever requesting write access.
///
/// # Safety
/// The path is null or a live string. Non-null outputs are writable and disjoint.
// SAFETY: The typed Finch ABI supplies buffers valid for this call.
// KANI: proof_io_file_open
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_open_read_only(
    path: *const BufferHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends an immutable name and writable
    // output slots. Acquiring a resource requires a recipient.
    // KANI: proof_io_file_open
    let Some((text, reply)) = (unsafe { call::acquisition(&path, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    reply.finish(File::open(text, libc::O_RDONLY, 0), |file| {
        new_handle(&FILE, file)
    })
}

/// Turns an input of `rt_fs_root_open_input` into a file handle. The number
/// is used up, so it cannot make a second one.
///
/// # Safety
/// Non-null outputs are writable and disjoint.
// SAFETY: The typed Finch ABI supplies slots valid for this call.
// KANI: proof_io_file_open
#[runtime(fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_from_input(
    input: i64,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    let no_name = std::ptr::null();
    // SAFETY: There is no name, and the caller lends writable output slots.
    // Taking the input requires a recipient.
    // KANI: proof_io_file_open
    let Some((_, reply)) = (unsafe { call::acquisition(&no_name, &out_ok, &out_err_msg) }) else {
        return IOERR_OTHER;
    };
    let file = crate::batteries_sys::fs_rt::take_input(input).ok_or(IoError::Closed);
    reply.finish(file, |file| new_handle(&FILE, File::from(file)))
}

/// Reads the next `\n`-terminated UTF-8 line from `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_file_delivery
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_read_line(
    file: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_file_delivery
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    reply.finish(resource.read_line(), |line| {
        alloc_finch_string(line.as_deref().unwrap_or_default())
    })
}

/// Reads all remaining UTF-8 bytes from `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_file
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_read_all(
    file: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_file
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    const READ_ALL_CHUNK: usize = 65_536;
    let mut all = Vec::new();
    loop {
        let filled = all.len();
        all.resize(filled.saturating_add(READ_ALL_CHUNK), 0);
        let Some(dst) = all.get_mut(filled..) else {
            break;
        };
        match resource.read(dst) {
            Ok(0) => {
                all.truncate(filled);
                break;
            }
            Ok(n) => all.truncate(filled.saturating_add(n)),
            Err(error) => return reply.failure(error),
        }
    }
    let text = String::from_utf8(all).map_err(|_| IoError::InvalidInput);
    reply.finish(text, |content| alloc_finch_string(&content))
}

/// Writes all UTF-8 bytes of `text` to `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `text` must be null or a valid live Finch `String` handle.
/// - `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_file_write
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_write_all(
    file: *mut ObjHeader,
    text: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: String bytes stay borrowed throughout the delegated call.
    // KANI: proof_io_file_write
    unsafe { rt_finch_file_write_bytes(file, text, out_err_msg) }
}

/// Writes all raw bytes of `bytes` (`[UInt8]` or `String`) to `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `bytes` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
/// - `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_file_write
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_write_bytes(
    file: *mut ObjHeader,
    bytes: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller retains the handle and input through the
    // write and lends the slot for the error exclusively.
    // KANI: proof_io_file_write
    unsafe { call::write(file, &FILE, bytes, out_err_msg, File::write_all) }
}

/// Creates an independent positional [`FileReader`] cursor on `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_file
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_reader(
    file: *mut ObjHeader,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_file
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    if !reply.requested() {
        return IOERR_OTHER;
    }
    reply.finish(resource.reader(), |reader| {
        new_handle(&READER, ReaderSlot::new(Some(reader)))
    })
}

/// Creates a positional [`FileReader`] on `file` that starts at byte `offset`.
/// A negative offset is an invalid input, and one past the end reads nothing.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_file
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_reader_at(
    file: *mut ObjHeader,
    offset: i64,
    out_ok: *mut *mut ObjHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_file
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    if !reply.requested() {
        return IOERR_OTHER;
    }
    let reader = u64::try_from(offset)
        .map_err(|_| IoError::InvalidInput)
        .and_then(|start| resource.reader_at(start));
    reply.finish(reader, |reader| {
        new_handle(&READER, ReaderSlot::new(Some(reader)))
    })
}

/// Reports the size in bytes of the regular file behind `file`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_file
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_size(
    file: *mut ObjHeader,
    out_ok: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_file
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    reply.finish(resource.size(), |size| size)
}

/// Describes the regular file behind `file` in the wire form of `rt_fs_metadata`.
///
/// # Safety
/// - `file` must be null or a live `File` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_absent_file
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_metadata(
    file: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_absent_file
    let Some((resource, reply)) = (unsafe { call::request(&file, &FILE, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    reply.finish(resource.metadata(), |wire| alloc_finch_u8_array(&wire))
}

/// Closes `file` idempotently without parking (exit-action safe).
///
/// # Safety
/// `file` must be null or a live `File` handle.
// KANI: proof_io_file_close
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_file_close(file: *mut ObjHeader) {
    // SAFETY: A live handle stays borrowed through this call.
    // KANI: proof_io_file_close
    let Some(resource) = (unsafe { handle_ref(file, &FILE) }) else {
        return;
    };
    resource.close()
}

/// Reads the next `\n`-terminated UTF-8 line from `reader` using its independent position.
///
/// # Safety
/// - `reader` must be null or a live `FileReader` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_reader_error
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_reader_read_line(
    reader: *mut ObjHeader,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_reader_error
    let Some((resource, reply)) =
        (unsafe { call::request(&reader, &READER, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    with_reader(resource, |reader| {
        let line = reader.read_line_view()?;
        Ok(reply.success(|| alloc_finch_string(line.as_deref().unwrap_or_default())))
    })
    .unwrap_or_else(|error| reply.failure(error))
}

/// Reads up to `max_bytes` bytes from `reader`, returning a Finch `Array<UInt8>`.
///
/// # Safety
/// - `reader` must be null or a live `FileReader` handle.
/// - `out_ok` and `out_err_msg`, if non-null, must point to writable aligned storage.
// KANI: proof_io_reader_limits
#[runtime(parks, fails(Io))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_finch_reader_read_bytes(
    reader: *mut ObjHeader,
    max_bytes: i64,
    out_ok: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller holds the resource through this call and
    // lends each selected output slot exclusively.
    // KANI: proof_io_reader_limits
    let Some((resource, reply)) =
        (unsafe { call::request(&reader, &READER, &out_ok, &out_err_msg) })
    else {
        return IOERR_CLOSED;
    };
    let cap = clamp_finch_io_cap(max_bytes);
    if cap == 0 {
        return reply.success(|| EMPTY_BUFFER_HANDLE);
    }
    with_reader(resource, |reader| {
        let chunk = reader.read_chunk(cap)?;
        Ok(reply.success(|| alloc_finch_u8_array(chunk)))
    })
    .unwrap_or_else(|error| reply.failure(error))
}

// Exercise socket I/O natively. The slot and buffer kernels run in Miri.
#[cfg(all(test, not(any(kani, miri))))]
#[test]
fn declined_socket_reads_consume_bytes_and_still_validate_lines() {
    use crate::arc::rt_rc_dec;
    use crate::collections::string::string_as_str;
    use core::ptr::null_mut;
    let (writer, reader) = Socket::pair().unwrap();
    writer.write_all(b"\xffskip\r\nkeep\n\xff\n").unwrap();
    writer.close();
    let sock = new_handle(&SOCKET, reader);
    let mut out = null_mut();
    let mut err = null_mut();
    // SAFETY: The local socket pair supplies one owned handle. Every
    // result slot is writable or omitted. Release each transferred claim.
    unsafe {
        assert_eq!(
            rt_finch_socket_read(sock, 1, null_mut(), &mut err),
            STATUS_OK
        );
        assert_eq!(
            rt_finch_socket_read_line(sock, null_mut(), &mut err),
            STATUS_OK
        );
        assert_eq!(
            rt_finch_socket_read_line(sock, &mut out, &mut err),
            STATUS_OK
        );
        assert!(err.is_null());
        assert_eq!(string_as_str(out), "keep");
        rt_rc_dec(out.cast());
        assert_eq!(
            rt_finch_socket_read_line(sock, null_mut(), &mut err),
            IOERR_OTHER
        );
        assert!(string_as_str(err).starts_with("the input is not valid"));
        rt_rc_dec(err.cast());
        rt_rc_dec(sock);
    }
}
