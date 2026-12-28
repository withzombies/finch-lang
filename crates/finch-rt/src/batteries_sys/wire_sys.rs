//! Wire framing, Finch `[UInt8]` / `String` handle conversion, and pure
//! validation/encoding kernels shared across `batteries_sys`.
//!
//! All pure framing and validation functions in this module are ungated so
//! Miri (Stacked/Tree Borrows) and Kani CBMC verify them directly.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use finch_abi::ObjHeader;

use crate::batteries::input::Input;
use crate::batteries::wire::try_alloc_u8_array_with;
pub use crate::batteries::wire::{
    WIRE_ERR, WIRE_OK, alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle,
};

/// Maximum number of elements/entries accepted in a single wire message
/// to guard against malformed huge length prefixes.
pub const MAX_WIRE_ITEMS: usize = 1 << 20;

/// Filesystem error codes returned in `[0u8, err_code_u8, ...utf8_err_msg...]`.
pub const FS_ERR_NOT_FOUND: u8 = 1;
pub const FS_ERR_PERMISSION_DENIED: u8 = 2;
pub const FS_ERR_IS_DIRECTORY: u8 = 3;
pub const FS_ERR_ALREADY_EXISTS: u8 = 4;
pub const FS_ERR_INVALID_INPUT: u8 = 5;
pub const FS_ERR_OTHER: u8 = 6;
pub const FS_ERR_NOT_DIRECTORY: u8 = 7;
pub const FS_ERR_CROSS_DEVICE: u8 = 8;
pub const FS_ERR_UNSUPPORTED: u8 = 9;
pub const FS_ERR_SOURCE_CLEANUP: u8 = 10;

/// Filesystem entry kinds.
pub const FS_KIND_FILE: u8 = 1;
#[cfg_attr(any(miri, kani), allow(dead_code))]
pub const FS_KIND_DIR: u8 = 2;
#[cfg_attr(any(miri, kani), allow(dead_code))]
pub const FS_KIND_SYMLINK: u8 = 3;
#[cfg_attr(any(miri, kani), allow(dead_code))]
pub const FS_KIND_OTHER: u8 = 4;

/// Watch event kinds.
pub const WATCH_KIND_CREATED: u8 = 1;
pub const WATCH_KIND_MODIFIED: u8 = 2;
pub const WATCH_KIND_REMOVED: u8 = 3;
pub const WATCH_KIND_RENAMED: u8 = 4;
pub const WATCH_KIND_ATTRIB: u8 = 5;
pub const WATCH_KIND_RESCAN: u8 = 6;

/// SQLite value TLV tags.
pub const SQL_TAG_NULL: u8 = 0;
pub const SQL_TAG_INT: u8 = 1;
pub const SQL_TAG_FLOAT: u8 = 2;
pub const SQL_TAG_TEXT: u8 = 3;
pub const SQL_TAG_BLOB: u8 = 4;

/// HTTP version preference / negotiated codes.
pub const HTTP_VER_AUTO: u8 = 0;
pub const HTTP_VER_1_1: u8 = 1;
pub const HTTP_VER_2: u8 = 2;
pub const HTTP_VER_3: u8 = 3;

/// Big-endian binary wire writer.
#[derive(Debug, Default, Clone)]
pub struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    /// Creates an empty writer with preallocated capacity.
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn push_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub fn push_u16_be(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn push_u32_be(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn push_u64_be(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn push_i64_be(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Appends a `u32` big-endian length prefix followed by `bytes`.
    /// Returns `Err` if `bytes.len() > u32::MAX`.
    pub fn push_len_prefixed_bytes(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        let len = u32::try_from(bytes.len()).map_err(|_| "wire payload exceeds u32 length")?;
        self.push_u32_be(len);
        self.push_bytes(bytes);
        Ok(())
    }

    /// Appends a `u32` big-endian length prefix followed by UTF-8 string bytes.
    pub fn push_len_prefixed_str(&mut self, s: &str) -> Result<(), &'static str> {
        self.push_len_prefixed_bytes(s.as_bytes())
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Bounds-checked big-endian binary wire reader.
#[derive(Debug, Clone)]
pub struct WireReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn read_exact(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or("wire reader offset overflow")?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or("unexpected end of wire buffer")?;
        self.pos = end;
        Ok(slice)
    }

    pub fn read_u8(&mut self) -> Result<u8, &'static str> {
        let bytes = self.read_exact(1)?;
        bytes
            .first()
            .copied()
            .ok_or("unexpected end of wire buffer")
    }

    pub fn read_u32_be(&mut self) -> Result<u32, &'static str> {
        let bytes = self.read_exact(4)?;
        let arr: [u8; 4] = bytes.try_into().map_err(|_| "invalid u32 wire slice")?;
        Ok(u32::from_be_bytes(arr))
    }

    pub fn read_u64_be(&mut self) -> Result<u64, &'static str> {
        let bytes = self.read_exact(8)?;
        let arr: [u8; 8] = bytes.try_into().map_err(|_| "invalid u64 wire slice")?;
        Ok(u64::from_be_bytes(arr))
    }

    pub fn read_i64_be(&mut self) -> Result<i64, &'static str> {
        let bytes = self.read_exact(8)?;
        let arr: [u8; 8] = bytes.try_into().map_err(|_| "invalid i64 wire slice")?;
        Ok(i64::from_be_bytes(arr))
    }

    pub fn read_len_prefixed_bytes(&mut self) -> Result<&'a [u8], &'static str> {
        let len = self.read_u32_be()? as usize;
        self.read_exact(len)
    }

    pub fn read_len_prefixed_str(&mut self) -> Result<&'a str, &'static str> {
        let bytes = self.read_len_prefixed_bytes()?;
        core::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in wire string")
    }
}

/// Builds an Ok wire buffer `[1u8, ...payload...]`.
pub fn encode_ok_wire(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len().saturating_add(1));
    out.push(WIRE_OK);
    out.extend_from_slice(payload);
    out
}

/// Builds an Err wire buffer `[0u8, err_code_u8, ...utf8_err_msg...]`.
pub fn encode_err_wire(err_code: u8, msg: &str) -> Vec<u8> {
    let msg_bytes = msg.as_bytes();
    let mut out = Vec::with_capacity(msg_bytes.len().saturating_add(2));
    out.push(WIRE_ERR);
    out.push(err_code);
    out.extend_from_slice(msg_bytes);
    out
}

// ---------------------------------------------------------------------------
// Finch `[UInt8]` & `String` C-ABI Handle Conversion
// ---------------------------------------------------------------------------

// Wire handle allocation helpers (`alloc_u8_array_handle`, `alloc_ok_wire`,
// `alloc_err_wire`) are re-exported from `crate::batteries::wire`.

/// Reads raw bytes from a borrowed Finch `[UInt8]` or `String` `*const ObjHeader` handle.
///
/// Safely handles `null` (`EMPTY_OBJ_HANDLE`) by returning an empty `Vec<u8>`.
/// Distinguishes `String` (`STRING_TYPE_ID`) from `Array<UInt8>` via `ObjHeader::desc()`.
///
/// # Safety
/// If `handle` is non-null, it must point to a valid, live Finch `String` or
/// `Array<UInt8>` `BufferHeader`.
// SAFETY: The caller keeps the borrowed buffer live and immutable during the copy.
// KANI: proof_batt_sys_u8_array_and_string_handles
pub unsafe fn read_bytes_handle(handle: *const ObjHeader) -> Vec<u8> {
    // SAFETY: The caller keeps the buffer live and immutable during the copy.
    // KANI: proof_batt_sys_u8_array_and_string_handles
    unsafe { Input::from_slot(&handle) }.bytes().to_vec()
}

/// Reads a borrowed Finch `String` (or UTF-8 `[UInt8]`) handle into a Rust `String`.
///
/// # Safety
/// If `handle` is non-null, it must point to a valid, live Finch `String` or
/// `Array<UInt8>` `BufferHeader`.
// SAFETY: The caller keeps the borrowed buffer live and immutable during the copy.
// KANI: proof_batt_sys_u8_array_and_string_handles
pub unsafe fn read_string_handle(handle: *const ObjHeader) -> Result<String, &'static str> {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_batt_sys_u8_array_and_string_handles
    unsafe { Input::from_slot(&handle) }.owned_text()
}

// ---------------------------------------------------------------------------
// Pure Filesystem Wire Helpers
// ---------------------------------------------------------------------------

/// Checks whether the current scope deadline has expired or active task
/// cancellation is pending before starting or continuing a blocking OS step.
pub(crate) fn check_cancel() -> std::io::Result<()> {
    if crate::scope::deadline::expired() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    if crate::sched::worker::current_task().is_some_and(|task| task.park.is_cancel_active()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "operation cancelled",
        ));
    }
    Ok(())
}

/// Maps a `std::io::ErrorKind` + optional raw OS errno into the wire `err_code_u8`.
pub const fn fs_error_code(kind: std::io::ErrorKind, raw_os_error: Option<i32>) -> u8 {
    match raw_os_error {
        Some(libc::EISDIR) => return FS_ERR_IS_DIRECTORY,
        Some(libc::ENOTDIR) => return FS_ERR_NOT_DIRECTORY,
        Some(libc::EXDEV) => return FS_ERR_CROSS_DEVICE,
        Some(libc::ELOOP) => return FS_ERR_INVALID_INPUT,
        Some(libc::ENOSYS) => return FS_ERR_UNSUPPORTED,
        _ => {}
    }
    match kind {
        std::io::ErrorKind::NotFound => FS_ERR_NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => FS_ERR_PERMISSION_DENIED,
        std::io::ErrorKind::IsADirectory => FS_ERR_IS_DIRECTORY,
        std::io::ErrorKind::AlreadyExists => FS_ERR_ALREADY_EXISTS,
        std::io::ErrorKind::InvalidInput => FS_ERR_INVALID_INPUT,
        std::io::ErrorKind::NotADirectory => FS_ERR_NOT_DIRECTORY,
        std::io::ErrorKind::CrossesDevices => FS_ERR_CROSS_DEVICE,
        std::io::ErrorKind::Unsupported => FS_ERR_UNSUPPORTED,
        _ => FS_ERR_OTHER,
    }
}

/// Maps a `std::io::Error` into the `(err_code_u8, message)` wire tuple used by `fs` and `datetime`.
pub fn map_fs_io_error(error: impl std::borrow::Borrow<std::io::Error>) -> (u8, String) {
    let err = error.borrow();
    (
        fs_error_code(err.kind(), err.raw_os_error()),
        err.to_string(),
    )
}

/// Allocates an `[0u8, err_code_u8, ...utf8_err_msg...]` wire handle from a `std::io::Error`.
pub fn alloc_fs_io_err_wire(error: impl std::borrow::Borrow<std::io::Error>) -> *mut ObjHeader {
    let err = error.borrow();
    alloc_err_wire(
        fs_error_code(err.kind(), err.raw_os_error()),
        &err.to_string(),
    )
}

/// Encodes an absent-path (`ENOENT`) `metadata` response:
/// `[1u8, 0u8 /* exists=0 */, 0u8 /* kind=0 */, 0..0]` (27 bytes total).
pub const fn encode_fs_metadata_absent() -> [u8; 27] {
    let mut out = [0u8; 27];
    out[0] = WIRE_OK;
    out
}

/// Encodes an existing-path `metadata` response:
/// `[1u8, 1u8, kind_u8, size_u64_be, unix_mode_u32_be, mtime_sec_i64_be, mtime_nsec_u32_be]` (27 bytes).
pub fn encode_fs_metadata_present(
    kind: u8,
    size: u64,
    unix_mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
) -> [u8; 27] {
    let mut out = [0u8; 27];
    out[0] = WIRE_OK;
    out[1] = 1;
    out[2] = kind;
    let size_b = size.to_be_bytes();
    out[3..11].copy_from_slice(&size_b);
    let mode_b = unix_mode.to_be_bytes();
    out[11..15].copy_from_slice(&mode_b);
    let sec_b = mtime_sec.to_be_bytes();
    out[15..23].copy_from_slice(&sec_b);
    let nsec_b = mtime_nsec.to_be_bytes();
    out[23..27].copy_from_slice(&nsec_b);
    out
}

/// Encodes a sorted directory listing into `[1u8, count_u32_be, ...(kind_u8, name_len_u32_be, name_utf8)...]`.
pub fn encode_fs_list_dir(entries: &[(u8, String)]) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(entries.len()).map_err(|_| "directory entry count exceeds u32")?;
    let mut w = WireWriter::with_capacity(entries.len().saturating_mul(16).saturating_add(5));
    w.push_u8(WIRE_OK);
    w.push_u32_be(count);
    for (kind, name) in entries {
        w.push_u8(*kind);
        w.push_len_prefixed_str(name)?;
    }
    Ok(w.into_vec())
}

/// Formats 16 random bytes as 32 lowercase hexadecimal ASCII characters.
pub fn format_hex_128(bytes: [u8; 16]) -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Rejects path strings containing interior NUL bytes.
pub fn validate_no_nul(s: &str) -> Result<&str, &'static str> {
    if s.as_bytes().contains(&0) {
        Err("path contains NUL byte")
    } else {
        Ok(s)
    }
}

/// Rejects empty path strings or strings containing NUL bytes.
pub fn validate_non_empty_path(s: &str) -> Result<&str, &'static str> {
    if s.is_empty() {
        return Err("path must not be empty");
    }
    validate_no_nul(s)
}

// ---------------------------------------------------------------------------
// Pure Watch Wire Helpers
// ---------------------------------------------------------------------------

/// One watch event emitted by `rt_watch_poll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEventRecord {
    pub kind: u8,
    pub raw_fflags: u32,
    pub path: String,
}

/// Parses `paths_wire`: `count_u32_be` + `(len_u32_be, path_utf8)*`.
pub fn parse_watch_paths_wire(wire: &[u8]) -> Result<Vec<String>, &'static str> {
    if wire.is_empty() {
        return Ok(Vec::new());
    }
    let mut r = WireReader::new(wire);
    let count = r.read_u32_be()? as usize;
    if count > MAX_WIRE_ITEMS {
        return Err("watch path count exceeds maximum");
    }
    let mut paths = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let s = r.read_len_prefixed_str()?;
        validate_non_empty_path(s)?;
        paths.push(s.to_owned());
    }
    if r.remaining() != 0 {
        return Err("trailing bytes in watch paths wire");
    }
    Ok(paths)
}

/// Encodes watch events into `[1u8, event_count_u32_be, ...(kind_u8, raw_fflags_u32_be, path_len_u32_be, path_utf8)...]`.
pub fn encode_watch_events_wire(events: &[WatchEventRecord]) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(events.len()).map_err(|_| "watch event count exceeds u32")?;
    let mut w = WireWriter::with_capacity(events.len().saturating_mul(32).saturating_add(5));
    w.push_u8(WIRE_OK);
    w.push_u32_be(count);
    for ev in events {
        w.push_u8(ev.kind);
        w.push_u32_be(ev.raw_fflags);
        w.push_len_prefixed_str(&ev.path)?;
    }
    Ok(w.into_vec())
}

// ---------------------------------------------------------------------------
// Pure Datetime & TZif Validation Helpers
// ---------------------------------------------------------------------------

/// Encodes a UTC timestamp as 12 big-endian bytes: `[epoch_sec_i64_be (8B), subsec_nanos_u32_be (4B)]`.
pub fn encode_utc_timestamp(epoch_sec: i64, subsec_nanos: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0..8].copy_from_slice(&epoch_sec.to_be_bytes());
    out[8..12].copy_from_slice(&subsec_nanos.to_be_bytes());
    out
}

/// Validates an IANA timezone name for safe lookup under `/usr/share/zoneinfo/<tz_name>`.
///
/// Rejects empty strings, leading `/`, `..` or `.` segments, NUL bytes, backslashes,
/// control characters, trailing `/`, empty segments (`//`), and names > 255 bytes.
pub fn validate_tz_name(tz_name: &str) -> Result<&str, &'static str> {
    if tz_name.is_empty() || tz_name.len() > 255 {
        return Err("invalid timezone name length");
    }
    if tz_name.starts_with('/') || tz_name.ends_with('/') {
        return Err("timezone name must be relative");
    }
    for b in tz_name.bytes() {
        if b == 0 || b == b'\\' || !(0x21..0x7F).contains(&b) {
            return Err("invalid character in timezone name");
        }
    }
    for segment in tz_name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("path traversal segment rejected in timezone name");
        }
    }
    Ok(tz_name)
}

/// Extracts a validated IANA timezone name from a `/etc/localtime` symlink target
/// (e.g. `"/var/db/timezone/zoneinfo/America/New_York"` -> `Some("America/New_York")`).
pub fn extract_zoneinfo_tz(link_target: &str) -> Option<&str> {
    const MARKER: &str = "zoneinfo/";
    let idx = link_target.rfind(MARKER)?;
    let candidate = link_target.get(idx.saturating_add(MARKER.len())..)?;
    validate_tz_name(candidate).ok()
}

// ---------------------------------------------------------------------------
// Pure SQLite TLV Wire Helpers
// ---------------------------------------------------------------------------

/// Decoded SQLite bind parameter or result cell value.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// Values for one statement.
#[derive(Debug, PartialEq)]
pub struct SqlBindings {
    /// Where the connection keeps the prepared statement, if it does.
    pub place: Option<usize>,
    /// The statement runs once for each list. There is at least one.
    pub lists: Vec<Vec<SqlValue>>,
}

/// Parses the place of the statement, or -1, as an `i32`, and then the lists
/// of its values. Each list has a `u32` count followed by tagged values.
pub fn parse_sql_bindings(wire: &[u8]) -> Result<SqlBindings, &'static str> {
    let mut r = WireReader::new(wire);
    let place = usize::try_from(r.read_u32_be()?.cast_signed()).ok();
    let mut lists = vec![parse_sql_values(&mut r)?];
    while r.remaining() != 0 {
        lists.push(parse_sql_values(&mut r)?);
    }
    Ok(SqlBindings { place, lists })
}

fn parse_sql_values(r: &mut WireReader<'_>) -> Result<Vec<SqlValue>, &'static str> {
    let count = r.read_u32_be()? as usize;
    if count > MAX_WIRE_ITEMS {
        return Err("sql parameter count exceeds maximum");
    }
    let mut params = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let tag = r.read_u8()?;
        let val = match tag {
            SQL_TAG_NULL => SqlValue::Null,
            SQL_TAG_INT => SqlValue::Int(r.read_i64_be()?),
            SQL_TAG_FLOAT => SqlValue::Float(f64::from_bits(r.read_u64_be()?)),
            SQL_TAG_TEXT => SqlValue::Text(r.read_len_prefixed_str()?.to_owned()),
            SQL_TAG_BLOB => SqlValue::Blob(r.read_len_prefixed_bytes()?.to_vec()),
            _ => return Err("unknown sql parameter tag"),
        };
        params.push(val);
    }
    Ok(params)
}

/// Encodes one list of values for a statement without a place.
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_sql_params_wire(params: &[SqlValue]) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(params.len()).map_err(|_| "sql parameter count exceeds u32")?;
    let mut w = WireWriter::with_capacity(params.len().saturating_mul(12).saturating_add(8));
    w.push_u32_be(u32::MAX);
    w.push_u32_be(count);
    for val in params {
        encode_sql_value(&mut w, val)?;
    }
    Ok(w.into_vec())
}

fn encode_sql_value(w: &mut WireWriter, val: &SqlValue) -> Result<(), &'static str> {
    match val {
        SqlValue::Null => {
            w.push_u8(SQL_TAG_NULL);
            Ok(())
        }
        SqlValue::Int(i) => {
            w.push_u8(SQL_TAG_INT);
            w.push_i64_be(*i);
            Ok(())
        }
        SqlValue::Float(f) => {
            w.push_u8(SQL_TAG_FLOAT);
            w.push_u64_be(f.to_bits());
            Ok(())
        }
        SqlValue::Text(s) => {
            w.push_u8(SQL_TAG_TEXT);
            w.push_len_prefixed_str(s)
        }
        SqlValue::Blob(b) => {
            w.push_u8(SQL_TAG_BLOB);
            w.push_len_prefixed_bytes(b)
        }
    }
}

/// Encodes a successful SQLite query response:
/// `[1u8, changes_i64_be, has_rowid_u8, last_insert_rowid_i64_be, col_count_u32_be, ...(col_name_len_u32_be, col_name_utf8)..., row_count_u32_be, ...(for each row*col: tag_u8 + encoded_val)...]`.
pub fn encode_sql_result_wire(
    changes: i64,
    last_insert_rowid: Option<i64>,
    col_names: &[String],
    rows: &[Vec<SqlValue>],
) -> Result<Vec<u8>, &'static str> {
    let col_count = u32::try_from(col_names.len()).map_err(|_| "sql column count exceeds u32")?;
    let row_count = u32::try_from(rows.len()).map_err(|_| "sql row count exceeds u32")?;
    let mut w = WireWriter::with_capacity(32);
    w.push_u8(WIRE_OK);
    w.push_i64_be(changes);
    w.push_u8(u8::from(last_insert_rowid.is_some()));
    w.push_i64_be(last_insert_rowid.unwrap_or_default());
    w.push_u32_be(col_count);
    for name in col_names {
        w.push_len_prefixed_str(name)?;
    }
    w.push_u32_be(row_count);
    for row in rows {
        if row.len() != col_names.len() {
            return Err("sql row column count mismatch");
        }
        for cell in row {
            encode_sql_value(&mut w, cell)?;
        }
    }
    Ok(w.into_vec())
}

/// The start of the first block of an open statement: the status, the number
/// of the statement and the names of its columns.
pub fn encode_sql_columns(number: i64, columns: &[String]) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(columns.len()).map_err(|_| "sql column count exceeds u32")?;
    let mut w = WireWriter::with_capacity(32);
    w.push_u8(WIRE_OK);
    w.push_i64_be(number);
    w.push_u32_be(count);
    for name in columns {
        w.push_len_prefixed_str(name)?;
    }
    Ok(w.into_vec())
}

/// Appends a block to `head`: whether more rows follow, the rows, and the code
/// and text of the error that comes after them, or code 0.
pub fn encode_sql_block(
    head: Vec<u8>,
    rows: &[Vec<SqlValue>],
    more: bool,
    failure: Option<&(u8, String)>,
) -> Result<Vec<u8>, &'static str> {
    let count = u32::try_from(rows.len()).map_err(|_| "sql row count exceeds u32")?;
    let mut w = WireWriter { buf: head };
    w.push_u8(u8::from(more));
    w.push_u32_be(count);
    for cell in rows.iter().flatten() {
        encode_sql_value(&mut w, cell)?;
    }
    match failure {
        None => w.push_u8(0),
        Some((code, text)) => {
            w.push_u8(*code);
            w.push_bytes(text.as_bytes());
        }
    }
    Ok(w.into_vec())
}

// ---------------------------------------------------------------------------
// Pure HTTP Wire & Header Validation Helpers
// ---------------------------------------------------------------------------

/// A validated view of the request. Headers and body borrow the Finch
/// wire buffer until the synchronous exchange resets the curl handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequestSpec<'wire> {
    pub version_pref: u8,
    pub follow_redirects: bool,
    pub timeout_ms: i64,
    pub max_response_bytes: Option<usize>,
    pub headers: Vec<(&'wire str, &'wire [u8])>,
    pub body: &'wire [u8],
}

/// Validates an HTTP method token (non-empty RFC 9110 tchar token, no CR/LF/NUL/spaces).
pub fn validate_http_method(method: &str) -> Result<&str, &'static str> {
    if method.is_empty() || method.len() > 64 {
        return Err("invalid HTTP method length");
    }
    for b in method.bytes() {
        let valid = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        if !valid {
            return Err("invalid character in HTTP method");
        }
    }
    Ok(method)
}

/// Validates an HTTP URL string (non-empty, http:// or https://, no NUL/CR/LF).
pub fn validate_http_url(url: &str) -> Result<&str, &'static str> {
    if url.is_empty() {
        return Err("HTTP URL must not be empty");
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("HTTP URL must start with http:// or https://");
    }
    if url.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
        return Err("HTTP URL contains forbidden control character");
    }
    Ok(url)
}

/// Validates a single HTTP header `(name, value)` pair against CRLF / NUL injection.
/// A value that somebody passes on may have bytes that are not UTF-8.
pub fn validate_http_header_pair(name: &str, value: &[u8]) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("HTTP header name must not be empty");
    }
    if name
        .bytes()
        .any(|b| b == 0 || b == b'\r' || b == b'\n' || b == b':' || b <= 0x20 || b >= 0x7F)
    {
        return Err("invalid character in HTTP header name");
    }
    if value.iter().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err("invalid control character in HTTP header value");
    }
    Ok(())
}

/// Parses `req_wire`:
/// `version_pref_u8 (0=auto, 1=h1.1, 2=h2, 3=h3)` + `flags_u8` + `timeout_ms_i64_be`
/// + optional `max_response_bytes_i64_be` (flag 2, independent of redirect flag 1)
/// + `header_count_u32_be` + `(k_len_u32_be, k, v_len_u32_be, v)*` + `body_len_u32_be` + `body_bytes`.
pub fn parse_http_request_wire(wire: &[u8]) -> Result<HttpRequestSpec<'_>, &'static str> {
    let mut r = WireReader::new(wire);
    let version_pref = r.read_u8()?;
    if version_pref > HTTP_VER_3 {
        return Err("invalid HTTP version preference");
    }
    let flags = r.read_u8()?;
    if flags & !3 != 0 {
        return Err("invalid HTTP request flags");
    }
    let follow_redirects = flags & 1 != 0;
    let timeout_ms = r.read_i64_be()?;
    if timeout_ms < 0 {
        return Err("negative HTTP timeout_ms");
    }
    let max_response_bytes = if flags & 2 != 0 {
        Some(usize::try_from(r.read_i64_be()?).map_err(|_| "negative HTTP response limit")?)
    } else {
        None
    };
    let header_count = r.read_u32_be()? as usize;
    if header_count > MAX_WIRE_ITEMS {
        return Err("HTTP header count exceeds maximum");
    }
    let mut headers = Vec::with_capacity(header_count.min(32));
    for _ in 0..header_count {
        let k = r.read_len_prefixed_str()?;
        let v = r.read_len_prefixed_bytes()?;
        validate_http_header_pair(k, v)?;
        headers.push((k, v));
    }
    let body = r.read_len_prefixed_bytes()?;
    if r.remaining() != 0 {
        return Err("trailing bytes in HTTP request wire");
    }
    Ok(HttpRequestSpec {
        version_pref,
        follow_redirects,
        timeout_ms,
        max_response_bytes,
        headers,
        body,
    })
}

/// Parses a raw HTTP response header line (`"Name: Value\r\n"`) into `(name, value)`.
/// Returns `None` for status lines (`"HTTP/1.1 200 OK\r\n"`), empty lines, or non-header lines.
/// Trims leading and trailing ASCII OWS (`' '`, `'\t'`) from `bytes`.
fn trim_ascii_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len().saturating_sub(1)];
        } else {
            break;
        }
    }
    bytes
}

/// Parses a single `Name: Value\r\n` HTTP response header line received from libcurl.
/// Returns `None` for the blank line at the end. The error says why a line is not a
/// header. The caller must report it, since a header that is only missing misleads.
/// A value can have bytes that are not UTF-8, and the library decides about them.
pub fn parse_http_header_line(raw: &[u8]) -> Result<Option<(String, Vec<u8>)>, &'static str> {
    let mut trimmed = raw;
    while let Some(&last) = trimmed.last() {
        if last == b'\r' || last == b'\n' {
            trimmed = &trimmed[..trimmed.len().saturating_sub(1)];
        } else {
            break;
        }
    }
    if trimmed.is_empty() {
        return Ok(None);
    }
    let colon = trimmed.iter().position(|&b| b == b':').unwrap_or(0);
    let name_bytes = trim_ascii_ows(&trimmed[..colon]);
    if name_bytes.is_empty() {
        return Err("a response header has no name");
    }
    let val_bytes = trim_ascii_ows(&trimmed[colon.saturating_add(1)..]);
    let name = core::str::from_utf8(name_bytes)
        .map_err(|_| "the name of a response header is not valid UTF-8")?;
    Ok(Some((name.to_owned(), val_bytes.to_vec())))
}

/// Encodes a successful HTTP exchange response directly into one RC=1 Finch
/// `[UInt8]` buffer without allocating an intermediate `Vec<u8>`.
#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
pub fn encode_http_response_wire_handle(
    status: u16,
    negotiated_ver: u8,
    headers: &[(String, Vec<u8>)],
    body: &[u8],
) -> Result<*mut ObjHeader, &'static str> {
    let hdr_count =
        u32::try_from(headers.len()).map_err(|_| "HTTP response header count overflow")?;
    let body_len = u32::try_from(body.len()).map_err(|_| "wire payload exceeds u32 length")?;
    let mut total: usize = 1 + 2 + 1 + 4 + 4;
    for (k, v) in headers {
        let k_len = u32::try_from(k.len()).map_err(|_| "wire payload exceeds u32 length")?;
        let v_len = u32::try_from(v.len()).map_err(|_| "wire payload exceeds u32 length")?;
        total = total
            .checked_add(4usize.saturating_add(k_len as usize))
            .and_then(|n| n.checked_add(4usize.saturating_add(v_len as usize)))
            .ok_or("HTTP response wire length overflow")?;
    }
    total = total
        .checked_add(body_len as usize)
        .ok_or("HTTP response wire length overflow")?;

    try_alloc_u8_array_with(total, |out| {
        let mut pos = 0usize;
        let write_slice =
            |dst: &mut [u8], pos: &mut usize, src: &[u8]| -> Result<(), &'static str> {
                let end = pos
                    .checked_add(src.len())
                    .ok_or("HTTP response wire offset overflow")?;
                let slot = dst
                    .get_mut(*pos..end)
                    .ok_or("HTTP response wire buffer overflow")?;
                slot.copy_from_slice(src);
                *pos = end;
                Ok(())
            };
        write_slice(out, &mut pos, &[WIRE_OK])?;
        write_slice(out, &mut pos, &status.to_be_bytes())?;
        write_slice(out, &mut pos, &[negotiated_ver])?;
        write_slice(out, &mut pos, &hdr_count.to_be_bytes())?;
        for (k, v) in headers {
            let k_len = u32::try_from(k.len()).map_err(|_| "wire payload exceeds u32 length")?;
            write_slice(out, &mut pos, &k_len.to_be_bytes())?;
            write_slice(out, &mut pos, k.as_bytes())?;
            let v_len = u32::try_from(v.len()).map_err(|_| "wire payload exceeds u32 length")?;
            write_slice(out, &mut pos, &v_len.to_be_bytes())?;
            write_slice(out, &mut pos, v)?;
        }
        write_slice(out, &mut pos, &body_len.to_be_bytes())?;
        write_slice(out, &mut pos, body)?;
        Ok(())
    })
}

/// Encodes a successful HTTP exchange response:
/// `[1u8, status_u16_be, negotiated_ver_u8 (1=h1, 2=h2, 3=h3), resp_hdr_count_u32_be, ...(k_len_u32_be, k, v_len_u32_be, v)..., resp_body_len_u32_be, resp_body_bytes]`.
pub fn encode_http_response_wire(
    status: u16,
    negotiated_ver: u8,
    headers: &[(String, Vec<u8>)],
    body: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let hdr_count =
        u32::try_from(headers.len()).map_err(|_| "HTTP response header count overflow")?;
    let mut w = WireWriter::with_capacity(body.len().saturating_add(64));
    w.push_u8(WIRE_OK);
    w.push_u16_be(status);
    w.push_u8(negotiated_ver);
    w.push_u32_be(hdr_count);
    for (k, v) in headers {
        w.push_len_prefixed_str(k)?;
        w.push_len_prefixed_bytes(v)?;
    }
    w.push_len_prefixed_bytes(body)?;
    Ok(w.into_vec())
}
