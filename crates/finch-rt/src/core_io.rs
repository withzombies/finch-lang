//! Core runtime output and trap helpers (`print`, `assert`, `precondition`).
//!
//! All `rt_print_*` routines emit a single value followed by `\n`. Unit tests
//! can install a thread-local output sink via [`capture_output`] to verify
//! printed lines deterministically without racing on global `stdout`.

use std::cell::RefCell;
use std::io::{self, Write};

use finch_abi::BufferHeader;

use crate::collections::string::string_as_str;

/// Finch binaries enter through a C main, bypassing Rust's usual startup
/// check for closed standard streams. Before workers can open a poller or
/// pipe, fill any holes with /dev/null. POSIX open takes the lowest free
/// descriptor, so a descriptor above 2 proves all three slots are occupied.
/// Keep only the replacements alive until the runtime shuts down.
#[cfg(not(any(miri, kani)))]
pub(crate) fn reserve_standard_streams() -> io::Result<[Option<std::fs::File>; 3]> {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    let mut streams = [None, None, None];
    for slot in &mut streams {
        let file = File::options().read(true).write(true).open("/dev/null")?;
        if file.as_raw_fd() > libc::STDERR_FILENO {
            break;
        }
        *slot = Some(file);
    }
    Ok(streams)
}

thread_local! {
    static TEST_OUTPUT_SINK: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// RAII guard restoring the previous thread-local output sink on drop.
struct OutputSinkGuard {
    previous: Option<String>,
}

impl Drop for OutputSinkGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        TEST_OUTPUT_SINK.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Captures all `rt_print_*` output emitted on the current thread while `f`
/// executes, returning `(result, captured_output)`.
pub fn capture_output<R>(f: impl FnOnce() -> R) -> (R, String) {
    let previous = TEST_OUTPUT_SINK.with(|cell| cell.borrow_mut().replace(String::new()));
    let _guard = OutputSinkGuard { previous };
    let result = f();
    let captured = TEST_OUTPUT_SINK.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    });
    (result, captured)
}

/// Writes `line` followed by `'\n'` to the thread-local test sink if active,
/// otherwise flushes it to standard output.
pub fn write_line(line: &str) {
    let handled = TEST_OUTPUT_SINK.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some(buf) = borrow.as_mut() {
            buf.push_str(line);
            buf.push('\n');
            true
        } else {
            false
        }
    });

    if !handled {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(line.as_bytes());
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
    }
}

/// Formats a fatal assertion or precondition trap message for diagnostics.
pub fn format_trap_message(kind: &str, msg: &str, file: &str, line: u32) -> String {
    let mut text = String::from("finch runtime trap: ");
    text.push_str(kind);
    text.push_str(" failed");
    if !file.is_empty() {
        text.push_str(" at ");
        text.push_str(file);
        text.push(':');
        text.push_str(&line.to_string());
    }
    if !msg.is_empty() {
        text.push_str(": ");
        text.push_str(msg);
    }
    text
}

#[test]
fn trap_message_keeps_unicode_and_full_line_numbers() {
    assert_eq!(
        format_trap_message("assertion", "λ > 0", "café.finch", u32::MAX),
        "finch runtime trap: assertion failed at café.finch:4294967295: λ > 0",
    );
    assert_eq!(
        format_trap_message("precondition", " ", "", u32::MAX),
        "finch runtime trap: precondition failed:  ",
    );
}

#[test]
fn stack_integer_formatters_match_display() {
    let mut buf = [0u8; 20];
    // Every length, with a zero in each half of a pair and at each end.
    let powers = (0..20).map(|n| 10u64.pow(n));
    let near = powers.flat_map(|p| [p - 1, p, p + 1, p.saturating_mul(9)]);
    for val in near.chain([42, 100_200, u64::MAX]) {
        assert_eq!(format_u64_stack(val, &mut buf), val.to_string());
        for val in [val.cast_signed(), val.cast_signed().wrapping_neg()] {
            assert_eq!(format_i64_stack(val, &mut buf), val.to_string());
        }
    }
    assert_eq!(format_i64_stack(i64::MIN, &mut buf), i64::MIN.to_string());
}

/// Decodes an optional `(ptr, len)` UTF-8 byte pair for trap diagnostics.
/// A null pointer always denotes an absent diagnostic.
///
/// # Safety
/// If `ptr` is non-null and `len > 0`, it must be valid for reads of
/// `len` bytes for the duration of `'a`.
// KANI: proof_core_io_decode_diag_str_null_and_bounds
pub(crate) unsafe fn decode_diag_str<'a>(ptr: *const u8, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    // SAFETY: Caller guarantees `ptr` is non-null and readable for `len` bytes.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    core::str::from_utf8(bytes).unwrap_or("<non-utf8>")
}

/// Writes the decimal digits of `val` to the end of `buf` and returns where they
/// start. Two digits for each division also keep the proofs of the callers short.
fn write_digits(mut val: u64, buf: &mut [u8; 20]) -> usize {
    let mut pos = buf.len();
    let mut put = |digit: u64| {
        pos = pos.saturating_sub(1);
        if let Some(slot) = buf.get_mut(pos) {
            *slot = b'0' + (digit % 10) as u8;
        }
    };
    while val >= 100 {
        let pair = val % 100;
        val /= 100;
        put(pair);
        put(pair / 10);
    }
    put(val);
    if val >= 10 {
        put(val / 10);
    }
    pos
}

// Digits and a sign are always valid, so the empty text never appears. A shorter
// literal than the digits would make Kani lose the bytes that a caller copies.
fn digits_from(buf: &[u8; 20], start: usize) -> &str {
    let digits = buf.get(start..).unwrap_or(&[]);
    core::str::from_utf8(digits).unwrap_or("")
}

/// Formats `val` in base 10 into a stack buffer with zero heap allocation.
#[inline]
pub(crate) fn format_u64_stack(val: u64, buf: &mut [u8; 20]) -> &str {
    let start = write_digits(val, buf);
    digits_from(buf, start)
}

/// Formats `val` in base 10 into a stack buffer with zero heap allocation.
#[inline]
pub(crate) fn format_i64_stack(val: i64, buf: &mut [u8; 20]) -> &str {
    let mut start = write_digits(val.unsigned_abs(), buf);
    if val < 0 {
        start = start.saturating_sub(1);
        if let Some(slot) = buf.get_mut(start) {
            *slot = b'-';
        }
    }
    digits_from(buf, start)
}

/// Prints a signed 64-bit integer followed by `\n`.
///
/// # Safety
/// Safe to invoke from generated code or C ABI callers with any `i64`.
#[unsafe(no_mangle)]
// KANI: proof_core_io_print_c_abi_null_and_primitives
pub unsafe extern "C" fn rt_print_i64(val: i64) {
    let mut buf = [0u8; 20];
    write_line(format_i64_stack(val, &mut buf));
}

/// Prints an unsigned 64-bit integer followed by `\n`.
///
/// # Safety
/// Safe to invoke from generated code or C ABI callers with any `u64`.
#[unsafe(no_mangle)]
// KANI: proof_core_io_print_c_abi_null_and_primitives
pub unsafe extern "C" fn rt_print_u64(val: u64) {
    let mut buf = [0u8; 20];
    write_line(format_u64_stack(val, &mut buf));
}

/// Prints an IEEE-754 64-bit floating-point value followed by `\n`.
///
/// # Safety
/// Safe to invoke from generated code or C ABI callers with any `f64`.
#[unsafe(no_mangle)]
// KANI: proof_core_io_print_c_abi_null_and_primitives
pub unsafe extern "C" fn rt_print_f64(val: f64) {
    write_line(&val.to_string());
}

/// Prints a Finch `String` handle followed by `\n`.
///
/// Null (`EMPTY_BUFFER_HANDLE`) prints an empty line (`"\n"`).
///
/// # Safety
/// `handle` must be either null or a valid, live Finch `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_core_io_print_c_abi_null_and_primitives
pub unsafe extern "C" fn rt_print_str(handle: *const BufferHeader) {
    // SAFETY: Caller guarantees `handle` is either null or a valid Finch `String`
    // `BufferHeader` containing validated UTF-8 bytes.
    // KANI: proof_core_io_print_c_abi_null_and_primitives
    let text = unsafe { string_as_str(handle) };
    write_line(text);
}

/// Prints a boolean (`"true"` or `"false"`) followed by `\n`.
///
/// # Safety
/// Safe to invoke from generated code or C ABI callers with any `bool`.
#[unsafe(no_mangle)]
// KANI: proof_core_io_print_c_abi_null_and_primitives
pub unsafe extern "C" fn rt_print_bool(val: bool) {
    write_line(bool_text(val));
}

pub(crate) fn bool_text(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Called once by a test harness, before any tests start. Worker subprocesses
/// select one case and the default runner keeps a single shared process.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_index(count: i64) -> i64 {
    let selection = std::env::var(finch_abi::symbols::TEST_CASE_INDEX_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    test_case_selector(selection, count)
}

/// Record the case about to start, or one past the end after the last
/// successful return. Keep the file open across worker migrations. A direct,
/// unbuffered write remains visible to the parent even if the test aborts.
/// A failed write tells the generated harness to stop before running the case.
/// Without a log nobody asked for one.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_progress(index: i64) -> u8 {
    use std::fs::File;
    use std::sync::OnceLock;

    static LOG: OnceLock<io::Result<Option<File>>> = OnceLock::new();
    let log = LOG.get_or_init(|| {
        std::env::var_os(finch_abi::symbols::TEST_CASE_PROGRESS_ENV)
            .map(|path| File::options().append(true).open(path))
            .transpose()
    });
    let result = match log {
        Ok(None) => Ok(()),
        Ok(Some(file)) => {
            let mut file = file;
            file.write_all(&index.to_le_bytes()).map_err(|e| e.kind())
        }
        Err(error) => Err(error.kind()),
    };
    if let Err(reason) = result {
        let _ = writeln!(io::stderr(), "could not record test progress: {reason}");
        return 0;
    }
    1
}

pub(crate) fn test_case_selector(index: i64, count: i64) -> i64 {
    if (1..=count).contains(&index) {
        index
    } else {
        0
    }
}

#[test]
fn test_case_selector_defaults_to_all_for_invalid_indices() {
    for (candidate, expected) in [(-1, 0), (0, 0), (1, 1), (2, 2), (3, 0)] {
        assert_eq!(test_case_selector(candidate, 2), expected);
    }
}

/// Terminates the process after reporting a failed `assert(...)`.
///
/// Never unwinds across Finch frames (`panic = "abort"` at FFI boundaries).
///
/// # Safety
/// If `msg_len > 0`, `msg_ptr` must be valid for `msg_len` readable bytes.
/// If `file_len > 0`, `file_ptr` must be valid for `file_len` readable bytes.
#[unsafe(no_mangle)]
// KANI: proof_core_io_decode_diag_str_null_and_bounds
pub unsafe extern "C" fn rt_assert_fail(
    msg_ptr: *const u8,
    msg_len: usize,
    file_ptr: *const u8,
    file_len: usize,
    line: u32,
) -> ! {
    // SAFETY: Caller guarantees both byte slices are readable when non-empty.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds
    let msg = unsafe { decode_diag_str(msg_ptr, msg_len) };
    // SAFETY: Caller guarantees `file_ptr` is readable for `file_len` bytes when non-empty.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds
    let file = unsafe { decode_diag_str(file_ptr, file_len) };
    let formatted = format_trap_message("assertion", msg, file, line);
    let _ = writeln!(io::stderr(), "{formatted}");
    std::process::abort()
}

/// Terminates the process after reporting a failed `precondition(...)`.
///
/// Never unwinds across Finch frames (`panic = "abort"` at FFI boundaries).
///
/// # Safety
/// If `msg_len > 0`, `msg_ptr` must be valid for `msg_len` readable bytes.
/// If `file_len > 0`, `file_ptr` must be valid for `file_len` readable bytes.
#[unsafe(no_mangle)]
// KANI: proof_core_io_decode_diag_str_null_and_bounds
pub unsafe extern "C" fn rt_precondition_fail(
    msg_ptr: *const u8,
    msg_len: usize,
    file_ptr: *const u8,
    file_len: usize,
    line: u32,
) -> ! {
    // SAFETY: Caller guarantees both byte slices are readable when non-empty.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds
    let msg = unsafe { decode_diag_str(msg_ptr, msg_len) };
    // SAFETY: Caller guarantees `file_ptr` is readable for `file_len` bytes when non-empty.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds
    let file = unsafe { decode_diag_str(file_ptr, file_len) };
    let formatted = format_trap_message("precondition", msg, file, line);
    let _ = writeln!(io::stderr(), "{formatted}");
    std::process::abort()
}
