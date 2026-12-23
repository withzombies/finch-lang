//! Native SQLite3 runtime (`rt_sqlite_open`, `rt_sqlite_close`,
//! `rt_sqlite_query`) linked directly against system `-lsqlite3`.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Input, buffer_export};
use finch_abi::ObjHeader;

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
use crate::batteries_sys::wire_sys::encode_sql_result_wire;
use crate::batteries_sys::wire_sys::{
    SqlValue, alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle, parse_sql_params_wire,
    validate_no_nul,
};

// Keep bridge failures separate from SQLite primary result codes. In
// particular the filesystem's 5 and 6 mean SQLITE_BUSY and SQLITE_LOCKED
// here. Mirror these private wire tags in stdlib/sqlite/wire.finch.
/// Another connection has the lock. The text is the time to wait in milliseconds.
pub const SQL_BRIDGE_LOCKED: u8 = 0xfb;
pub const SQL_BRIDGE_TEXT: u8 = 0xfc;
pub const SQL_BRIDGE_INPUT: u8 = 0xfd;
pub const SQL_BRIDGE_FAILURE: u8 = 0xfe;
pub const SQL_BRIDGE_STATEMENT: u8 = 0xff;

/// SQLite open mode flags matching `<sqlite3.h>`.
pub(crate) const SQLITE_OPEN_READONLY: i32 = 0x0000_0001;
pub(crate) const SQLITE_OPEN_READWRITE: i32 = 0x0000_0002;
pub(crate) const SQLITE_OPEN_CREATE: i32 = 0x0000_0004;
pub(crate) const SQLITE_OPEN_MEMORY: i32 = 0x0000_0080;
pub(crate) const SQLITE_OPEN_FULLMUTEX: i32 = 0x0001_0000;

/// Pure mapper translating Finch open mode (`0=rw_create, 1=readonly, 2=in_memory`)
/// into `sqlite3_open_v2` flags with `SQLITE_OPEN_FULLMUTEX`.
pub(crate) const fn map_sqlite_open_flags(flags: i64) -> Result<i32, &'static str> {
    match flags {
        0 => Ok(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX),
        1 => Ok(SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX),
        2 => Ok(SQLITE_OPEN_READWRITE
            | SQLITE_OPEN_CREATE
            | SQLITE_OPEN_MEMORY
            | SQLITE_OPEN_FULLMUTEX),
        _ => Err("invalid sqlite open flags (expected 0, 1, or 2)"),
    }
}

/// Keep the primary code of an extended SQLite error. An unexpected success
/// or reserved wire tag falls back to SQLITE_ERROR.
pub(crate) const fn sqlite_rc_to_u8(rc: i32) -> u8 {
    let primary = (rc & 0xFF) as u8;
    if primary == 0 || primary >= SQL_BRIDGE_LOCKED {
        1
    } else {
        primary
    }
}

/// Pure helper resolving effective open path (`":memory:"` when `flags == 2` and path empty).
pub(crate) fn resolve_sqlite_open_path(path: &str, flags: i64) -> Result<&str, &'static str> {
    validate_no_nul(path)?;
    if flags == 2 && path.is_empty() {
        return Ok(":memory:");
    }
    if path.is_empty() {
        return Err("sqlite database path must not be empty");
    }
    Ok(path)
}

/// Marshals a raw SQLite `SQLITE_TEXT` column pointer and byte count into [`SqlValue::Text`].
/// SQLite stores any bytes as text. Returns `None` for bytes that are not UTF-8.
///
/// # Safety
/// If `ptr` is non-null and `n_bytes > 0`, `ptr` must be valid for reads of
/// `n_bytes as usize` bytes for the duration of this call.
// KANI: proof_batt_sys_sqlite_tlv_and_flags
pub unsafe fn sqlite_text_from_raw(ptr: *const u8, n_bytes: i32) -> Option<SqlValue> {
    let len = usize::try_from(n_bytes).unwrap_or(0);
    if ptr.is_null() || len == 0 {
        Some(SqlValue::Text(String::new()))
    } else {
        // SAFETY: Caller guarantees `ptr` points to `len` readable bytes.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
        let text = core::str::from_utf8(bytes).ok()?;
        Some(SqlValue::Text(text.to_owned()))
    }
}

/// Marshals a raw SQLite `SQLITE_BLOB` column pointer and byte count into [`SqlValue::Blob`].
///
/// # Safety
/// If `ptr` is non-null and `n_bytes > 0`, `ptr` must be valid for reads of
/// `n_bytes as usize` bytes for the duration of this call.
// KANI: proof_batt_sys_sqlite_tlv_and_flags
pub unsafe fn sqlite_blob_from_raw(ptr: *const core::ffi::c_void, n_bytes: i32) -> SqlValue {
    let len = usize::try_from(n_bytes).unwrap_or(0);
    if ptr.is_null() || len == 0 {
        SqlValue::Blob(Vec::new())
    } else {
        // SAFETY: Caller guarantees `ptr` points to `len` readable bytes.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let bytes = unsafe { core::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        SqlValue::Blob(bytes.to_vec())
    }
}

/// Computes the next byte offset into a SQL batch buffer from a `sqlite3_prepare_v2`
/// `pzTail` pointer without assuming NUL termination or constructing out-of-bounds offsets.
pub fn sqlite_next_stmt_offset(
    sql_len: usize,
    offset: usize,
    rem: &[u8],
    tail_ptr: *const core::ffi::c_char,
) -> usize {
    if tail_ptr.is_null() {
        return sql_len;
    }
    let start_addr = rem.as_ptr().addr();
    let tail_addr = tail_ptr.addr();
    if tail_addr >= start_addr && tail_addr <= start_addr.saturating_add(rem.len()) {
        offset.saturating_add(tail_addr.saturating_sub(start_addr))
    } else {
        sql_len
    }
}

/// A zero SQLite busy timeout means "do not wait". Preserve that stricter
/// policy and otherwise use the earlier wait limit. SQLite does not wait at all
/// if the task does it instead. None means time ran out.
pub(crate) fn sqlite_busy_cap(local: i32, left_ms: Option<i64>, task_waits: bool) -> Option<i32> {
    let cap = crate::scope::deadline::limit_millis(i64::from(local), left_ms)?;
    Some(if local > 0 && !task_waits {
        cap as i32
    } else {
        0
    })
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
mod os_impl {
    use std::cell::Cell;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::sync::{Arc, Mutex};

    use crate::batteries::registry::Registry;

    use super::*;

    #[repr(C)]
    struct Sqlite3Db {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    const SQLITE_OK: c_int = 0;
    const SQLITE_BUSY: c_int = 5;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_INTEGER: c_int = 1;
    const SQLITE_FLOAT: c_int = 2;
    const SQLITE_TEXT: c_int = 3;
    const SQLITE_BLOB: c_int = 4;
    const SQLITE_NULL: c_int = 5;
    const SQLITE_TRANSIENT: isize = -1;

    #[link(name = "sqlite3")]
    // SAFETY: System libsqlite3 C ABI declarations matching `<sqlite3.h>` (macOS/Linux).
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe extern "C" {
        fn sqlite3_open_v2(
            filename: *const c_char,
            pp_db: *mut *mut Sqlite3Db,
            flags: c_int,
            z_vfs: *const c_char,
        ) -> c_int;
        fn sqlite3_close_v2(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_errmsg(db: *mut Sqlite3Db) -> *const c_char;
        fn sqlite3_errstr(rc: c_int) -> *const c_char;
        fn sqlite3_prepare_v2(
            db: *mut Sqlite3Db,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_busy_timeout(db: *mut Sqlite3Db, millis: c_int) -> c_int;
        fn sqlite3_progress_handler(
            db: *mut Sqlite3Db,
            interval: c_int,
            callback: Option<extern "C" fn(*mut c_void) -> c_int>,
            data: *mut c_void,
        );
        fn sqlite3_bind_parameter_count(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int;
        fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, val: i64) -> c_int;
        fn sqlite3_bind_double(stmt: *mut Sqlite3Stmt, idx: c_int, val: f64) -> c_int;
        fn sqlite3_bind_text(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_char,
            n_bytes: c_int,
            destructor: isize,
        ) -> c_int;
        fn sqlite3_bind_blob(
            stmt: *mut Sqlite3Stmt,
            idx: c_int,
            val: *const c_void,
            n_bytes: c_int,
            destructor: isize,
        ) -> c_int;
        fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_column_name(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_char;
        fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64;
        fn sqlite3_column_double(stmt: *mut Sqlite3Stmt, col: c_int) -> f64;
        fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8;
        fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_void;
        fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int;
        fn sqlite3_get_autocommit(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_changes(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_total_changes(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_last_insert_rowid(db: *mut Sqlite3Db) -> i64;
    }

    struct SqliteConn {
        raw: *mut Sqlite3Db,
        // The connection's own busy timeout. None until it is read, and again
        // after a statement that can change it.
        busy_ms: Cell<Option<c_int>>,
    }

    // SAFETY: Every `SqliteConn` is opened with `SQLITE_OPEN_FULLMUTEX` and
    // additionally serialized behind a Rust `Mutex<SqliteConn>`.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe impl Send for SqliteConn {}

    impl Drop for SqliteConn {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: `self.raw` is a live `sqlite3*` exclusively owned by this guard.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe {
                    let _ = sqlite3_close_v2(self.raw);
                }
                self.raw = core::ptr::null_mut();
            }
        }
    }

    struct OwnedStmt(*mut Sqlite3Stmt);

    impl Drop for OwnedStmt {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a live prepared `sqlite3_stmt*` owned by this guard.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe {
                    let _ = sqlite3_finalize(self.0);
                }
                self.0 = core::ptr::null_mut();
            }
        }
    }

    fn expired() -> (u8, String) {
        (
            SQL_BRIDGE_FAILURE,
            "SQLite request deadline expired".to_owned(),
        )
    }

    // SQLite invokes this synchronously on the calling thread. It observes
    // the time and the task's cancellation request, and never calls SQLite.
    extern "C" fn check_progress(_: *mut c_void) -> c_int {
        c_int::from(
            crate::scope::deadline::expired() || crate::io::deadline::check_cancellation().is_err(),
        )
    }

    /// A statement can wait in preparation or execution. Scope every
    /// temporary busy cap and VM progress hook to the connection mutex.
    struct StatementBudget<'a> {
        conn: &'a SqliteConn,
        original: c_int,
        installed: c_int,
        // A wait in SQLite blocks an OS thread, which the owner of the lock may
        // need. The caller can run a statement again if it is alone and outside
        // a transaction, so its task sleeps between tries instead.
        task_waits: bool,
    }

    impl<'a> StatementBudget<'a> {
        fn install(conn: &'a SqliteConn, sql: &[u8], alone: bool) -> Result<Self, (u8, String)> {
            if crate::scope::deadline::remaining().is_some_and(|left| left.is_zero()) {
                return Err(expired());
            }
            // Preserve explicitly requested changes to the connection's busy policy.
            let original = if names_busy_timeout(sql) {
                conn.busy_ms.set(None);
                0
            } else if let Some(known) = conn.busy_ms.get() {
                known
            } else {
                let read = Self::busy_timeout(conn)?;
                conn.busy_ms.set(Some(read));
                read
            };
            // SAFETY: conn's mutex is held and its handle is live.
            // KANI: proof_sqlite_wait_budget
            let autocommit = unsafe { sqlite3_get_autocommit(conn.raw) } != 0;
            // SAFETY: conn's mutex is held. The static callback takes no
            // borrowed state, and Drop removes it before releasing the lock.
            // KANI: proof_sqlite_wait_budget
            unsafe {
                sqlite3_progress_handler(
                    conn.raw,
                    1024,
                    Some(check_progress),
                    core::ptr::null_mut(),
                )
            };
            let mut guard = Self {
                conn,
                original,
                installed: original,
                task_waits: alone && autocommit && original > 0,
            };
            guard.refresh()?;
            Ok(guard)
        }

        fn busy_timeout(conn: &SqliteConn) -> Result<c_int, (u8, String)> {
            let mut raw_stmt = core::ptr::null_mut();
            // SAFETY: The connection is locked, the SQL literal is terminated,
            // and raw_stmt is live writable storage. SQLite permits a null tail.
            // KANI: proof_sqlite_wait_budget
            let rc = unsafe {
                sqlite3_prepare_v2(
                    conn.raw,
                    c"PRAGMA busy_timeout".as_ptr(),
                    -1,
                    &mut raw_stmt,
                    core::ptr::null_mut(),
                )
            };
            let statement = OwnedStmt(raw_stmt);
            if rc != SQLITE_OK || raw_stmt.is_null() {
                return Err((
                    SQL_BRIDGE_FAILURE,
                    "cannot read SQLite busy policy".to_owned(),
                ));
            }
            // SAFETY: The statement is live and fully owned by this guard.
            // KANI: proof_sqlite_wait_budget
            if unsafe { sqlite3_step(statement.0) } != SQLITE_ROW {
                return Err((SQL_BRIDGE_FAILURE, "missing SQLite busy policy".to_owned()));
            }
            // SAFETY: PRAGMA busy_timeout produced one row with one integer column.
            // KANI: proof_sqlite_wait_budget
            let millis = unsafe { sqlite3_column_int64(statement.0, 0) };
            Ok(millis.clamp(0, i64::from(c_int::MAX)) as c_int)
        }

        fn refresh(&mut self) -> Result<(), (u8, String)> {
            let left = crate::scope::deadline::remaining_millis();
            let cap = sqlite_busy_cap(self.original, left, self.task_waits).ok_or_else(expired)?;
            if cap != self.installed {
                // SAFETY: The same locked live connection remains owned by the guard.
                // KANI: proof_sqlite_wait_budget
                let rc = unsafe { sqlite3_busy_timeout(self.conn.raw, cap) };
                if rc != SQLITE_OK {
                    return Err((SQL_BRIDGE_FAILURE, "cannot limit SQLite wait".to_owned()));
                }
                self.installed = cap;
            }
            Ok(())
        }

        /// The error for a statement that stopped with `rc`.
        fn failure(&self, rc: c_int) -> (u8, String) {
            if self.task_waits && rc & 0xFF == SQLITE_BUSY {
                return (SQL_BRIDGE_LOCKED, self.original.to_string());
            }
            // SAFETY: conn's mutex is held and its handle is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            (sqlite_rc_to_u8(rc), unsafe {
                read_db_errmsg(self.conn.raw, rc)
            })
        }
    }

    impl Drop for StatementBudget<'_> {
        fn drop(&mut self) {
            // SAFETY: The connection is exclusively locked until after this
            // guard is dropped. No callback outlives the request.
            // KANI: proof_sqlite_wait_budget
            unsafe {
                sqlite3_progress_handler(self.conn.raw, 0, None, core::ptr::null_mut());
                if self.installed != self.original {
                    let _ = sqlite3_busy_timeout(self.conn.raw, self.original);
                }
            }
        }
    }

    static CONNECTIONS: Registry<Arc<Mutex<SqliteConn>>> = Registry::new();

    /// Reads the latest error message for `db`, falling back to `sqlite3_errstr(rc)`.
    ///
    /// # Safety
    /// `db` must be null or a valid live `sqlite3*`.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn read_db_errmsg(db: *mut Sqlite3Db, rc: c_int) -> String {
        let ptr = if !db.is_null() {
            // SAFETY: Caller guarantees `db` is a valid live `sqlite3*`.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            unsafe { sqlite3_errmsg(db) }
        } else {
            // SAFETY: `sqlite3_errstr` returns a static NUL-terminated string.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            unsafe { sqlite3_errstr(rc) }
        };
        if ptr.is_null() {
            return format!("sqlite error {rc}");
        }
        // SAFETY: SQLite returns a valid NUL-terminated UTF-8 error message pointer.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn open_db(path: &str, open_flags: i32) -> Result<i64, (u8, String)> {
        let cpath = CString::new(path)
            .map_err(|_| (SQL_BRIDGE_INPUT, "sqlite path contains NUL".to_owned()))?;
        let mut raw: *mut Sqlite3Db = core::ptr::null_mut();
        // SAFETY: `cpath` is NUL-terminated, `&mut raw` is writable, and `z_vfs` is null (default VFS).
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let rc =
            unsafe { sqlite3_open_v2(cpath.as_ptr(), &mut raw, open_flags, core::ptr::null()) };
        if rc != SQLITE_OK || raw.is_null() {
            // SAFETY: `raw` may be non-null even on failure; read error before closing.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let msg = unsafe { read_db_errmsg(raw, rc) };
            if !raw.is_null() {
                // SAFETY: Failed `sqlite3_open_v2` handle must still be closed to prevent leaks.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe {
                    let _ = sqlite3_close_v2(raw);
                }
            }
            return Err((sqlite_rc_to_u8(rc), msg));
        }

        CONNECTIONS
            .open(Arc::new(Mutex::new(SqliteConn {
                raw,
                busy_ms: Cell::new(None),
            })))
            .map_err(|_| (SQL_BRIDGE_FAILURE, "sqlite handle limit".to_owned()))
    }

    fn unknown(db_id: i64) -> (u8, String) {
        (SQL_BRIDGE_INPUT, format!("unknown sqlite db_id {db_id}"))
    }

    pub(super) fn close_db(db_id: i64) -> Result<(), (u8, String)> {
        CONNECTIONS
            .take(db_id)
            .map(drop)
            .ok_or_else(|| unknown(db_id))
    }

    /// Binds `params` (1-indexed) onto `stmt`.
    ///
    /// # Safety
    /// `db` and `stmt` must be valid live SQLite handles.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn bind_params(
        db: *mut Sqlite3Db,
        stmt: *mut Sqlite3Stmt,
        params: &[SqlValue],
    ) -> Result<(), (u8, String)> {
        static EMPTY_NON_NULL: [u8; 1] = [0u8];
        for (i, val) in params.iter().enumerate() {
            let idx = c_int::try_from(i.saturating_add(1))
                .map_err(|_| (SQL_BRIDGE_INPUT, "too many sqlite bind params".to_owned()))?;
            let rc = match val {
                SqlValue::Null => {
                    // SAFETY: `stmt` is live and `idx >= 1`.
                    // KANI: proof_batt_sys_sqlite_tlv_and_flags
                    unsafe { sqlite3_bind_null(stmt, idx) }
                }
                SqlValue::Int(v) => {
                    // SAFETY: `stmt` is live and `idx >= 1`.
                    // KANI: proof_batt_sys_sqlite_tlv_and_flags
                    unsafe { sqlite3_bind_int64(stmt, idx, *v) }
                }
                SqlValue::Float(v) => {
                    // SAFETY: `stmt` is live and `idx >= 1`.
                    // KANI: proof_batt_sys_sqlite_tlv_and_flags
                    unsafe { sqlite3_bind_double(stmt, idx, *v) }
                }
                SqlValue::Text(s) => {
                    let bytes = s.as_bytes();
                    let n = c_int::try_from(bytes.len()).map_err(|_| {
                        (
                            SQL_BRIDGE_INPUT,
                            "sqlite text param exceeds c_int".to_owned(),
                        )
                    })?;
                    let ptr = if bytes.is_empty() {
                        EMPTY_NON_NULL.as_ptr().cast::<c_char>()
                    } else {
                        bytes.as_ptr().cast::<c_char>()
                    };
                    // SAFETY: `ptr` is non-null and valid for `n` bytes; `SQLITE_TRANSIENT` copies immediately.
                    // KANI: proof_batt_sys_sqlite_tlv_and_flags
                    unsafe { sqlite3_bind_text(stmt, idx, ptr, n, SQLITE_TRANSIENT) }
                }
                SqlValue::Blob(b) => {
                    let n = c_int::try_from(b.len()).map_err(|_| {
                        (
                            SQL_BRIDGE_INPUT,
                            "sqlite blob param exceeds c_int".to_owned(),
                        )
                    })?;
                    let ptr = if b.is_empty() {
                        EMPTY_NON_NULL.as_ptr().cast::<c_void>()
                    } else {
                        b.as_ptr().cast::<c_void>()
                    };
                    // SAFETY: `ptr` is non-null and valid for `n` bytes; `SQLITE_TRANSIENT` copies immediately.
                    // KANI: proof_batt_sys_sqlite_tlv_and_flags
                    unsafe { sqlite3_bind_blob(stmt, idx, ptr, n, SQLITE_TRANSIENT) }
                }
            };
            if rc != SQLITE_OK {
                // SAFETY: `db` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let msg = unsafe { read_db_errmsg(db, rc) };
                return Err((sqlite_rc_to_u8(rc), msg));
            }
        }
        Ok(())
    }

    /// SQLite leaves autocommit mode for as long as a transaction is open.
    pub(super) fn in_transaction(db_id: i64) -> Option<bool> {
        let conn_arc = CONNECTIONS.get(db_id)?;
        let conn = conn_arc.lock().ok()?;
        if conn.raw.is_null() {
            return None;
        }
        // SAFETY: The registry entry keeps the handle open and its mutex is held.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        Some(unsafe { sqlite3_get_autocommit(conn.raw) } == 0)
    }

    fn extra_statement() -> (u8, String) {
        (
            SQL_BRIDGE_STATEMENT,
            "expected one SQLite statement, use execBatch for multiple statements".to_owned(),
        )
    }

    /// Separate keywords, quoted tokens and punctuation, skipping SQLite
    /// whitespace and comments. Doubled quote escapes form adjacent quoted
    /// tokens, which also keeps every embedded semicolon inside a token.
    fn sql_tokens(mut sql: &[u8]) -> impl Iterator<Item = &[u8]> {
        std::iter::from_fn(move || {
            loop {
                sql = sql.trim_ascii_start();
                if let Some(rest) = sql.strip_prefix(b"--") {
                    sql = rest.splitn(2, |&b| b == b'\n').nth(1).unwrap_or_default();
                    continue;
                }
                if let Some(rest) = sql.strip_prefix(b"/*") {
                    let end = rest.windows(2).position(|w| w == b"*/")?;
                    sql = &rest[end + 2..];
                    continue;
                }
                if let Some(rest) = sql.strip_prefix(b"\xef\xbb\xbf") {
                    sql = rest;
                    continue;
                }
                let (&first, rest) = sql.split_first()?;
                let len = match first {
                    b'\'' | b'"' | b'`' | b'[' => {
                        let quote = if first == b'[' { b']' } else { first };
                        rest.iter()
                            .position(|&b| b == quote)
                            .map_or(sql.len(), |i| i + 2)
                    }
                    b'a'..=b'z' | b'A'..=b'Z' => sql
                        .iter()
                        .take_while(|b| b.is_ascii_alphabetic() || **b == b'_')
                        .count(),
                    _ => 1,
                };
                let (token, tail) = sql.split_at(len);
                sql = tail;
                return Some(token);
            }
        })
    }

    /// The tokens after the keyword, if the first statement is a PRAGMA.
    fn pragma_tokens(sql: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
        let mut tokens = sql_tokens(sql);
        let keyword = tokens.find(|&t| {
            t != b";"
                && !t.eq_ignore_ascii_case(b"EXPLAIN")
                && !t.eq_ignore_ascii_case(b"QUERY")
                && !t.eq_ignore_ascii_case(b"PLAN")
        });
        keyword
            .is_some_and(|t| t.eq_ignore_ascii_case(b"PRAGMA"))
            .then_some(tokens)
    }

    /// Some PRAGMAs (for example busy_timeout) change the connection during
    /// preparation. Validate their tail before even calling sqlite3_prepare_v2.
    /// Other statements, including triggers, use SQLite's own statement boundary.
    fn pragma_has_tail(sql: &[u8]) -> bool {
        pragma_tokens(sql)
            .is_some_and(|mut tokens| tokens.any(|t| t == b";") && tokens.any(|t| t != b";"))
    }

    /// Whether the first statement reads or changes the busy timeout. The name
    /// can be in quotes.
    fn names_busy_timeout(sql: &[u8]) -> bool {
        pragma_tokens(sql).is_some_and(|tokens| {
            tokens.take_while(|&t| t != b";").any(|t| {
                t.windows(12)
                    .any(|s| s.eq_ignore_ascii_case(b"busy_timeout"))
            })
        })
    }

    /// The names of the columns that the statement returns now.
    ///
    /// # Safety
    /// `stmt` is a live prepared statement that no other thread uses.
    // SAFETY: Each name is copied before the next call into SQLite.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn column_names(stmt: *mut Sqlite3Stmt) -> Vec<String> {
        // SAFETY: The caller keeps `stmt` alive.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let count = unsafe { sqlite3_column_count(stmt) };
        (0..count)
            .map(|column| {
                // SAFETY: `column < count` on a live statement.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let name = unsafe { sqlite3_column_name(stmt, column) };
                if name.is_null() {
                    return String::new();
                }
                // SAFETY: SQLite returns NUL-terminated text that lives until the
                // next call for this statement.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    pub(super) fn query_db(
        db_id: i64,
        sql: &str,
        params: Option<&[SqlValue]>,
    ) -> Result<Vec<u8>, (u8, String)> {
        let conn_arc = CONNECTIONS.get(db_id).ok_or_else(|| unknown(db_id))?;

        let conn = if let Some(deadline) = crate::scope::deadline::current() {
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(expired());
                }
                match conn_arc.try_lock() {
                    Ok(conn) => break conn,
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err((
                            SQL_BRIDGE_FAILURE,
                            "sqlite connection lock poisoned".to_owned(),
                        ));
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(left.min(std::time::Duration::from_millis(1)));
                    }
                }
            }
        } else {
            conn_arc.lock().map_err(|_| {
                (
                    SQL_BRIDGE_FAILURE,
                    "sqlite connection lock poisoned".to_owned(),
                )
            })?
        };
        let db = conn.raw;
        if db.is_null() {
            return Err((SQL_BRIDGE_INPUT, "sqlite connection is closed".to_owned()));
        }

        let sql_bytes = sql.as_bytes();
        if params.is_some() && pragma_has_tail(sql_bytes) {
            return Err(extra_statement());
        }
        let mut offset: usize = 0;
        let mut total_changes: i64 = 0;
        let mut last_rowid: i64 = 0;
        let mut final_cols: Vec<String> = Vec::new();
        let mut final_rows: Vec<Vec<SqlValue>> = Vec::new();

        while offset < sql_bytes.len() {
            let rem = match sql_bytes.get(offset..) {
                Some(r) => r,
                None => break,
            };
            if rem.iter().all(|b| b.is_ascii_whitespace()) {
                break;
            }
            let mut budget = StatementBudget::install(&conn, rem, params.is_some())?;
            let n_byte = c_int::try_from(rem.len())
                .map_err(|_| (SQL_BRIDGE_INPUT, "SQL text exceeds c_int length".to_owned()))?;
            let mut raw_stmt: *mut Sqlite3Stmt = core::ptr::null_mut();
            let mut tail_ptr: *const c_char = core::ptr::null();

            // SAFETY: `db` is live; `rem.as_ptr()` is valid for `n_byte` bytes; out pointers are valid.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let prep_rc = unsafe {
                sqlite3_prepare_v2(
                    db,
                    rem.as_ptr().cast::<c_char>(),
                    n_byte,
                    &mut raw_stmt,
                    &mut tail_ptr,
                )
            };
            if prep_rc != SQLITE_OK {
                return Err(budget.failure(prep_rc));
            }

            // Compute next offset from `tail_ptr` safely within `rem`.
            let next_offset = sqlite_next_stmt_offset(sql_bytes.len(), offset, rem, tail_ptr);

            if raw_stmt.is_null() {
                if next_offset <= offset {
                    break;
                }
                offset = next_offset;
                continue;
            }

            let stmt_guard = OwnedStmt(raw_stmt);
            // SQLite reads a parameter without a value as NULL, such as `:id`,
            // which Finch has no way to bind.
            // SAFETY: `stmt_guard.0` is a live prepared statement.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let wanted = unsafe { sqlite3_bind_parameter_count(stmt_guard.0) };
            let given = params.map_or(0, <[SqlValue]>::len);
            if usize::try_from(wanted).unwrap_or(0) > given {
                return Err((
                    SQL_BRIDGE_STATEMENT,
                    format!(
                        "the statement has {wanted} parameters and {given} values were given; write parameters as $1 or ?"
                    ),
                ));
            }
            if let Some(bindings) = params {
                // SQLite finds the boundary even for triggers with semicolons
                // inside their body. Reject another statement before stepping.
                if sql_tokens(&sql_bytes[next_offset..]).any(|t| t != b";") {
                    return Err(extra_statement());
                }
                // SAFETY: `db` and `stmt_guard.0` are live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe { bind_params(db, stmt_guard.0, bindings)? };
            }

            // SAFETY: `db` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let changes_before = unsafe { sqlite3_total_changes(db) };
            let mut cols: Option<Vec<String>> = None;
            let mut rows: Vec<Vec<SqlValue>> = Vec::new();
            loop {
                budget.refresh()?;
                // SAFETY: `stmt_guard.0` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let step_rc = unsafe { sqlite3_step(stmt_guard.0) };
                if step_rc != SQLITE_ROW && step_rc != SQLITE_DONE {
                    return Err(budget.failure(step_rc));
                }
                // The first step prepares the statement again if another
                // connection has changed the table. Only then the columns are
                // those of the rows.
                // SAFETY: `stmt_guard.0` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let cols = cols.get_or_insert_with(|| unsafe { column_names(stmt_guard.0) });
                if step_rc == SQLITE_ROW {
                    let mut row = Vec::with_capacity(cols.len());
                    for (c, name) in cols.iter().enumerate() {
                        let c_idx = c_int::try_from(c).unwrap_or(0);
                        // SAFETY: `c_idx < col_count` on stepped row.
                        // KANI: proof_batt_sys_sqlite_tlv_and_flags
                        let ctype = unsafe { sqlite3_column_type(stmt_guard.0, c_idx) };
                        let cell = match ctype {
                            SQLITE_NULL => SqlValue::Null,
                            SQLITE_INTEGER => {
                                // SAFETY: `stmt_guard.0` is on a valid row.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                SqlValue::Int(unsafe { sqlite3_column_int64(stmt_guard.0, c_idx) })
                            }
                            SQLITE_FLOAT => {
                                // SAFETY: `stmt_guard.0` is on a valid row.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                SqlValue::Float(unsafe {
                                    sqlite3_column_double(stmt_guard.0, c_idx)
                                })
                            }
                            SQLITE_TEXT => {
                                // SAFETY: `stmt_guard.0` is on a valid row; call text before bytes per SQLite docs.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                let ptr = unsafe { sqlite3_column_text(stmt_guard.0, c_idx) };
                                // SAFETY: `stmt_guard.0` is on a valid row.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                let n = unsafe { sqlite3_column_bytes(stmt_guard.0, c_idx) };
                                // SAFETY: `ptr` points to `n` valid bytes owned by `stmt` when non-null and `n > 0`.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                match unsafe { sqlite_text_from_raw(ptr, n) } {
                                    Some(text) => text,
                                    None => {
                                        return Err((
                                            SQL_BRIDGE_TEXT,
                                            format!("column '{name}' holds text that is not UTF-8"),
                                        ));
                                    }
                                }
                            }
                            SQLITE_BLOB => {
                                // SAFETY: `stmt_guard.0` is on a valid row; call blob before bytes.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                let ptr = unsafe { sqlite3_column_blob(stmt_guard.0, c_idx) };
                                // SAFETY: `stmt_guard.0` is on a valid row.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                let n = unsafe { sqlite3_column_bytes(stmt_guard.0, c_idx) };
                                // SAFETY: `ptr` points to `n` valid bytes owned by `stmt` when non-null and `n > 0`.
                                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                                unsafe { sqlite_blob_from_raw(ptr, n) }
                            }
                            _ => SqlValue::Null,
                        };
                        row.push(cell);
                    }
                    rows.push(row);
                } else {
                    break;
                }
            }

            // Finalize statement before reading `changes` / `last_insert_rowid` or preparing next.
            drop(stmt_guard);

            // `changes` keeps the count of an earlier INSERT, UPDATE or DELETE
            // after any other statement. The total tells whether this one counts.
            // SAFETY: `db` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            if unsafe { sqlite3_total_changes(db) } != changes_before {
                // SAFETY: `db` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let ch = unsafe { sqlite3_changes(db) };
                total_changes = total_changes.saturating_add(i64::from(ch));
                // SAFETY: `db` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                last_rowid = unsafe { sqlite3_last_insert_rowid(db) };
            }
            if let Some(cols) = cols.filter(|cols| !cols.is_empty()) {
                final_cols = cols;
                final_rows = rows;
            }

            if params.is_some() || next_offset <= offset {
                break;
            }
            offset = next_offset;
        }

        encode_sql_result_wire(total_changes, last_rowid, &final_cols, &final_rows)
            .map_err(|m| (SQL_BRIDGE_FAILURE, m.to_owned()))
    }
}

#[cfg(any(not(any(target_os = "macos", target_os = "linux")), miri, kani))]
mod os_impl {
    use super::*;

    pub(super) fn open_db(_path: &str, _open_flags: i32) -> Result<i64, (u8, String)> {
        Err((
            SQL_BRIDGE_FAILURE,
            "sqlite3 C FFI unavailable under Miri/Kani".to_owned(),
        ))
    }

    pub(super) fn close_db(db_id: i64) -> Result<(), (u8, String)> {
        if db_id <= 0 {
            Err((SQL_BRIDGE_INPUT, "invalid sqlite db_id".to_owned()))
        } else {
            Err((
                SQL_BRIDGE_FAILURE,
                "sqlite3 C FFI unavailable under Miri/Kani".to_owned(),
            ))
        }
    }

    pub(super) fn in_transaction(_db_id: i64) -> Option<bool> {
        None
    }

    pub(super) fn query_db(
        db_id: i64,
        _sql: &str,
        _params: Option<&[SqlValue]>,
    ) -> Result<Vec<u8>, (u8, String)> {
        if db_id <= 0 {
            return Err((SQL_BRIDGE_INPUT, "invalid sqlite db_id".to_owned()));
        }
        Err((
            SQL_BRIDGE_FAILURE,
            "sqlite3 C FFI unavailable under Miri/Kani".to_owned(),
        ))
    }
}

buffer_export! {
    /// Opens a SQLite3 database connection with `SQLITE_OPEN_FULLMUTEX`.
    ///
    /// `flags`: `0 = rw_create`, `1 = readonly`, `2 = in_memory`.
    /// Returns `[1u8, db_id_i64_be]` on success or `[0u8, err_code_u8, ...msg]` on error.
    fn rt_sqlite_open(path: input, flags: i64) -> *mut ObjHeader => sqlite_open;
}

fn sqlite_open(path: Input<'_>, flags: i64) -> *mut ObjHeader {
    if crate::scope::deadline::expired() {
        return alloc_err_wire(SQL_BRIDGE_FAILURE, "SQLite request deadline expired");
    }
    let open_flags = match map_sqlite_open_flags(flags) {
        Ok(f) => f,
        Err(msg) => return alloc_err_wire(SQL_BRIDGE_INPUT, msg),
    };
    let path_s = match path.owned_text() {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(SQL_BRIDGE_INPUT, msg),
    };
    let resolved = match resolve_sqlite_open_path(&path_s, flags) {
        Ok(p) => p,
        Err(msg) => return alloc_err_wire(SQL_BRIDGE_FAILURE, msg),
    };
    let result = crate::sched::native::foreign(|| os_impl::open_db(resolved, open_flags));
    match result {
        Ok(db_id) => alloc_ok_wire(&db_id.to_be_bytes()),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

/// Closes a previously opened SQLite3 database connection handle.
///
/// Returns `[1u8]` on success or `[0u8, err_code_u8, ...msg]` on error.
///
/// # Safety
/// Safe to invoke with any `i64`; caller owns the returned RC=1 handle.
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_sqlite_tlv_and_flags
pub unsafe extern "C" fn rt_sqlite_close(db_id: i64) -> *mut ObjHeader {
    let result = crate::sched::native::foreign(|| os_impl::close_db(db_id));
    match result {
        Ok(()) => alloc_ok_wire(&[]),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

buffer_export! {
    /// Release an owned connection after leaving the cleanup mask. SQLite
    /// may need to finish an outstanding transaction while closing.
    fn rt_sqlite_dispose(db_id: i64) -> i64 => dispose_db;
}

fn dispose_db(db_id: i64) -> i64 {
    super::dispose::defer(move || {
        let _ = os_impl::close_db(db_id);
    });
    0
}

buffer_export! {
    /// An empty wire selects `execBatch`. A 32-bit count followed by bindings
    /// selects one statement, including when the count is zero.
    fn rt_sqlite_query(
        db_id: i64,
        sql: input,
        params_wire: input,
    ) -> *mut ObjHeader => sqlite_query;
}

fn sqlite_query(db_id: i64, sql: Input<'_>, params_wire: Input<'_>) -> *mut ObjHeader {
    if crate::scope::deadline::expired() {
        return alloc_err_wire(SQL_BRIDGE_FAILURE, "SQLite request deadline expired");
    }
    let sql_s = match sql.owned_text() {
        Ok(s) => s,
        Err(msg) => return alloc_err_wire(SQL_BRIDGE_INPUT, msg),
    };
    if let Err(msg) = validate_no_nul(&sql_s) {
        return alloc_err_wire(SQL_BRIDGE_STATEMENT, msg);
    }
    let params = match params_wire.bytes() {
        [] => None,
        bytes => match parse_sql_params_wire(bytes) {
            Ok(p) => Some(p),
            Err(msg) => return alloc_err_wire(SQL_BRIDGE_INPUT, msg),
        },
    };
    let result =
        crate::sched::native::foreign(|| os_impl::query_db(db_id, &sql_s, params.as_deref()));
    match result {
        Ok(wire) => alloc_u8_array_handle(&wire),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

buffer_export! {
    /// Whether a transaction is open: 1, 0, or -1 for an unknown handle.
    fn rt_sqlite_in_transaction(db_id: i64) -> i64 => sqlite_in_transaction;
}

fn sqlite_in_transaction(db_id: i64) -> i64 {
    crate::sched::native::foreign(|| os_impl::in_transaction(db_id)).map_or(-1, i64::from)
}
