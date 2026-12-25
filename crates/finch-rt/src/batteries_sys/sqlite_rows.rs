//! A statement that stays open between two calls, and the copy of its rows.
//!
//! SQLite itself is behind [`Api`], so that Kani and Miri run this code with a
//! small stand-in.

use core::ffi::{c_int, c_void};

use super::sqlite_rt::{SQL_BRIDGE_TEXT, sqlite_blob_from_raw, sqlite_text_from_raw};
use super::wire_sys::SqlValue;

pub(crate) const SQLITE_OK: c_int = 0;
pub(crate) const SQLITE_ROW: c_int = 100;
pub(crate) const SQLITE_DONE: c_int = 101;
pub(crate) const SQLITE_INTEGER: c_int = 1;
pub(crate) const SQLITE_FLOAT: c_int = 2;
pub(crate) const SQLITE_TEXT: c_int = 3;
pub(crate) const SQLITE_BLOB: c_int = 4;

/// A block ends with the row that reaches one of these.
pub(crate) const BLOCK_ROWS: usize = 256;
pub(crate) const BLOCK_BYTES: usize = 65_536;

/// A result code for the wire and its text.
pub(crate) type Failure = (u8, String);

/// The calls into SQLite that this module needs.
///
/// # Safety
/// `Stmt` and `Db` are plain handles. The caller of each function promises
/// that the handle is live and that no other thread uses its connection. A
/// column pointer is valid until the next call of `step` or `finalize`.
// KANI: proof_sqlite_open_statement
pub(crate) unsafe trait Api {
    type Db: Copy;
    type Stmt: Copy;
    /// # Safety
    /// See the trait. The handle is dead afterwards.
    // KANI: proof_sqlite_open_statement
    unsafe fn finalize(stmt: Self::Stmt) -> c_int;
    /// # Safety
    /// See the trait. The handle is dead afterwards.
    // KANI: proof_sqlite_open_statement
    unsafe fn close(db: Self::Db);
    /// Ends the current run and drops its values, so that it can run again.
    /// # Safety
    /// See the trait.
    // KANI: proof_sqlite_kept_statement
    unsafe fn reset(stmt: Self::Stmt);
    /// # Safety
    /// See the trait.
    // KANI: proof_sqlite_block_copies
    unsafe fn step(stmt: Self::Stmt) -> c_int;
    /// # Safety
    /// See the trait. The statement is on a row that has this column, also below.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_type(stmt: Self::Stmt, col: c_int) -> c_int;
    /// # Safety
    /// See `column_type`.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_int64(stmt: Self::Stmt, col: c_int) -> i64;
    /// # Safety
    /// See `column_type`.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_double(stmt: Self::Stmt, col: c_int) -> f64;
    /// # Safety
    /// See `column_type`.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_text(stmt: Self::Stmt, col: c_int) -> *const u8;
    /// # Safety
    /// See `column_type`.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_blob(stmt: Self::Stmt, col: c_int) -> *const c_void;
    /// # Safety
    /// See `column_type`. Call it after `column_text` or `column_blob`.
    // KANI: proof_sqlite_block_copies
    unsafe fn column_bytes(stmt: Self::Stmt, col: c_int) -> c_int;
}

/// A prepared statement that is finalized exactly once.
pub(crate) struct OwnedStmt<A: Api>(Option<A::Stmt>);

impl<A: Api> OwnedStmt<A> {
    /// # Safety
    /// `stmt` is live, nobody else finalizes it, and its connection is only
    /// used by the thread that holds this value.
    // KANI: proof_sqlite_open_statement
    pub(crate) unsafe fn new(stmt: A::Stmt) -> Self {
        Self(Some(stmt))
    }

    /// The live handle. It is None only while the value is dropped.
    pub(crate) fn get(&self) -> Option<A::Stmt> {
        self.0
    }

    /// Ends the current run. It then has no lock and no values any more.
    pub(crate) fn reset(&self) {
        if let Some(stmt) = self.0 {
            // SAFETY: `new` got a live handle, and only `finalize` takes it.
            // KANI: proof_sqlite_kept_statement
            unsafe { A::reset(stmt) }
        }
    }

    /// Finalizes and returns the result, which can be an error of the commit.
    pub(crate) fn finish(mut self) -> c_int {
        self.finalize()
    }

    fn finalize(&mut self) -> c_int {
        match self.0.take() {
            // SAFETY: `new` got a live handle, and `take` leaves none behind.
            // KANI: proof_sqlite_open_statement
            Some(stmt) => unsafe { A::finalize(stmt) },
            None => SQLITE_OK,
        }
    }
}

impl<A: Api> Drop for OwnedStmt<A> {
    fn drop(&mut self) {
        self.finalize();
    }
}

/// A statement between two blocks of its rows.
pub(crate) struct OpenRows<A: Api> {
    pub(crate) stmt: OwnedStmt<A>,
    pub(crate) columns: Vec<String>,
    pub(crate) writes: bool,
}

/// The most prepared statements of one connection.
pub(crate) const KEPT: usize = 32;

/// A prepared statement for the next execution of the same text.
pub(crate) struct Kept<A: Api> {
    pub(crate) text: String,
    pub(crate) stmt: OwnedStmt<A>,
    /// How many values it takes.
    pub(crate) wanted: usize,
    /// Whether it is certain to be short. None until somebody asks.
    pub(crate) short: Option<bool>,
}

/// A connection with room for one open statement, and for prepared ones that
/// are not running.
pub(crate) struct Connection<A: Api> {
    rows: Option<OpenRows<A>>,
    // At the places that `sql.StatementCache` gives them.
    kept: Vec<Option<Kept<A>>>,
    // Of the statement that was opened last. Numbers are never used again, so
    // a late call cannot reach the statement of somebody else.
    number: i64,
    db: A::Db,
}

impl<A: Api> Connection<A> {
    /// # Safety
    /// `db` is live, and only this value closes it.
    // KANI: proof_sqlite_open_statement
    pub(crate) unsafe fn new(db: A::Db) -> Self {
        Self {
            rows: None,
            kept: Vec::new(),
            number: 0,
            db,
        }
    }

    pub(crate) fn db(&self) -> A::Db {
        self.db
    }

    /// Takes out the prepared statement at `place`, if it is for this text.
    pub(crate) fn reuse(&mut self, place: usize, text: &str) -> Option<Kept<A>> {
        self.kept
            .get_mut(place)
            .and_then(|slot| slot.take_if(|kept| kept.text == text))
    }

    /// Resets a prepared statement and keeps it at `place`, instead of the one
    /// that was there.
    pub(crate) fn retain(&mut self, place: usize, kept: Kept<A>) {
        if place >= KEPT {
            return;
        }
        kept.stmt.reset();
        if self.kept.len() <= place {
            self.kept.resize_with(place + 1, || None);
        }
        if let Some(slot) = self.kept.get_mut(place) {
            *slot = Some(kept);
        }
    }

    /// Keeps a statement for the next block and returns its number.
    pub(crate) fn keep(&mut self, rows: OpenRows<A>) -> i64 {
        self.rows = Some(rows);
        self.number = self.number.wrapping_add(1);
        self.number
    }

    /// Takes out the statement with this number.
    pub(crate) fn take(&mut self, number: i64) -> Option<OpenRows<A>> {
        if number == self.number {
            self.rows.take()
        } else {
            None
        }
    }

    /// Puts a statement back after a block.
    pub(crate) fn put_back(&mut self, rows: OpenRows<A>) {
        self.rows = Some(rows);
    }

    /// Finalizes a statement that a cancelled reader left.
    pub(crate) fn clear(&mut self) {
        self.rows = None;
    }
}

impl<A: Api> Drop for Connection<A> {
    fn drop(&mut self) {
        self.clear();
        self.kept.clear();
        // SAFETY: `new` got a live handle, and no statement of it is left.
        // KANI: proof_sqlite_open_statement
        unsafe { A::close(self.db) };
    }
}

/// Copies the value of one column.
///
/// # Safety
/// `stmt` is on a row that has the column `col`, and no other thread uses its
/// connection.
// KANI: proof_sqlite_block_copies
pub(crate) unsafe fn read_cell<A: Api>(
    stmt: A::Stmt,
    col: c_int,
    name: &str,
) -> Result<SqlValue, Failure> {
    // SAFETY: The caller promises a row with this column. SQLite wants the
    // pointer before the size, and both are used before any other call.
    // KANI: proof_sqlite_block_copies
    unsafe {
        Ok(match A::column_type(stmt, col) {
            SQLITE_INTEGER => SqlValue::Int(A::column_int64(stmt, col)),
            SQLITE_FLOAT => SqlValue::Float(A::column_double(stmt, col)),
            SQLITE_TEXT => {
                let start = A::column_text(stmt, col);
                let size = A::column_bytes(stmt, col);
                sqlite_text_from_raw(start, size).ok_or_else(|| {
                    (
                        SQL_BRIDGE_TEXT,
                        format!("column '{name}' holds text that is not UTF-8"),
                    )
                })?
            }
            SQLITE_BLOB => {
                let start = A::column_blob(stmt, col);
                let size = A::column_bytes(stmt, col);
                sqlite_blob_from_raw(start, size)
            }
            _ => SqlValue::Null,
        })
    }
}

/// Copies the values of a row.
///
/// # Safety
/// `stmt` is on a row with these columns, and no other thread uses its connection.
// KANI: proof_sqlite_block_copies
pub(crate) unsafe fn read_row<A: Api>(
    stmt: A::Stmt,
    columns: &[String],
) -> Result<Vec<SqlValue>, Failure> {
    let mut row = Vec::with_capacity(columns.len());
    for (col, name) in columns.iter().enumerate() {
        let col = c_int::try_from(col).unwrap_or(0);
        // SAFETY: The caller promises a row with all of `columns`.
        // KANI: proof_sqlite_block_copies
        row.push(unsafe { read_cell::<A>(stmt, col, name) }?);
    }
    Ok(row)
}

/// Why a block ended.
#[derive(Debug, PartialEq)]
pub(crate) enum End {
    /// It is full.
    Full,
    /// The statement has no more rows.
    Done,
    /// SQLite stopped with this result.
    Stopped(c_int),
    /// The next row cannot be read, or its time ran out.
    Failed(Failure),
}

pub(crate) struct Block {
    pub(crate) rows: Vec<Vec<SqlValue>>,
    pub(crate) end: End,
}

/// Steps through the next rows and copies them. `before_step` can refuse to go
/// on. `columns` gives the names after the first step, when they are final.
///
/// # Safety
/// `stmt` is live, and no other thread uses its connection.
// KANI: proof_sqlite_block_copies
pub(crate) unsafe fn read_block<A: Api>(
    stmt: A::Stmt,
    columns: &mut Option<Vec<String>>,
    names: impl Fn() -> Vec<String>,
    mut before_step: impl FnMut() -> Result<(), Failure>,
) -> Block {
    let mut rows = Vec::new();
    let mut bytes = 0_usize;
    let end = loop {
        if rows.len() >= BLOCK_ROWS || bytes >= BLOCK_BYTES {
            break End::Full;
        }
        if let Err(failure) = before_step() {
            break End::Failed(failure);
        }
        // SAFETY: The caller promises a live statement.
        // KANI: proof_sqlite_block_copies
        let rc = unsafe { A::step(stmt) };
        if rc != SQLITE_ROW && rc != SQLITE_DONE {
            break End::Stopped(rc);
        }
        let columns = columns.get_or_insert_with(&names);
        if rc == SQLITE_DONE {
            break End::Done;
        }
        // SAFETY: The step returned a row, and these are its columns.
        // KANI: proof_sqlite_block_copies
        match unsafe { read_row::<A>(stmt, columns) } {
            Ok(row) => {
                bytes = bytes.saturating_add(row.iter().map(size).sum());
                rows.push(row);
            }
            Err(failure) => break End::Failed(failure),
        }
    };
    Block { rows, end }
}

fn size(value: &SqlValue) -> usize {
    match value {
        SqlValue::Null => 1,
        SqlValue::Int(_) | SqlValue::Float(_) => 9,
        SqlValue::Text(text) => text.len().saturating_add(5),
        SqlValue::Blob(blob) => blob.len().saturating_add(5),
    }
}
