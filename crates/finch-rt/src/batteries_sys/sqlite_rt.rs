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

use crate::batteries::input::{Input, NewBytes, buffer_export};
use finch_abi::ObjHeader;

use crate::batteries_sys::sqlite_place;
use crate::batteries_sys::wire_sys::{
    SqlBindings, SqlValue, alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle,
    parse_sql_bindings, validate_no_nul,
};
#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
use crate::batteries_sys::wire_sys::{
    encode_sql_block, encode_sql_columns, encode_sql_result_wire,
};

// Keep bridge failures separate from SQLite primary result codes. In
// particular the filesystem's 5 and 6 mean SQLITE_BUSY and SQLITE_LOCKED
// here. Mirror these private wire tags in stdlib/sqlite/wire.finch.
/// The write failed while it was being stored, so nobody knows whether it is.
pub const SQL_BRIDGE_UNKNOWN: u8 = 0xf8;
/// The statement has to begin again on another thread. Finch never sees this.
pub(super) const SQL_BRIDGE_MOVE: u8 = 0xf9;
/// The statement writes, and the caller allows only reading.
pub const SQL_BRIDGE_WRITES: u8 = 0xfa;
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

/// A violated constraint keeps its sort: the second byte of the extended code
/// is added to this. SQLite has no primary code nearby.
pub(crate) const SQL_CONSTRAINT: u8 = 200;

/// A read transaction that wants to write after somebody else has. To wait for
/// a lock would not help. SQLite has no primary code with this number either.
pub(crate) const SQL_CONFLICT: u8 = 199;

/// Keep the primary code of an extended SQLite error, the conflict, or the sort
/// of a violated constraint. An unexpected success or reserved wire tag falls back to
/// SQLITE_ERROR.
pub(crate) const fn sqlite_rc_to_u8(rc: i32) -> u8 {
    const VIOLATION: u8 = 19;
    const BUSY_SNAPSHOT: i32 = 517;
    if rc & 0xFFFF == BUSY_SNAPSHOT {
        return SQL_CONFLICT;
    }
    let primary = (rc & 0xFF) as u8;
    let sort = (rc >> 8) & 0xFF;
    if primary == VIOLATION && sort > 0 && sort < (SQL_BRIDGE_UNKNOWN - SQL_CONSTRAINT) as i32 {
        return SQL_CONSTRAINT + sort as u8;
    }
    if primary == 0 || primary >= SQL_BRIDGE_UNKNOWN {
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

/// Whether SQLite may stop the statement. `commits` says that it has begun to
/// store the changes. It asks once more after that, and would then report an
/// interrupt for a write that is stored. What is left to do is short.
pub(crate) fn sqlite_must_stop(is_wanted: bool, commits: bool) -> bool {
    is_wanted && !commits
}

/// Whether nobody knows if a failed write is stored. If the disk fails during the
/// commit, SQLite undoes the changes, but the file can already have all of them
/// and a crash would then bring them back. Before the commit nothing is stored.
/// Every other error of a commit, such as a lock, leaves nothing.
pub(crate) fn sqlite_outcome_is_unknown(rc: i32, commits: bool) -> bool {
    const IOERR: i32 = 10;
    const INTERRUPT: i32 = 9;
    commits && matches!(rc & 0xFF, IOERR | INTERRUPT)
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(any(miri, kani))))]
mod os_impl {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};

    use crate::batteries::registry::Registry;
    use crate::batteries_sys::sqlite_place as place;
    use crate::batteries_sys::sqlite_rows::{
        Api, Connection, End, Kept, OpenRows, OwnedStmt, SQLITE_DONE, SQLITE_OK, SQLITE_ROW,
        read_block, read_row,
    };
    use crate::batteries_sys::sqlite_short::{self, Instruction};
    use crate::batteries_sys::sqlite_text::{can_repeat, insert_target, sql_tokens};

    use super::*;

    #[repr(C)]
    struct Sqlite3Db {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Sqlite3Stmt {
        _private: [u8; 0],
    }

    const SQLITE_BUSY: u8 = 5;
    const SQLITE_TXN_WRITE: c_int = 2;
    const SQLITE_STMTSTATUS_REPREPARE: c_int = 5;
    const SQLITE_INTERRUPT: c_int = 9;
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
        fn sqlite3_extended_errcode(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_prepare_v2(
            db: *mut Sqlite3Db,
            z_sql: *const c_char,
            n_byte: c_int,
            pp_stmt: *mut *mut Sqlite3Stmt,
            pz_tail: *mut *const c_char,
        ) -> c_int;
        fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_reset(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_clear_bindings(stmt: *mut Sqlite3Stmt) -> c_int;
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
        fn sqlite3_stmt_readonly(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_stmt_isexplain(stmt: *mut Sqlite3Stmt) -> c_int;
        fn sqlite3_stmt_status(stmt: *mut Sqlite3Stmt, what: c_int, reset: c_int) -> c_int;
        fn sqlite3_txn_state(db: *mut Sqlite3Db, schema: *const c_char) -> c_int;
        fn sqlite3_get_autocommit(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_changes(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_total_changes(db: *mut Sqlite3Db) -> c_int;
        fn sqlite3_last_insert_rowid(db: *mut Sqlite3Db) -> i64;
        fn sqlite3_update_hook(
            db: *mut Sqlite3Db,
            hook: extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64),
            context: *mut c_void,
        ) -> *mut c_void;
        fn sqlite3_commit_hook(
            db: *mut Sqlite3Db,
            hook: extern "C" fn(*mut c_void) -> c_int,
            context: *mut c_void,
        ) -> *mut c_void;
    }

    /// The real SQLite.
    struct System;

    // SAFETY: Each function is the SQLite call of the same name. Its column
    // pointers live until the next step.
    // KANI: proof_sqlite_open_statement
    unsafe impl Api for System {
        type Db = *mut Sqlite3Db;
        type Stmt = *mut Sqlite3Stmt;

        // SAFETY: `stmt` is live, and nobody uses it afterwards.
        // KANI: proof_sqlite_open_statement
        unsafe fn finalize(stmt: Self::Stmt) -> c_int {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_open_statement
            unsafe { sqlite3_finalize(stmt) }
        }
        // SAFETY: `db` is live without statements, and nobody uses it afterwards.
        // KANI: proof_sqlite_open_statement
        unsafe fn close(db: Self::Db) {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_open_statement
            let _ = unsafe { sqlite3_close_v2(db) };
        }
        // SAFETY: `stmt` is live, and no other thread uses its connection.
        // KANI: proof_sqlite_kept_statement
        unsafe fn reset(stmt: Self::Stmt) {
            // The result repeats the error of the last step.
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_kept_statement
            unsafe {
                let _ = sqlite3_reset(stmt);
                let _ = sqlite3_clear_bindings(stmt);
            }
        }
        // SAFETY: `stmt` is live, and no other thread uses its connection.
        // KANI: proof_sqlite_block_copies
        unsafe fn step(stmt: Self::Stmt) -> c_int {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_step(stmt) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_type(stmt: Self::Stmt, col: c_int) -> c_int {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_type(stmt, col) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_int64(stmt: Self::Stmt, col: c_int) -> i64 {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_int64(stmt, col) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_double(stmt: Self::Stmt, col: c_int) -> f64 {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_double(stmt, col) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_text(stmt: Self::Stmt, col: c_int) -> *const u8 {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_text(stmt, col) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_blob(stmt: Self::Stmt, col: c_int) -> *const c_void {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_blob(stmt, col) }
        }
        // SAFETY: `stmt` is on a row that has the column `col`.
        // KANI: proof_sqlite_block_copies
        unsafe fn column_bytes(stmt: Self::Stmt, col: c_int) -> c_int {
            // SAFETY: As in `Api`.
            // KANI: proof_sqlite_block_copies
            unsafe { sqlite3_column_bytes(stmt, col) }
        }
    }

    struct SqliteConn {
        // Closes the statement that a reader left open, and then the database.
        conn: Connection<System>,
        // The connection's own busy timeout. None until it is read, and again
        // after a statement that can change it.
        busy_ms: Cell<Option<c_int>>,
    }

    // SAFETY: Every `SqliteConn` is opened with `SQLITE_OPEN_FULLMUTEX` and
    // additionally serialized behind a Rust `Mutex<SqliteConn>`. This includes
    // its open statement, which only the holder of the mutex steps or finalizes.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe impl Send for SqliteConn {}

    fn begin_again() -> (u8, String) {
        (SQL_BRIDGE_MOVE, String::new())
    }

    fn expired() -> (u8, String) {
        (
            SQL_BRIDGE_FAILURE,
            "SQLite request deadline expired".to_owned(),
        )
    }

    /// After how many of its steps SQLite asks `check_progress`.
    fn steps() -> c_int {
        #[cfg(test)]
        if let Some(steps) = tests::STEPS.get() {
            return steps;
        }
        1024
    }

    // SQLite invokes this synchronously on the calling thread. It observes
    // the time and the task's cancellation request, and never calls SQLite.
    // A statement that waits for its first row or its write lock can end here
    // too, because only the commit sets `COMMITS`.
    extern "C" fn check_progress(_: *mut c_void) -> c_int {
        let is_wanted = place::must_move() || place::is_stopped();
        #[cfg(test)]
        let is_wanted = is_wanted || tests::STOPS.get();
        c_int::from(sqlite_must_stop(is_wanted, COMMITS.get()))
    }

    thread_local! {
        /// Whether the statement on this thread has begun to store its changes.
        static COMMITS: Cell<bool> = const { Cell::new(false) };
        /// Whether the statement on this thread must not store its changes, because
        /// its caller gets an error. `StatementBudget` takes this back at its end.
        static REFUSES: Cell<bool> = const { Cell::new(false) };
    }

    /// SQLite calls this on the thread of the statement before it commits a
    /// transaction with changes, in whichever of its databases they are. In an
    /// open transaction that is not before `COMMIT`. Zero lets it go on, and
    /// anything else turns the commit into a rollback.
    extern "C" fn note_commit(_: *mut c_void) -> c_int {
        COMMITS.set(true);
        c_int::from(REFUSES.get())
    }

    /// A statement can wait in preparation or execution. Scope every
    /// temporary busy cap and VM progress hook to the connection mutex.
    struct StatementBudget {
        db: *mut Sqlite3Db,
        original: c_int,
        installed: c_int,
        // A wait in SQLite blocks an OS thread, which the owner of the lock may
        // need. The caller can run a statement again if it is alone and outside
        // a transaction, so its task sleeps between tries instead.
        task_waits: bool,
    }

    impl StatementBudget {
        /// # Safety
        /// `db` is live, and the caller holds the mutex of its connection for
        /// as long as this value exists.
        // KANI: proof_sqlite_wait_budget
        unsafe fn install(
            db: *mut Sqlite3Db,
            busy_ms: &Cell<Option<c_int>>,
            sql: &[u8],
            alone: bool,
        ) -> Result<Self, (u8, String)> {
            if place::is_expired() {
                return Err(expired());
            }
            COMMITS.set(false);
            // Preserve explicitly requested changes to the connection's busy policy.
            let original = if names_busy_timeout(sql) {
                busy_ms.set(None);
                0
            } else if let Some(known) = busy_ms.get() {
                known
            } else {
                // SAFETY: The caller holds the mutex of this live connection.
                // KANI: proof_sqlite_wait_budget
                let read = unsafe { Self::busy_timeout(db) }?;
                busy_ms.set(Some(read));
                read
            };
            // SAFETY: the connection's mutex is held and its handle is live.
            // KANI: proof_sqlite_wait_budget
            let autocommit = unsafe { sqlite3_get_autocommit(db) } != 0;
            // SAFETY: the connection's mutex is held. The static callback takes no
            // borrowed state, and Drop removes it before releasing the lock.
            // KANI: proof_sqlite_wait_budget
            unsafe {
                sqlite3_progress_handler(db, steps(), Some(check_progress), core::ptr::null_mut())
            };
            let mut guard = Self {
                db,
                original,
                installed: original,
                task_waits: alone && autocommit && original > 0,
            };
            guard.refresh()?;
            Ok(guard)
        }

        /// # Safety
        /// As for `install`.
        // KANI: proof_sqlite_wait_budget
        unsafe fn busy_timeout(db: *mut Sqlite3Db) -> Result<c_int, (u8, String)> {
            // SAFETY: As for `install`.
            // KANI: proof_sqlite_wait_budget
            let millis = unsafe { own_number(db, b"PRAGMA busy_timeout") }.ok_or_else(|| {
                (
                    SQL_BRIDGE_FAILURE,
                    "cannot read SQLite busy policy".to_owned(),
                )
            })?;
            Ok(millis.clamp(0, i64::from(c_int::MAX)) as c_int)
        }

        fn refresh(&mut self) -> Result<(), (u8, String)> {
            let left = place::limit().map(crate::scope::deadline::millis_until);
            let cap = sqlite_busy_cap(self.original, left, self.task_waits).ok_or_else(expired)?;
            if cap != self.installed {
                // SAFETY: The same locked live connection remains owned by the guard.
                // KANI: proof_sqlite_wait_budget
                let rc = unsafe { sqlite3_busy_timeout(self.db, cap) };
                if rc != SQLITE_OK {
                    return Err((SQL_BRIDGE_FAILURE, "cannot limit SQLite wait".to_owned()));
                }
                self.installed = cap;
            }
            Ok(())
        }

        /// Lets a `COMMIT`, `ROLLBACK` or savepoint end undisturbed. SQLite can ask
        /// whether to stop after one has done its work, and would then report an
        /// interrupt for a transaction that is stored.
        fn protect(&self, sql: &[u8], writes: bool) {
            if !writes && !can_repeat(sql) {
                // SAFETY: The connection is locked, and SQLite permits no handler.
                // KANI: proof_sqlite_wait_budget
                unsafe { sqlite3_progress_handler(self.db, 0, None, core::ptr::null_mut()) };
            }
        }

        /// Whether this `COMMIT`, `ROLLBACK` or savepoint has no changes to write or to
        /// undo. Then it ends at once.
        fn ends_at_once(&self, sql: &[u8]) -> bool {
            let is = |word: &[u8]| {
                let first = sql_tokens(sql).find(|token| *token != b";");
                first.is_some_and(|first| first.eq_ignore_ascii_case(word))
            };
            // SAFETY: the connection's mutex is held and its handle is live. Null
            // asks for all its databases.
            // KANI: proof_sqlite_wait_budget
            let state = unsafe { sqlite3_txn_state(self.db, core::ptr::null()) };
            let ends = is(b"COMMIT") || is(b"END") || is(b"ROLLBACK") || is(b"RELEASE");
            is(b"SAVEPOINT") || (ends && state != SQLITE_TXN_WRITE)
        }

        /// Whether a write that is short in itself also waits for nothing else.
        /// One outside of a transaction waits for the disk at its end. In a
        /// transaction the first one can wait for the lock of another connection.
        /// `BEGIN` asks for that lock once, and then its task sleeps.
        fn waits_for_nothing(&self, sql: &[u8]) -> bool {
            // SAFETY: the connection's mutex is held and its handle is live.
            // KANI: proof_sqlite_wait_budget
            if unsafe { sqlite3_get_autocommit(self.db) } != 0 {
                return self.installed == 0
                    && sql_tokens(sql)
                        .next()
                        .is_some_and(|t| t.eq_ignore_ascii_case(b"BEGIN"));
            }
            // SAFETY: the connection's mutex is held and its handle is live. Null
            // asks for all its databases.
            // KANI: proof_sqlite_wait_budget
            unsafe { sqlite3_txn_state(self.db, core::ptr::null()) == SQLITE_TXN_WRITE }
        }

        /// Turns a result code into its error while SQLite still has the text.
        fn explain(&self, end: End) -> End {
            match end {
                End::Stopped(rc) => End::Failed(self.failure(rc)),
                end => end,
            }
        }

        /// The error for a statement that stopped with `rc`.
        fn failure(&self, rc: c_int) -> (u8, String) {
            if rc & 0xFF == SQLITE_INTERRUPT && place::must_move() && !place::is_stopped() {
                return begin_again();
            }
            // SAFETY: the connection's mutex is held and its handle is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let error = unsafe { last_error(self.db, rc) };
            if sqlite_outcome_is_unknown(rc, COMMITS.get()) {
                return (SQL_BRIDGE_UNKNOWN, error.1);
            }
            if self.task_waits && error.0 == SQLITE_BUSY {
                return (SQL_BRIDGE_LOCKED, self.original.to_string());
            }
            error
        }
    }

    impl Drop for StatementBudget {
        fn drop(&mut self) {
            // The statement was declared later, so it has ended already.
            REFUSES.set(false);
            // SAFETY: The connection is exclusively locked until after this
            // guard is dropped. No callback outlives the request.
            // KANI: proof_sqlite_wait_budget
            unsafe {
                sqlite3_progress_handler(self.db, 0, None, core::ptr::null_mut());
                if self.installed != self.original {
                    let _ = sqlite3_busy_timeout(self.db, self.original);
                }
            }
        }
    }

    struct SharedConn {
        busy: Mutex<bool>,
        released: Condvar,
        conn: Mutex<SqliteConn>,
    }

    struct BusyGuard<'a>(&'a SharedConn);

    impl Drop for BusyGuard<'_> {
        fn drop(&mut self) {
            let mut busy = self.0.busy.lock().unwrap_or_else(|e| e.into_inner());
            *busy = false;
            self.0.released.notify_one();
        }
    }

    struct ConnGuard<'a> {
        // Declared before `_busy` so the inner mutex unlocks before signaling waiters.
        guard: MutexGuard<'a, SqliteConn>,
        _busy: BusyGuard<'a>,
    }

    impl core::ops::Deref for ConnGuard<'_> {
        type Target = SqliteConn;

        fn deref(&self) -> &SqliteConn {
            &self.guard
        }
    }

    impl core::ops::DerefMut for ConnGuard<'_> {
        fn deref_mut(&mut self) -> &mut SqliteConn {
            &mut self.guard
        }
    }

    impl SharedConn {
        fn new(conn: SqliteConn) -> Self {
            Self {
                busy: Mutex::new(false),
                released: Condvar::new(),
                conn: Mutex::new(conn),
            }
        }

        fn lock_unbounded(&self) -> Result<ConnGuard<'_>, (u8, String)> {
            let mut busy = self.busy.lock().map_err(|_| lock_poisoned())?;
            while *busy {
                busy = self.released.wait(busy).map_err(|_| lock_poisoned())?;
            }
            *busy = true;
            drop(busy);
            let _busy = BusyGuard(self);
            let guard = self.conn.lock().map_err(|_| lock_poisoned())?;
            Ok(ConnGuard { guard, _busy })
        }

        /// The connection, unless a statement runs on it. This never waits.
        fn try_lock(&self) -> Option<ConnGuard<'_>> {
            let mut busy = self.busy.lock().ok()?;
            if *busy {
                return None;
            }
            *busy = true;
            drop(busy);
            let _busy = BusyGuard(self);
            let guard = self.conn.lock().ok()?;
            Some(ConnGuard { guard, _busy })
        }
    }

    fn lock_poisoned() -> (u8, String) {
        (
            SQL_BRIDGE_FAILURE,
            "sqlite connection lock poisoned".to_owned(),
        )
    }

    fn cancelled() -> (u8, String) {
        // SAFETY: `sqlite3_errstr` returns a static NUL-terminated string.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let msg = unsafe { read_db_errmsg(core::ptr::null_mut(), SQLITE_INTERRUPT) };
        (sqlite_rc_to_u8(SQLITE_INTERRUPT), msg)
    }

    static CONNECTIONS: Registry<Arc<SharedConn>> = Registry::new();

    /// The latest error of `db`, which a call has just reported as `rc`.
    ///
    /// # Safety
    /// `db` must be null or a valid live `sqlite3*`.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn last_error(db: *mut Sqlite3Db, rc: c_int) -> (u8, String) {
        let exact = if db.is_null() {
            rc
        } else {
            // SAFETY: The caller supplies a live database.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            unsafe { sqlite3_extended_errcode(db) }
        };
        let code = if exact & 0xFF == rc & 0xFF { exact } else { rc };
        // SAFETY: The caller supplies null or a live database.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        (sqlite_rc_to_u8(code), unsafe { read_db_errmsg(db, rc) })
    }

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

    /// What the statement that runs on this thread inserts.
    #[derive(Default)]
    struct Inserts {
        table: Vec<u8>,
        happened: bool,
    }

    thread_local! {
        static INSERTS: RefCell<Inserts> = RefCell::default();
    }

    /// SQLite calls this for each row that a statement or its triggers change.
    /// The row id of the last insert alone says nothing: it is still there
    /// after an UPDATE, and an insert into another table can give the same one.
    extern "C" fn note_change(
        _: *mut c_void,
        operation: c_int,
        _: *const c_char,
        table: *const c_char,
        _: i64,
    ) {
        const SQLITE_INSERT: c_int = 18;
        if operation != SQLITE_INSERT || table.is_null() {
            return;
        }
        // SAFETY: SQLite passes NUL-terminated text that lives during the call.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let table = unsafe { CStr::from_ptr(table) }.to_bytes();
        let _ = INSERTS.try_with(|inserts| {
            if let Ok(mut inserts) = inserts.try_borrow_mut() {
                inserts.happened = inserts.happened || inserts.table.eq_ignore_ascii_case(table);
            }
        });
    }

    /// Notes the inserts into `table` from now on.
    fn watch_inserts(table: &[u8]) {
        INSERTS.with_borrow_mut(|inserts| {
            inserts.happened = false;
            inserts.table.clear();
            inserts.table.extend_from_slice(table);
        });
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
            let error = unsafe { last_error(raw, rc) };
            if !raw.is_null() {
                // SAFETY: Failed `sqlite3_open_v2` handle must still be closed to prevent leaks.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe {
                    let _ = sqlite3_close_v2(raw);
                }
            }
            return Err(error);
        }

        // SAFETY: The database is open. The hooks need no context, and work
        // on any thread.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        unsafe {
            sqlite3_update_hook(raw, note_change, core::ptr::null_mut());
            // SQLite forbids a commit hook and a progress handler to use the
            // connection. These two only read and set flags of this thread.
            sqlite3_commit_hook(raw, note_commit, core::ptr::null_mut());
        }
        CONNECTIONS
            .open(Arc::new(SharedConn::new(SqliteConn {
                // SAFETY: The database is open, and only this value closes it.
                // KANI: proof_sqlite_open_statement
                conn: unsafe { Connection::new(raw) },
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
                let error = unsafe { last_error(db, rc) };
                return Err(error);
            }
        }
        Ok(())
    }

    /// SQLite leaves autocommit mode for as long as a transaction is open.
    pub(super) fn in_transaction(db_id: i64) -> Option<bool> {
        let conn_arc = CONNECTIONS.get(db_id)?;
        let conn = conn_arc.lock_unbounded().ok()?;
        // SAFETY: The registry entry keeps the handle open and its mutex is held.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        Some(unsafe { sqlite3_get_autocommit(conn.conn.db()) } == 0)
    }

    /// Ends the open statement of a cancelled task and rolls back its transaction.
    /// If a statement runs, this does nothing. Without a transaction SQLite
    /// refuses `ROLLBACK`, which changes nothing either.
    ///
    /// The work is bounded. `ROLLBACK` waits for no lock, because the transaction
    /// has all that it needs. It undoes the changes, as closing would.
    pub(super) fn roll_back(db_id: i64) {
        if let Some(shared) = CONNECTIONS.get(db_id)
            && let Some(mut guard) = shared.try_lock()
        {
            let SqliteConn { conn, busy_ms } = &mut *guard;
            conn.clear();
            let _ = place::cleaning_up(|| query_batch(conn.db(), busy_ms, "ROLLBACK"));
        }
    }

    fn extra_statement() -> (u8, String) {
        (
            SQL_BRIDGE_STATEMENT,
            "expected one SQLite statement, use execBatch for multiple statements".to_owned(),
        )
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

    /// Waits for the connection via `Condvar::wait_timeout`, honoring the
    /// task's deadline, cancellation, and the 1ms worker trial budget. Nobody
    /// reads a statement that is still open here, because the task whose turn
    /// it is has the connection to itself.
    fn lock(shared: &SharedConn) -> Result<ConnGuard<'_>, (u8, String)> {
        const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(2);
        let mut busy = shared.busy.lock().map_err(|_| lock_poisoned())?;
        while *busy {
            if place::is_expired() {
                return Err(expired());
            }
            if place::is_stopped() {
                return Err(cancelled());
            }
            if place::must_move() {
                return Err(begin_again());
            }
            let now = std::time::Instant::now();
            let mut wait = CANCEL_POLL;
            if let Some(deadline) = place::limit() {
                let left = deadline.saturating_duration_since(now);
                if left.is_zero() {
                    return Err(expired());
                }
                wait = wait.min(left);
            }
            if let Some(move_at) = place::moves_at() {
                let left = move_at.saturating_duration_since(now);
                if left.is_zero() {
                    return Err(begin_again());
                }
                wait = wait.min(left);
            }
            let (next_busy, _) = shared
                .released
                .wait_timeout(busy, wait)
                .map_err(|_| lock_poisoned())?;
            busy = next_busy;
        }
        if place::is_expired() {
            return Err(expired());
        }
        if place::is_stopped() {
            return Err(cancelled());
        }
        *busy = true;
        drop(busy);
        let _busy = BusyGuard(shared);
        let guard = shared.conn.lock().map_err(|_| lock_poisoned())?;
        Ok(ConnGuard { guard, _busy })
    }

    /// Prepares the statement at `offset` for `given` values, or as a part of a
    /// batch. Returns it, or None for a comment or an empty statement, and the
    /// offset of the next.
    ///
    /// # Safety
    /// `db` is live, and the caller holds the mutex of its connection for as
    /// long as the statement exists.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn prepare(
        db: *mut Sqlite3Db,
        budget: &StatementBudget,
        sql: &[u8],
        offset: usize,
        given: Option<usize>,
    ) -> Result<(Option<Prepared>, usize), (u8, String)> {
        #[cfg(test)]
        tests::PREPARED.set(tests::PREPARED.get() + 1);
        let rem = sql.get(offset..).unwrap_or_default();
        let n_byte = c_int::try_from(rem.len())
            .map_err(|_| (SQL_BRIDGE_INPUT, "SQL text exceeds c_int length".to_owned()))?;
        let mut raw_stmt: *mut Sqlite3Stmt = core::ptr::null_mut();
        let mut tail_ptr: *const c_char = core::ptr::null();
        // SAFETY: `db` is live; `rem.as_ptr()` is valid for `n_byte` bytes; out pointers are valid.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let rc = unsafe {
            sqlite3_prepare_v2(
                db,
                rem.as_ptr().cast::<c_char>(),
                n_byte,
                &mut raw_stmt,
                &mut tail_ptr,
            )
        };
        if rc != SQLITE_OK {
            return Err(budget.failure(rc));
        }
        let next = sqlite_next_stmt_offset(sql.len(), offset, rem, tail_ptr);
        if raw_stmt.is_null() {
            return Ok((None, next));
        }
        // SAFETY: SQLite just made this statement, and nobody else has it.
        // KANI: proof_sqlite_open_statement
        let owner = unsafe { OwnedStmt::new(raw_stmt) };
        // SQLite reads a parameter without a value as NULL, such as `:id`,
        // which Finch has no way to bind.
        // SAFETY: `raw_stmt` is a live prepared statement.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let wanted = unsafe { sqlite3_bind_parameter_count(raw_stmt) };
        let wanted = usize::try_from(wanted).unwrap_or(0);
        check_count(wanted, given.unwrap_or(0))?;
        // SQLite finds the boundary even for triggers with semicolons
        // inside their body. Reject another statement before stepping.
        if given.is_some() && sql_tokens(sql.get(next..).unwrap_or_default()).any(|t| t != b";") {
            return Err(extra_statement());
        }
        let prepared = Prepared {
            owner,
            stmt: raw_stmt,
            wanted,
        };
        Ok((Some(prepared), next))
    }

    struct Prepared {
        owner: OwnedStmt<System>,
        stmt: *mut Sqlite3Stmt,
        wanted: usize,
    }

    fn check_count(wanted: usize, given: usize) -> Result<(), (u8, String)> {
        if wanted <= given {
            return Ok(());
        }
        Err((
            SQL_BRIDGE_STATEMENT,
            format!(
                "the statement has {wanted} parameters and {given} values were given; write parameters as $1 or ?"
            ),
        ))
    }

    /// What the statements of one call did.
    #[derive(Default)]
    struct Outcome {
        changes: i64,
        last_rowid: Option<i64>,
        columns: Vec<String>,
        rows: Vec<Vec<SqlValue>>,
    }

    impl Outcome {
        /// Runs a statement to its end. It must be ready to start.
        ///
        /// # Safety
        /// `stmt` and `db` are live, and the caller holds the mutex of the
        /// connection.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        unsafe fn run(
            &mut self,
            db: *mut Sqlite3Db,
            stmt: *mut Sqlite3Stmt,
            text: &[u8],
            budget: &mut StatementBudget,
        ) -> Result<(), (u8, String)> {
            let target = insert_target(text);
            if let Some(table) = target {
                watch_inserts(table);
            }
            // SAFETY: `db` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let rowid_before = unsafe { sqlite3_last_insert_rowid(db) };
            // SAFETY: `db` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let changes_before = unsafe { sqlite3_total_changes(db) };
            // SAFETY: `stmt` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let writes = unsafe { sqlite3_stmt_readonly(stmt) } == 0;
            budget.protect(text, writes);
            let mut cols: Option<Vec<String>> = None;
            let mut rows: Vec<Vec<SqlValue>> = Vec::new();
            loop {
                // A write that has begun must not end between two rows, because
                // SQLite then stores it. Only `check_progress` and `REFUSES` undo it.
                if !writes || cols.is_none() {
                    budget.refresh()?;
                }
                // SAFETY: `stmt` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let step_rc = unsafe { sqlite3_step(stmt) };
                if step_rc != SQLITE_ROW && step_rc != SQLITE_DONE {
                    return Err(budget.failure(step_rc));
                }
                // The first step prepares the statement again if another
                // connection has changed the table. Only then the columns are
                // those of the rows.
                // SAFETY: `stmt` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let cols = cols.get_or_insert_with(|| unsafe { column_names(stmt) });
                if step_rc == SQLITE_DONE {
                    break;
                }
                // SAFETY: The step returned a row, and these are its columns.
                // KANI: proof_sqlite_block_copies
                let row = unsafe { read_row::<System>(stmt, cols) };
                // SQLite has made all changes before the first row. The caller drops
                // the statement after an error, and that would store them.
                rows.push(row.inspect_err(|_| REFUSES.set(true))?);
            }
            // `changes` keeps the count of an earlier INSERT, UPDATE or DELETE
            // after any other statement. The total tells whether this one counts.
            // SAFETY: `db` is live.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            if unsafe { sqlite3_total_changes(db) } != changes_before {
                // SAFETY: `db` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let ch = unsafe { sqlite3_changes(db) };
                self.changes = self.changes.saturating_add(i64::from(ch));
                // SAFETY: `db` is live.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let rowid = unsafe { sqlite3_last_insert_rowid(db) };
                // A virtual table does not call the hook, but its new row
                // usually has another number.
                if target.is_some()
                    && (rowid != rowid_before || INSERTS.with_borrow(|inserts| inserts.happened))
                {
                    self.last_rowid = Some(rowid);
                }
            }
            if let Some(cols) = cols.filter(|cols| !cols.is_empty()) {
                self.columns = cols;
                self.rows = rows;
            }
            Ok(())
        }

        fn encoded(&self) -> Result<Vec<u8>, (u8, String)> {
            encode_sql_result_wire(self.changes, self.last_rowid, &self.columns, &self.rows)
                .map_err(|m| (SQL_BRIDGE_FAILURE, m.to_owned()))
        }
    }

    pub(super) fn query_db(
        db_id: i64,
        sql: &str,
        bindings: Option<&SqlBindings>,
        may_write: bool,
    ) -> Result<Vec<u8>, (u8, String)> {
        let shared = CONNECTIONS.get(db_id).ok_or_else(|| unknown(db_id))?;
        let mut guard = lock(&shared)?;
        let SqliteConn { conn, busy_ms } = &mut *guard;
        conn.clear();
        match bindings {
            Some(bindings) => query_one(conn, busy_ms, sql, bindings, may_write),
            None => query_batch(conn.db(), busy_ms, sql),
        }
    }

    /// Whether `stmt` can change the database. SQLite answers for `EXPLAIN` of a
    /// write as for the write itself, but that only describes it.
    ///
    /// # Safety
    ///
    /// `stmt` is a live prepared statement.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn can_write(stmt: *mut Sqlite3Stmt) -> bool {
        // SAFETY: the caller guarantees that `stmt` is live.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        unsafe { sqlite3_stmt_readonly(stmt) == 0 && sqlite3_stmt_isexplain(stmt) == 0 }
    }

    /// Runs one statement for each list of values. A lock that another
    /// connection holds is reported only for a single list, because the caller
    /// then tries again from the start.
    fn query_one(
        conn: &mut Connection<System>,
        busy_ms: &Cell<Option<c_int>>,
        sql: &str,
        bindings: &SqlBindings,
        may_write: bool,
    ) -> Result<Vec<u8>, (u8, String)> {
        let db = conn.db();
        let text = sql.as_bytes();
        if pragma_has_tail(text) {
            return Err(extra_statement());
        }
        let found = bindings.place.and_then(|place| conn.reuse(place, sql));
        // SAFETY: `db` is live, and the caller holds its mutex until the end.
        // KANI: proof_sqlite_wait_budget
        let mut budget =
            unsafe { StatementBudget::install(db, busy_ms, text, bindings.lists.len() == 1) }?;
        let given = bindings.lists.iter().map(Vec::len).min().unwrap_or(0);
        let mut offset = 0;
        let kept = match found {
            Some(kept) => Some(kept),
            None => loop {
                // SAFETY: As above.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                let (prepared, next) = unsafe { prepare(db, &budget, text, offset, Some(given)) }?;
                if let Some(Prepared { owner, wanted, .. }) = prepared {
                    break Some(Kept {
                        text: sql.to_owned(),
                        stmt: owner,
                        wanted,
                        short: None,
                    });
                }
                if next <= offset || next >= text.len() {
                    break None;
                }
                offset = next;
            },
        };
        let mut outcome = Outcome::default();
        let Some(mut kept) = kept else {
            return outcome.encoded();
        };
        let Some(stmt) = kept.stmt.get() else {
            return outcome.encoded();
        };
        check_count(kept.wanted, given)?;
        // A PRAGMA can do its work while it is prepared.
        let place = bindings.place.filter(|_| pragma_tokens(text).is_none());
        // SAFETY: `stmt` is live.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let writes = unsafe { can_write(stmt) };
        if writes && !may_write {
            // The same text can come again from a call that may write.
            if let Some(place) = place {
                conn.retain(place, kept);
            }
            return Err((SQL_BRIDGE_WRITES, String::new()));
        }
        if place::is_trial() && (writes || !can_repeat(text)) {
            // Without a place the answer would be lost, and it costs more than it saves.
            let is_short = place.is_some()
                && bindings.lists.len() == 1
                && (budget.ends_at_once(text)
                    || budget.waits_for_nothing(text)
                        && *kept
                            .short
                            // SAFETY: `db` is live, and the caller holds its mutex.
                            // KANI: proof_batt_sys_sqlite_tlv_and_flags
                            .get_or_insert_with(|| unsafe { is_short(db, text) }));
            if !is_short {
                if let Some(place) = place {
                    conn.retain(place, kept);
                }
                return Err(begin_again());
            }
            place::stay();
        }
        // SAFETY: `stmt` is live.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let plans = || unsafe { sqlite3_stmt_status(stmt, SQLITE_STMTSTATUS_REPREPARE, 0) };
        let plan = plans();
        for (at, values) in bindings.lists.iter().enumerate() {
            if at > 0 {
                kept.stmt.reset();
            }
            // SAFETY: `db` and `stmt` are live, and the statement is not running.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            unsafe {
                bind_params(db, stmt, values)?;
                outcome.run(db, stmt, text, &mut budget)?;
            }
        }
        // SQLite makes a new program if the tables have changed, for example after
        // `DROP INDEX`. So this can run a long one here, but only once.
        if plans() != plan {
            kept.short = None;
        }
        if let Some(place) = place {
            conn.retain(place, kept);
        }
        outcome.encoded()
    }

    /// Prepares a statement of the driver itself.
    ///
    /// # Safety
    /// `db` is live, and the caller holds the mutex of its connection for as long
    /// as the statement exists.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn own_statement(db: *mut Sqlite3Db, sql: &[u8]) -> Option<OwnedStmt<System>> {
        let length = c_int::try_from(sql.len()).ok()?;
        let mut raw = core::ptr::null_mut();
        // SAFETY: `db` is live, the text has `length` bytes and `raw` is writable.
        // SQLite permits a null tail.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let rc = unsafe {
            sqlite3_prepare_v2(
                db,
                sql.as_ptr().cast(),
                length,
                &mut raw,
                core::ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK || raw.is_null() {
            return None;
        }
        // SAFETY: SQLite just made this statement, and nobody else has it.
        // KANI: proof_sqlite_open_statement
        Some(unsafe { OwnedStmt::new(raw) })
    }

    /// The first number that a statement of the driver itself returns.
    ///
    /// # Safety
    /// As for `own_statement`. The rows have a column.
    // KANI: proof_sqlite_wait_budget
    unsafe fn own_number(db: *mut Sqlite3Db, sql: &[u8]) -> Option<i64> {
        // SAFETY: As above. The statement is live until the end.
        // KANI: proof_sqlite_wait_budget
        unsafe {
            let owner = own_statement(db, sql)?;
            let stmt = owner.get()?;
            (sqlite3_step(stmt) == SQLITE_ROW).then(|| sqlite3_column_int64(stmt, 0))
        }
    }

    /// Whether the program of this statement shows that it is short.
    ///
    /// # Safety
    /// `db` is live, and the caller holds the mutex of its connection.
    // KANI: proof_batt_sys_sqlite_tlv_and_flags
    unsafe fn is_short(db: *mut Sqlite3Db, text: &[u8]) -> bool {
        // SAFETY: As above.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let Some(program) = (unsafe { program_of(db, text) }) else {
            return false;
        };
        let find = b"SELECT rootpage FROM main.sqlite_master WHERE name = 'sqlite_sequence'";
        // SAFETY: As above.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        sqlite_short::is_short(&program, unsafe { own_number(db, find) })
    }

    /// The instructions of a statement, which does not run.
    ///
    /// # Safety
    /// `db` is live, and the caller holds the mutex of its connection.
    // KANI: proof_sqlite_block_copies
    unsafe fn program_of(db: *mut Sqlite3Db, text: &[u8]) -> Option<Vec<Instruction>> {
        // SAFETY: As above.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        let owner = unsafe { own_statement(db, &[b"EXPLAIN ".as_slice(), text].concat()) }?;
        let stmt = owner.get()?;
        let columns = ["addr", "opcode", "p1", "p2", "p3", "p4"].map(str::to_owned);
        let mut program = Vec::new();
        loop {
            // SAFETY: The statement is live.
            // KANI: proof_sqlite_block_copies
            match unsafe { sqlite3_step(stmt) } {
                SQLITE_DONE => return Some(program),
                SQLITE_ROW => {}
                _ => return None,
            }
            // SAFETY: The step returned a row, and it starts with these columns.
            // KANI: proof_sqlite_block_copies
            let row = unsafe { read_row::<System>(stmt, &columns) }.ok()?;
            let mut row = row.into_iter().skip(1);
            let Some(SqlValue::Text(name)) = row.next() else {
                return None;
            };
            let mut number = || match row.next() {
                Some(SqlValue::Int(number)) => Some(number),
                _ => None,
            };
            let (p1, p2, p3) = (number()?, number()?, number()?);
            let p4 = match row.next() {
                Some(SqlValue::Text(p4)) => p4,
                _ => String::new(),
            };
            program.push(Instruction {
                name,
                p1,
                p2,
                p3,
                p4,
            });
        }
    }

    /// Runs every statement of the text.
    fn query_batch(
        db: *mut Sqlite3Db,
        busy_ms: &Cell<Option<c_int>>,
        sql: &str,
    ) -> Result<Vec<u8>, (u8, String)> {
        let text = sql.as_bytes();
        let mut outcome = Outcome::default();
        let mut offset: usize = 0;
        while let Some(rem) = text.get(offset..) {
            if rem.iter().all(|b| b.is_ascii_whitespace()) {
                break;
            }
            // SAFETY: `db` is live, and the caller holds its mutex until the end.
            // KANI: proof_sqlite_wait_budget
            let mut budget = unsafe { StatementBudget::install(db, busy_ms, rem, false) }?;
            // SAFETY: As above.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let (prepared, next) = unsafe { prepare(db, &budget, text, offset, None) }?;
            if let Some(prepared) = prepared {
                // SAFETY: Both are live. The statement ends after this block,
                // and before the next one is prepared.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                unsafe { outcome.run(db, prepared.stmt, rem, &mut budget)? };
            }
            if next <= offset {
                break;
            }
            offset = next;
        }
        outcome.encoded()
    }

    /// Starts one statement and reads its first rows. A lock that another
    /// connection holds shows only here, so the caller can simply try again.
    pub(super) fn rows_open(
        db_id: i64,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<Vec<u8>, (u8, String)> {
        let shared = CONNECTIONS.get(db_id).ok_or_else(|| unknown(db_id))?;
        let mut guard = lock(&shared)?;
        let SqliteConn { conn, busy_ms } = &mut *guard;
        conn.clear();
        let db = conn.db();
        let text = sql.as_bytes();
        if pragma_has_tail(text) {
            return Err(extra_statement());
        }
        // SAFETY: `db` is live, and `guard` holds its mutex until the end.
        // KANI: proof_sqlite_wait_budget
        let mut budget = unsafe { StatementBudget::install(db, busy_ms, text, true) }?;
        let mut offset = 0;
        let prepared = loop {
            // SAFETY: As above.
            // KANI: proof_batt_sys_sqlite_tlv_and_flags
            let (found, next) = unsafe { prepare(db, &budget, text, offset, Some(params.len())) }?;
            if found.is_some() || next <= offset || next >= text.len() {
                break found;
            }
            offset = next;
        };
        let Some(Prepared { owner, stmt, .. }) = prepared else {
            return encoded(encode_sql_columns(0, &[]), &[], &End::Done);
        };
        // SAFETY: `db` and `stmt` are live, and the statement is not running.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        unsafe { bind_params(db, stmt, params) }?;
        // SAFETY: `stmt` is live.
        // KANI: proof_batt_sys_sqlite_tlv_and_flags
        if unsafe { can_write(stmt) } {
            return Err((SQL_BRIDGE_WRITES, String::new()));
        }
        if !can_repeat(text) && place::is_trial() {
            return Err(begin_again());
        }
        budget.protect(text, false);
        let mut columns = None;
        // SAFETY: `stmt` is live, and `guard` holds the mutex of its connection.
        // KANI: proof_sqlite_block_copies
        let block = unsafe {
            read_block::<System>(
                stmt,
                &mut columns,
                || column_names(stmt),
                || budget.refresh(),
            )
        };
        let end = match block.end {
            End::Stopped(rc) if block.rows.is_empty() => return Err(budget.failure(rc)),
            End::Failed(failure) if block.rows.is_empty() && columns.is_none() => {
                return Err(failure);
            }
            end => budget.explain(end),
        };
        if matches!(&end, End::Failed((SQL_BRIDGE_MOVE, _))) {
            return Err(begin_again());
        }
        let columns = columns.unwrap_or_default();
        let number = if end == End::Full {
            conn.keep(OpenRows {
                stmt: owner,
                columns: columns.clone(),
            })
        } else {
            0
        };
        encoded(encode_sql_columns(number, &columns), &block.rows, &end)
    }

    /// Reads the next rows, or ends the statement without reading them.
    pub(super) fn rows_next(db_id: i64, number: i64, stop: bool) -> Result<Vec<u8>, (u8, String)> {
        let shared = CONNECTIONS.get(db_id).ok_or_else(|| unknown(db_id))?;
        let mut guard = lock(&shared)?;
        let SqliteConn { conn, busy_ms } = &mut *guard;
        let gone = || {
            (
                SQL_BRIDGE_INPUT,
                "this SQLite statement has ended".to_owned(),
            )
        };
        let Some(rows) = conn.take(number) else {
            // A cancelled reader of the same rows can have ended it.
            return if stop {
                encoded(Ok(vec![1]), &[], &End::Done)
            } else {
                Err(gone())
            };
        };
        let db = conn.db();
        if stop {
            let rc = rows.stmt.finish();
            if rc != SQLITE_OK {
                // SAFETY: `db` is live, and `guard` holds its mutex.
                // KANI: proof_batt_sys_sqlite_tlv_and_flags
                return Err(unsafe { last_error(db, rc) });
            }
            return encoded(Ok(vec![1]), &[], &End::Done);
        }
        let stmt = rows.stmt.get().ok_or_else(gone)?;
        // SAFETY: `db` is live, and `guard` holds its mutex until the end.
        // KANI: proof_sqlite_wait_budget
        let mut budget = unsafe { StatementBudget::install(db, busy_ms, b"", false) }?;
        let mut columns = Some(rows.columns);
        // SAFETY: `stmt` is live, and `guard` holds the mutex of its connection.
        // KANI: proof_sqlite_block_copies
        let block = unsafe {
            read_block::<System>(
                stmt,
                &mut columns,
                || column_names(stmt),
                || budget.refresh(),
            )
        };
        let end = budget.explain(block.end);
        if end == End::Full {
            conn.put_back(OpenRows {
                stmt: rows.stmt,
                columns: columns.unwrap_or_default(),
            });
        }
        encoded(Ok(vec![1]), &block.rows, &end)
    }

    /// Ends the statement of a cancelled reader, unless another one is open now.
    pub(super) fn rows_end(db_id: i64, number: i64) {
        if let Some(shared) = CONNECTIONS.get(db_id)
            && let Ok(mut conn) = shared.lock_unbounded()
        {
            drop(conn.conn.take(number));
        }
    }

    fn encoded(
        head: Result<Vec<u8>, &'static str>,
        rows: &[Vec<SqlValue>],
        end: &End,
    ) -> Result<Vec<u8>, (u8, String)> {
        let failure = match end {
            End::Failed(failure) => Some(failure),
            _ => None,
        };
        head.and_then(|head| encode_sql_block(head, rows, *end == End::Full, failure))
            .map_err(|m| (SQL_BRIDGE_FAILURE, m.to_owned()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        thread_local! {
            /// How many statements this thread has prepared.
            pub(super) static PREPARED: Cell<usize> = const { Cell::new(0) };
            pub(super) static STEPS: Cell<Option<c_int>> = const { Cell::new(None) };
            /// Whether to stop a statement as soon as SQLite asks.
            pub(super) static STOPS: Cell<bool> = const { Cell::new(false) };
        }

        /// Whether the statement ends on the worker, where a read may take a while.
        fn stays(db: i64, sql: &str, given: usize) -> Result<bool, (u8, String)> {
            let bindings = SqlBindings {
                place: Some(0),
                lists: vec![vec![SqlValue::Null; given]],
            };
            let answer = place::with_test_trial(std::time::Duration::from_secs(60), || {
                query_db(db, sql, Some(&bindings), true)
            });
            match answer {
                Err((SQL_BRIDGE_MOVE, _)) => Ok(false),
                Err(error) => Err(error),
                Ok(_) => Ok(true),
            }
        }

        /// The first number of a result with one column of small numbers.
        fn number(db: i64, sql: &str) -> Result<i64, (u8, String)> {
            let shared = CONNECTIONS.get(db).ok_or_else(|| unknown(db))?;
            let guard = lock(&shared)?;
            // SAFETY: The guard keeps the connection open and locked.
            // KANI: proof_sqlite_wait_budget
            unsafe { own_number(guard.conn.db(), sql.as_bytes()) }
                .ok_or_else(|| (0, format!("no number for {sql}")))
        }

        const SETUP: &str = "ATTACH ':memory:' AS other; CREATE TABLE other.t (n INT);
            CREATE TABLE t (n INT); INSERT INTO t VALUES (1), (2), (3), (4);
            CREATE TABLE w (n INT); CREATE INDEX by_n ON t (n);
            CREATE TRIGGER tr AFTER INSERT ON w BEGIN INSERT INTO t VALUES (new.n); END";

        #[test]
        fn a_stopped_write_is_never_stored() -> Result<(), (u8, String)> {
            let cases = [
                (
                    "INSERT INTO t VALUES (99)",
                    "SELECT count(*) FROM t WHERE n = 99",
                ),
                (
                    "INSERT INTO t VALUES (99), (98) RETURNING n",
                    "SELECT count(*) FROM t WHERE n = 99",
                ),
                ("UPDATE t SET n = 99", "SELECT count(*) FROM t WHERE n = 99"),
                ("DELETE FROM t", "SELECT count(*) = 0 FROM t"),
                (
                    "INSERT INTO w VALUES (99)",
                    "SELECT count(*) FROM t WHERE n = 99",
                ),
                (
                    "INSERT INTO other.t VALUES (99)",
                    "SELECT count(*) FROM other.t WHERE n = 99",
                ),
                (
                    "CREATE TABLE u AS SELECT n FROM t",
                    "SELECT count(*) FROM sqlite_master WHERE name = 'u'",
                ),
                (
                    "CREATE TEMP TABLE u (n INT)",
                    "SELECT count(*) FROM sqlite_temp_master WHERE name = 'u'",
                ),
                (
                    "CREATE INDEX i ON t (n)",
                    "SELECT count(*) FROM sqlite_master WHERE name = 'i'",
                ),
                (
                    "ALTER TABLE t ADD COLUMN c INT",
                    "SELECT count(*) FROM pragma_table_info('t') WHERE name = 'c'",
                ),
                (
                    "ANALYZE",
                    "SELECT count(*) FROM sqlite_master WHERE name = 'sqlite_stat1'",
                ),
                ("PRAGMA user_version = 7", "PRAGMA user_version"),
            ];
            let one = SqlBindings {
                place: Some(0),
                lists: vec![vec![]],
            };
            for (write, check) in cases {
                let mut seen = [0, 0];
                // As one statement, in a batch, and in an open transaction.
                for (steps, way) in (1..250).flat_map(|steps| [(steps, 0), (steps, 1), (steps, 2)])
                {
                    let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
                    query_db(db, SETUP, None, true)?;
                    if way == 2 {
                        query_db(db, "BEGIN", None, true)?;
                    }
                    STEPS.set(Some(steps));
                    STOPS.set(true);
                    let answer = query_db(db, write, (way != 1).then_some(&one), true);
                    STOPS.set(false);
                    STEPS.set(None);
                    if way == 2 {
                        // An error can come after the change. But only `COMMIT` stores it.
                        assert!(answer.is_ok() || matches!(answer, Err((9, _))), "{write}");
                        if in_transaction(db) == Some(true) {
                            query_db(db, "ROLLBACK", None, true)?;
                        }
                        assert_eq!(number(db, check)?, 0, "{write} after {steps} steps");
                    }
                    let is_stored = number(db, check)? > 0;
                    let at = format!("{write} in way {way} after {steps} steps: {answer:?}");
                    match &answer {
                        _ if way == 2 => {}
                        Ok(_) => assert!(is_stored, "{at}"),
                        Err((code, _)) => assert!(*code == 9 && !is_stored, "{at}"),
                    }
                    if way < 2 {
                        seen[usize::from(answer.is_ok())] += 1;
                    }
                    close_db(db)?;
                }
                assert!(seen[0] > 0 && seen[1] > 0, "{write}: {seen:?}");
            }
            Ok(())
        }

        /// SQLite makes all changes before the first row, and stores them if the
        /// statement ends early.
        #[test]
        fn a_deadline_between_two_returned_rows_undoes_the_write() -> Result<(), (u8, String)> {
            let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
            query_db(db, "CREATE TABLE t (n INT)", None, true)?;
            let write =
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
                INSERT INTO t SELECT i FROM n RETURNING n";
            extern "C" fn never_runs(_: *mut c_void) -> ! {
                std::process::abort()
            }
            let id = crate::sched::task::TaskId(9004);
            let task = crate::sched::Task::new_with_id(id, Box::new(|| {}), never_runs)
                .map_err(|e| (0, format!("{e:?}")))?;
            let start = std::time::Instant::now();
            query_db(db, write, None, true)?;
            let whole = start.elapsed();
            // The deadline moves through the whole statement.
            for part in 1..200 {
                query_db(db, "DELETE FROM t", None, true)?;
                let limit = std::time::Instant::now() + whole * part / 150;
                let answer = place::with_test_caller(task.clone(), Some(limit), || {
                    query_db(db, write, None, true)
                });
                let count = number(db, "SELECT count(*) FROM t")?;
                let want = if answer.is_ok() { 4000 } else { 0 };
                assert_eq!(count, want, "{:?}", answer.map(|_| ()));
            }
            close_db(db)
        }

        /// The driver finds out that it cannot return a row only after SQLite has made
        /// the changes.
        #[test]
        fn a_write_whose_rows_cannot_be_returned_is_undone() -> Result<(), (u8, String)> {
            let bad = "CAST(x'ff' AS TEXT)";
            let cases = [
                (format!("INSERT INTO t VALUES (99) RETURNING {bad}"), 252),
                (
                    format!("INSERT INTO t VALUES (99), (98) RETURNING iif(n = 98, {bad}, n)"),
                    252,
                ),
                (format!("UPDATE t SET n = 99 RETURNING {bad}"), 252),
                (format!("DELETE FROM t WHERE n = 1 RETURNING {bad}"), 252),
                (
                    format!("INSERT INTO other.t VALUES (99) RETURNING {bad}"),
                    252,
                ),
                (format!("INSERT INTO w VALUES (99) RETURNING {bad}"), 252),
                // Larger than SQLite allows. It finds that out itself.
                (
                    "INSERT INTO t VALUES (99) RETURNING zeroblob(2147483647)".to_owned(),
                    18,
                ),
            ];
            let one = SqlBindings {
                place: Some(0),
                lists: vec![vec![]],
            };
            let check = "SELECT (SELECT sum(n) FROM t) + (SELECT count(*) FROM w)
                + (SELECT count(*) FROM other.t)";
            for (write, want) in &cases {
                for bindings in [Some(&one), None] {
                    let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
                    query_db(db, SETUP, None, true)?;
                    let code = query_db(db, write, bindings, true).err().map(|e| e.0);
                    assert_eq!(code, Some(*want), "{write}");
                    assert_eq!(number(db, check)?, 10, "{write} is stored");
                    // In a transaction only its end decides.
                    query_db(db, "BEGIN; INSERT INTO t VALUES (5)", None, true)?;
                    let code = query_db(db, write, bindings, true).err().map(|e| e.0);
                    assert_eq!(code, Some(*want), "{write}");
                    assert_eq!(in_transaction(db), Some(true));
                    query_db(db, "DELETE FROM t WHERE n = 5; COMMIT", None, true)?;
                    query_db(db, "DELETE FROM t; INSERT INTO t VALUES (7)", None, true)?;
                    assert_eq!(number(db, "SELECT sum(n) FROM t")?, 7, "after {write}");
                    close_db(db)?;
                }
            }
            Ok(())
        }

        /// These can take long too, and the first question already stops them.
        #[test]
        fn maintenance_stops_at_once() -> Result<(), (u8, String)> {
            let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
            query_db(db, SETUP, None, true)?;
            for sql in [
                "VACUUM",
                "REINDEX",
                "ANALYZE",
                "CREATE INDEX i ON t (n)",
                "PRAGMA integrity_check",
            ] {
                STEPS.set(Some(1));
                STOPS.set(true);
                let answer = query_db(db, sql, None, true);
                STOPS.set(false);
                STEPS.set(None);
                assert_eq!(answer.map_err(|error| error.0), Err(9), "{sql}");
                query_db(db, sql, None, true)?;
            }
            close_db(db)
        }

        /// No row ever comes, and nothing is written.
        #[test]
        fn a_write_without_an_end_stops_at_the_deadline() -> Result<(), (u8, String)> {
            const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)";
            let never = format!("({ENDLESS} SELECT max(i) FROM n)");
            let writes = [
                format!("{ENDLESS} INSERT INTO t SELECT i FROM n WHERE i < 0"),
                format!("INSERT INTO t SELECT {never}"),
                format!("INSERT INTO t VALUES (99) RETURNING {never}"),
                format!("UPDATE t SET n = {never}"),
                format!("DELETE FROM t WHERE n = {never}"),
                "INSERT INTO w VALUES (99)".to_owned(),
                format!("INSERT INTO other.t SELECT {never}"),
                format!("CREATE TABLE u AS {ENDLESS} SELECT i FROM n WHERE i < 0"),
                format!("CREATE TEMP TABLE u AS {ENDLESS} SELECT i FROM n WHERE i < 0"),
            ];
            extern "C" fn never_runs(_: *mut c_void) -> ! {
                std::process::abort()
            }
            let id = crate::sched::task::TaskId(9003);
            let task = crate::sched::Task::new_with_id(id, Box::new(|| {}), never_runs)
                .map_err(|e| (0, format!("{e:?}")))?;
            for write in &writes {
                let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
                query_db(db, SETUP, None, true)?;
                let slow = format!(
                    "CREATE TRIGGER slow AFTER INSERT ON w BEGIN UPDATE t SET n = (SELECT max(i) FROM ({ENDLESS} SELECT i FROM n)); END"
                );
                query_db(db, &slow, None, true)?;
                for in_transaction in [false, true] {
                    if in_transaction {
                        query_db(db, "BEGIN", None, true)?;
                    }
                    let mut time = std::time::Duration::from_millis(20);
                    let code = loop {
                        let limit = std::time::Instant::now() + time;
                        let answer = place::with_test_caller(task.clone(), Some(limit), || {
                            query_db(db, write, None, true)
                        });
                        let code = answer.map_err(|error| error.0);
                        // On a busy machine the time can be over before the
                        // write begins. That is another answer.
                        if code != Err(SQL_BRIDGE_FAILURE) || time.as_secs() > 10 {
                            break code;
                        }
                        time *= 2;
                    };
                    assert_eq!(code, Err(9), "{write}");
                    let sum = "SELECT sum(n) + 100 * (SELECT count(*) FROM other.t) FROM t";
                    assert_eq!(number(db, sum)?, 10, "{write}");
                }
                close_db(db)?;
            }
            Ok(())
        }

        #[test]
        fn a_rollback_for_a_cancelled_task_needs_no_time_and_never_waits()
        -> Result<(), (u8, String)> {
            let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
            let run = |sql: &str| query_db(db, sql, None, true);
            run("CREATE TABLE birds (n INT)")?;
            let shared = CONNECTIONS.get(db).ok_or_else(|| unknown(db))?;
            let over = Some(std::time::Instant::now());
            extern "C" fn never_runs(_: *mut c_void) -> ! {
                std::process::abort()
            }
            let id = crate::sched::task::TaskId(9002);
            let task = crate::sched::Task::new_with_id(id, Box::new(|| {}), never_runs)
                .map_err(|e| (0, format!("{e:?}")))?;
            // The deadline of the task has passed, so it cannot run a statement itself.
            for rows in 0..2 {
                run("BEGIN; INSERT INTO birds VALUES (1)")?;
                if rows == 1 {
                    // A statement of the task is still open.
                    rows_open(
                        db,
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n",
                        &[],
                    )?;
                }
                assert_eq!(in_transaction(db), Some(true));
                place::with_test_caller(task.clone(), over, || {
                    assert!(query_db(db, "ROLLBACK", None, true).is_err());
                    // Somebody else has the connection.
                    let guard = shared.try_lock();
                    assert!(guard.is_some() && shared.try_lock().is_none());
                    roll_back(db);
                    drop(guard);
                    assert_eq!(in_transaction(db), Some(true));
                    roll_back(db);
                    assert_eq!(in_transaction(db), Some(false));
                    // Nothing is open now.
                    roll_back(db);
                    assert!(place::is_stopped());
                });
            }
            let count = query_db(db, "SELECT count(*) FROM birds", None, true)?;
            assert_eq!(count, query_db(db, "SELECT 0 AS \"count(*)\"", None, true)?);
            close_db(db)?;
            roll_back(db);
            Ok(())
        }

        #[test]
        fn only_a_write_that_is_certain_to_be_short_stays_on_the_worker() -> Result<(), (u8, String)>
        {
            let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
            let run = |sql: &str| query_db(db, sql, None, true);
            run("CREATE TABLE birds (id INTEGER PRIMARY KEY, name TEXT UNIQUE, n INT);
                CREATE INDEX by_n ON birds (n);
                CREATE TABLE keys (k TEXT PRIMARY KEY, v) WITHOUT ROWID;
                CREATE TABLE seen (n INT);
                CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, n INT);
                CREATE TABLE noted (n INT);
                CREATE TRIGGER note AFTER INSERT ON noted BEGIN INSERT INTO seen SELECT n FROM birds; END")?;
            // The end of a write outside of a transaction waits for the disk.
            let one = "UPDATE birds SET n = n + 1 WHERE id = ?1";
            assert!(!stays(db, one, 1)?);
            // The lock comes with the first change, and another connection can have it.
            run("BEGIN")?;
            assert!(!stays(db, one, 1)?);
            run("COMMIT")?;
            // Without changes the end of a transaction waits for nothing.
            for end in ["COMMIT", "ROLLBACK"] {
                assert!(stays(db, "BEGIN", 0)? && stays(db, end, 0)?);
            }
            assert!(stays(db, "BEGIN IMMEDIATE", 0)?);
            assert!(stays(db, "SAVEPOINT a", 0)? && !stays(db, "RELEASE a", 0)?);
            run("RELEASE a")?;
            for short in [
                one,
                "INSERT INTO birds (name, n) VALUES (?1, ?2)",
                "INSERT INTO birds (name, n) VALUES (?1, 1) ON CONFLICT (name) DO UPDATE SET n = excluded.n",
                "INSERT INTO birds (id, name) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                "INSERT OR REPLACE INTO keys VALUES ('a', ?1)",
                "UPDATE birds SET n = ?1 WHERE name = ?2",
                "DELETE FROM birds WHERE id = ?1",
                "DELETE FROM birds WHERE name = ?1",
                "INSERT INTO seen VALUES (?1)",
                "UPDATE birds SET n = max(n, ?1) WHERE id = 1 RETURNING n, name",
                "INSERT INTO birds (name, n) VALUES (lower(?1), unixepoch()) RETURNING id",
                "INSERT INTO counted (n) VALUES (?1)",
                "INSERT INTO counted (n) VALUES (?1) RETURNING id",
            ] {
                assert!(stays(db, short, short.matches('?').count())?, "{short}");
            }
            for long in [
                "UPDATE birds SET n = 1 WHERE n = ?1",
                "UPDATE birds SET n = n + 1",
                "UPDATE birds SET n = 1 WHERE n = ?1 RETURNING id",
                "INSERT INTO birds (n) SELECT n FROM birds RETURNING id",
                "INSERT INTO counted (n) SELECT n FROM birds",
                "INSERT INTO seen VALUES (?1 LIKE '%a%b%')",
                "UPDATE birds SET n = (SELECT count(*) FROM seen) WHERE id = ?1",
                "INSERT INTO birds (n) SELECT n FROM birds",
                "INSERT INTO noted VALUES (?1)",
                "INSERT INTO seen VALUES (length(randomblob(?1)))",
                "DELETE FROM seen",
                "DELETE FROM birds WHERE id IN (1, 2)",
                "CREATE TABLE more (n INT)",
            ] {
                assert!(!stays(db, long, long.matches('?').count())?, "{long}");
            }
            // The program changes with the tables. It is read again after the next run.
            let by_name = "DELETE FROM birds WHERE n = ?1";
            run("DELETE FROM birds; DROP INDEX by_n; CREATE UNIQUE INDEX by_n ON birds (n)")?;
            assert!(stays(db, by_name, 1)?);
            run("DROP INDEX by_n")?;
            let _ = stays(db, by_name, 1)?;
            assert!(!stays(db, by_name, 1)?);
            // The changes go to the disk now.
            assert!(!stays(db, "COMMIT", 0)?);
            close_db(db)
        }

        /// SQLite can ask whether to stop after a COMMIT has stored everything, and
        /// a slow disk makes the answer yes. The count of its steps decides when.
        #[test]
        fn a_commit_that_has_ended_does_not_begin_again() -> Result<(), (u8, String)> {
            let db = open_db(":memory:", SQLITE_OPEN_READWRITE | SQLITE_OPEN_MEMORY)?;
            query_db(db, "CREATE TABLE birds (n INT)", None, true)?;
            let kept = SqlBindings {
                place: Some(0),
                lists: vec![vec![]],
            };
            for (begin, end) in [
                ("BEGIN", "COMMIT"),
                ("BEGIN", "END"),
                ("SAVEPOINT a", "RELEASE a"),
                ("BEGIN", "ROLLBACK"),
            ] {
                for steps in 1..12 {
                    STEPS.set(Some(steps));
                    for round in 0..12 {
                        query_db(db, begin, None, true)?;
                        query_db(db, "INSERT INTO birds VALUES (1)", None, true)?;
                        // Its time on the worker is over from the start.
                        let answer = place::with_test_trial(std::time::Duration::ZERO, || {
                            query_db(db, end, Some(&kept), true)
                        });
                        if matches!(answer, Err((SQL_BRIDGE_MOVE, _))) {
                            let is_open = in_transaction(db);
                            assert_eq!(is_open, Some(true), "{end}, {steps} steps, round {round}");
                            query_db(db, end, Some(&kept), true)?;
                        } else {
                            answer?;
                        }
                        assert_eq!(in_transaction(db), Some(false), "{end}");
                    }
                }
            }
            STEPS.set(None);
            close_db(db)
        }

        #[test]
        fn a_statement_with_a_place_is_prepared_once() -> Result<(), (u8, String)> {
            let id = open_db(":memory:", map_sqlite_open_flags(2).unwrap_or(0))?;
            query_db(id, "CREATE TABLE birds (n INT)", None, true)?;
            let run = |text: &str, place, lists: &[i64]| {
                let before = PREPARED.get();
                let lists = lists.iter().map(|&n| vec![SqlValue::Int(n)]).collect();
                query_db(id, text, Some(&SqlBindings { place, lists }), true)
                    .map(|_| PREPARED.get() - before)
            };
            let insert = "INSERT INTO birds VALUES (?1)";
            assert_eq!(run(insert, Some(0), &[1, 2, 3])?, 1);
            assert_eq!(run(insert, Some(0), &[4])?, 0);
            // Another text at the same place, and a statement without one.
            assert_eq!(run("DELETE FROM birds WHERE n = ?1", Some(0), &[4])?, 1);
            assert_eq!(run(insert, Some(0), &[5])?, 1);
            assert_eq!(run(insert, None, &[6])?, 1);
            assert_eq!(run(insert, Some(0), &[7])?, 0);
            // An error ends the statement.
            assert!(run("INSERT INTO birds VALUES (abs(?1))", Some(1), &[i64::MIN]).is_err());
            assert_eq!(run("INSERT INTO birds VALUES (abs(?1))", Some(1), &[8])?, 1);
            close_db(id)
        }

        #[test]
        fn a_refused_write_changes_nothing_and_stays_prepared() -> Result<(), (u8, String)> {
            let id = open_db(":memory:", map_sqlite_open_flags(2).unwrap_or(0))?;
            query_db(id, "CREATE TABLE birds (n INT)", None, true)?;
            let one = SqlBindings {
                place: Some(0),
                lists: vec![vec![SqlValue::Int(1)]],
            };
            let insert = "INSERT INTO birds VALUES (?1) RETURNING n";
            let before = PREPARED.get();
            for _ in 0..2 {
                let refused = query_db(id, insert, Some(&one), false).err();
                assert_eq!(refused, Some((SQL_BRIDGE_WRITES, String::new())));
            }
            let refused = rows_open(id, insert, &[SqlValue::Int(1)]).err();
            assert_eq!(refused, Some((SQL_BRIDGE_WRITES, String::new())));
            // One for `rows_open`, and one for all the others.
            query_db(id, insert, Some(&one), true)?;
            assert_eq!(PREPARED.get() - before, 2);
            let none = SqlBindings {
                place: Some(1),
                lists: vec![vec![]],
            };
            let count = query_db(id, "SELECT count(*) AS n FROM birds", Some(&none), false)?;
            assert_eq!(count.last(), Some(&1), "only the allowed one was stored");
            close_db(id)
        }

        #[test]
        fn contended_lock_relocates_worker_trial_and_honors_cancellation_without_deadline() {
            use crate::sched::task::{Task, TaskId};
            use std::time::{Duration, Instant};

            let id = open_db(":memory:", map_sqlite_open_flags(2).unwrap_or(0)).unwrap();
            let shared = CONNECTIONS.get(id).unwrap();

            // Hold the connection on this thread while testing trial relocation
            // and cancellation on a waiter thread WITHOUT any scope deadline.
            let held = lock(&shared).unwrap();

            // 1. Worker trial budget expires -> `Err((SQL_BRIDGE_MOVE, _))` within ~1ms
            // instead of blocking the Finch worker OS thread.
            let shared_for_trial = Arc::clone(&shared);
            let start = Instant::now();
            let trial_err = std::thread::spawn(move || {
                place::with_test_trial(Duration::from_millis(1), || lock(&shared_for_trial).err())
            })
            .join()
            .unwrap();
            assert_eq!(trial_err.map(|(c, _)| c), Some(SQL_BRIDGE_MOVE));
            assert!(start.elapsed() < Duration::from_secs(2));

            // 2. Cancelled task without a deadline aborts the connection wait promptly.
            extern "C" fn noop_trampoline(_: *mut c_void) -> ! {
                std::process::abort()
            }
            let task = Task::new_with_id(TaskId(9001), Box::new(|| {}), noop_trampoline).unwrap();
            let task_for_cancel = Arc::clone(&task);
            let shared_for_cancel = Arc::clone(&shared);
            let waiter = std::thread::spawn(move || {
                place::with_test_caller(task_for_cancel, None, || lock(&shared_for_cancel).err())
            });
            std::thread::sleep(Duration::from_millis(5));
            let _ = task.park.request_cancel(0);
            let cancel_err = waiter.join().unwrap();
            assert_eq!(
                cancel_err.map(|(c, _)| c),
                Some(sqlite_rc_to_u8(SQLITE_INTERRUPT))
            );

            // 3. Releasing `held` wakes a queued `lock` waiter immediately via Condvar.
            let shared_for_wake = Arc::clone(&shared);
            let woke = std::thread::spawn(move || lock(&shared_for_wake).is_ok());
            std::thread::sleep(Duration::from_millis(5));
            drop(held);
            assert!(woke.join().unwrap());

            // 4. On a 1-worker runtime with an active sibling task pinned to that worker,
            // a contended `place::run(true, ...)` read without a deadline relocates to the
            // blocking pool after its 1ms trial instead of starving the worker.
            let cfg = crate::sched::RuntimeConfig {
                worker_permits: 1,
                max_spare_workers: 0,
                ..Default::default()
            };
            let rt = crate::sched::Runtime::with_config(cfg).unwrap();
            let held_again = lock(&shared).unwrap();
            let (sibling_ready_tx, sibling_ready_rx) = std::sync::mpsc::channel();
            let (reader_go_tx, reader_go_rx) = std::sync::mpsc::channel();
            let (sibling_done_tx, sibling_done_rx) = std::sync::mpsc::channel();
            let (query_done_tx, query_done_rx) = std::sync::mpsc::channel();
            let sibling = rt
                .spawn(move || {
                    // Start on the sole worker so `worker.load.live() > 1`, then yield to reader.
                    let _ = sibling_ready_tx.send(());
                    while reader_go_rx.try_recv().is_err() {
                        crate::sched::yield_current_task();
                    }
                    let _ = sibling_done_tx.send(());
                })
                .unwrap();
            sibling_ready_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            let reader = rt
                .spawn(move || {
                    let _ = reader_go_tx.send(());
                    let res = place::run(true, move || {
                        let bindings = SqlBindings {
                            place: None,
                            lists: vec![Vec::new()],
                        };
                        query_db(id, "SELECT 1", Some(&bindings), false)
                    });
                    let _ = query_done_tx.send(res.is_ok());
                })
                .unwrap();
            // Sibling task pinned to the same 1-worker runtime must resume and complete
            // while `held_again` is STILL locked!
            sibling_done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("contended sqlite lock must not starve the 1-worker scheduler");
            drop(held_again);
            assert_eq!(query_done_rx.recv_timeout(Duration::from_secs(2)), Ok(true));
            let _ = reader.join_blocking();
            let _ = sibling.join_blocking();
            rt.shutdown();

            close_db(id).unwrap();
        }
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

    pub(super) fn roll_back(_db_id: i64) {}

    pub(super) fn in_transaction(_db_id: i64) -> Option<bool> {
        None
    }

    pub(super) fn rows_open(
        db_id: i64,
        _sql: &str,
        _params: &[SqlValue],
    ) -> Result<Vec<u8>, (u8, String)> {
        query_db(db_id, "", None, false)
    }

    pub(super) fn rows_next(
        db_id: i64,
        _number: i64,
        _stop: bool,
    ) -> Result<Vec<u8>, (u8, String)> {
        query_db(db_id, "", None, false)
    }

    pub(super) fn rows_end(_db_id: i64, _number: i64) {}

    pub(super) fn query_db(
        db_id: i64,
        _sql: &str,
        _bindings: Option<&SqlBindings>,
        _may_write: bool,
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
    #[builtin("sqlite", Blocking)]
    fn rt_sqlite_open(path: raw_text, flags: i64) -> NewBytes => sqlite_open;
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
#[builtin("sqlite", Release)]
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_sqlite_tlv_and_flags
pub unsafe extern "C" fn rt_sqlite_close(db_id: i64) -> NewBytes {
    let result = crate::sched::native::foreign(|| os_impl::close_db(db_id));
    match result {
        Ok(()) => alloc_ok_wire(&[]),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}

buffer_export! {
    /// Release an owned connection after leaving the cleanup mask. SQLite
    /// may need to finish an outstanding transaction while closing.
    #[builtin("sqlite", Cleanup)]
    fn rt_sqlite_dispose(db_id: i64) -> i64 => dispose_db;
}

fn dispose_db(db_id: i64) -> i64 {
    super::dispose::defer(move || {
        let _ = os_impl::close_db(db_id);
    });
    0
}

buffer_export! {
    /// Rolls back the transaction of a cancelled task after leaving the cleanup
    /// mask. It does nothing if none is open, or if a statement of another task
    /// still runs. That task then calls this again. The caller makes sure that no
    /// other task has begun a transaction of its own.
    #[builtin("sqlite", Cleanup)]
    fn rt_sqlite_rollback(db_id: i64) -> i64 => roll_back;
}

fn roll_back(db_id: i64) -> i64 {
    super::dispose::defer(move || os_impl::roll_back(db_id));
    0
}

buffer_export! {
    /// An empty wire selects `execBatch`. Otherwise it is one statement. Its
    /// wire has a place for the prepared statement and one or more lists of
    /// values, as in `parse_sql_bindings`. If the statement writes and that is
    /// not allowed, it does not run.
    #[builtin("sqlite", Blocking)]
    fn rt_sqlite_query(
        db_id: i64,
        sql: raw_text,
        params_wire: raw_bytes,
        may_write: flag,
    ) -> NewBytes => sqlite_query;
}

fn sqlite_query(
    db_id: i64,
    sql: Input<'_>,
    params_wire: Input<'_>,
    may_write: u8,
) -> *mut ObjHeader {
    wire_of(|| {
        let (sql, bindings) = statement(sql, params_wire)?;
        // A batch can write, so it never begins twice.
        sqlite_place::run(bindings.is_some(), move || {
            os_impl::query_db(db_id, &sql, bindings.as_ref(), may_write != 0)
        })
    })
}

/// The checked text and the bindings, or None for a batch.
type Statement = (String, Option<SqlBindings>);

fn statement(sql: Input<'_>, params_wire: Input<'_>) -> Result<Statement, (u8, String)> {
    let input = |message: &str| (SQL_BRIDGE_INPUT, message.to_owned());
    let sql = sql.owned_text().map_err(input)?;
    if sql.as_bytes().contains(&0) {
        return Err((
            SQL_BRIDGE_STATEMENT,
            "the statement contains a NUL byte".to_owned(),
        ));
    }
    let bindings = match params_wire.bytes() {
        [] => None,
        bytes => Some(parse_sql_bindings(bytes).map_err(input)?),
    };
    Ok((sql, bindings))
}

fn wire_of(answer: impl FnOnce() -> Result<Vec<u8>, (u8, String)>) -> *mut ObjHeader {
    if crate::scope::deadline::expired() {
        return alloc_err_wire(SQL_BRIDGE_FAILURE, "SQLite request deadline expired");
    }
    match answer() {
        Ok(wire) => alloc_u8_array_handle(&wire),
        Err((code, message)) => alloc_err_wire(code, &message),
    }
}

buffer_export! {
    /// Starts one statement that only reads and returns its columns and first
    /// rows. If more rows follow, it stays open. Its number is then not zero.
    #[builtin("sqlite", Blocking)]
    fn rt_sqlite_rows_open(
        db_id: i64,
        sql: raw_text,
        params_wire: raw_bytes,
    ) -> NewBytes => sqlite_rows_open;
}

fn sqlite_rows_open(db_id: i64, sql: Input<'_>, params_wire: Input<'_>) -> *mut ObjHeader {
    wire_of(|| {
        let (sql, bindings) = statement(sql, params_wire)?;
        let params = bindings.and_then(|b| b.lists.into_iter().next());
        let params = params.unwrap_or_default();
        sqlite_place::run(true, move || os_impl::rows_open(db_id, &sql, &params))
    })
}

buffer_export! {
    /// Returns the next rows of an open statement. With `stop` it ends the
    /// statement instead and reports whether that failed.
    #[builtin("sqlite", Blocking)]
    fn rt_sqlite_rows_next(db_id: i64, number: i64, stop: flag) -> NewBytes => sqlite_rows_next;
}

fn sqlite_rows_next(db_id: i64, number: i64, stop: u8) -> *mut ObjHeader {
    wire_of(|| sqlite_place::run(false, move || os_impl::rows_next(db_id, number, stop != 0)))
}

buffer_export! {
    /// Ends an open statement after leaving the cleanup mask. It does nothing
    /// if that statement has ended already.
    #[builtin("sqlite", Cleanup)]
    fn rt_sqlite_rows_end(db_id: i64, number: i64) -> i64 => sqlite_rows_end;
}

fn sqlite_rows_end(db_id: i64, number: i64) -> i64 {
    super::dispose::defer(move || os_impl::rows_end(db_id, number));
    0
}

buffer_export! {
    /// Whether a transaction is open: 1, 0, or -1 for an unknown handle.
    #[builtin("sqlite", Blocking)]
    fn rt_sqlite_in_transaction(db_id: i64) -> i64 => sqlite_in_transaction;
}

fn sqlite_in_transaction(db_id: i64) -> i64 {
    crate::sched::native::foreign(|| os_impl::in_transaction(db_id)).map_or(-1, i64::from)
}
