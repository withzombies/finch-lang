//! The statement that stays open between two blocks of rows, against a small
//! stand-in for SQLite.

use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_int, c_void};

use crate::batteries_sys::sqlite_rows::{
    Api, Connection, End, Kept, OpenRows, OwnedStmt, SQLITE_BLOB, SQLITE_DONE, SQLITE_INTEGER,
    SQLITE_OK, SQLITE_ROW, SQLITE_TEXT, read_block,
};
use crate::batteries_sys::wire_sys::SqlValue;

/// SQLite reports this if it cannot go on.
const SQLITE_IOERR: c_int = 10;

#[derive(Default)]
struct Db {
    open: Cell<u8>,
    finalized: Cell<u8>,
    closed: Cell<u8>,
}

/// A statement with one column. Every step writes over the buffer of the row
/// before it, as SQLite may.
struct Stmt<'a> {
    db: &'a Db,
    ends: Cell<u8>,
    resets: Cell<u8>,
    kind: c_int,
    results: [c_int; 3],
    steps: Cell<usize>,
    row: UnsafeCell<[u8; 2]>,
}

impl<'a> Stmt<'a> {
    fn new(db: &'a Db, kind: c_int, results: [c_int; 3]) -> Self {
        db.open.set(db.open.get() + 1);
        Self {
            db,
            ends: Cell::new(0),
            resets: Cell::new(0),
            kind,
            results,
            steps: Cell::new(0),
            row: UnsafeCell::new([0; 2]),
        }
    }

    fn start(&self) -> *const u8 {
        self.row.get().cast()
    }

    fn overwrite(&self, digit: u8) {
        // SAFETY: Nobody else reads or writes the buffer during this call.
        unsafe { self.row.get().write([digit, b'x']) }
    }
}

struct Model<'a>(core::marker::PhantomData<&'a Db>);

// SAFETY: Each handle is a reference that outlives the calls. A column pointer
// lives until the next step.
unsafe impl<'a> Api for Model<'a> {
    type Db = &'a Db;
    type Stmt = &'a Stmt<'a>;

    unsafe fn finalize(stmt: Self::Stmt) -> c_int {
        assert_eq!(
            stmt.db.closed.get(),
            0,
            "a statement ends before its database"
        );
        stmt.ends.set(stmt.ends.get() + 1);
        assert_eq!(stmt.ends.get(), 1, "a statement ends once");
        stmt.db.finalized.set(stmt.db.finalized.get() + 1);
        SQLITE_OK
    }
    unsafe fn close(db: Self::Db) {
        db.closed.set(db.closed.get() + 1);
    }
    unsafe fn reset(stmt: Self::Stmt) {
        assert_eq!(stmt.ends.get(), 0, "only a live statement is reset");
        stmt.resets.set(stmt.resets.get() + 1);
    }
    unsafe fn step(stmt: Self::Stmt) -> c_int {
        let at = stmt.steps.get();
        stmt.steps.set(at + 1);
        let result = stmt.results[at];
        stmt.overwrite(b'0' + at as u8);
        result
    }
    unsafe fn column_type(stmt: Self::Stmt, _: c_int) -> c_int {
        stmt.kind
    }
    unsafe fn column_int64(stmt: Self::Stmt, _: c_int) -> i64 {
        stmt.steps.get() as i64
    }
    unsafe fn column_double(_: Self::Stmt, _: c_int) -> f64 {
        0.0
    }
    unsafe fn column_text(stmt: Self::Stmt, _: c_int) -> *const u8 {
        stmt.start()
    }
    unsafe fn column_blob(stmt: Self::Stmt, _: c_int) -> *const c_void {
        stmt.start().cast()
    }
    unsafe fn column_bytes(_: Self::Stmt, _: c_int) -> c_int {
        2
    }
}

fn open<'a>(stmt: &'a Stmt<'a>) -> OpenRows<Model<'a>> {
    OpenRows {
        // SAFETY: Only this value ends the statement of the model.
        stmt: unsafe { OwnedStmt::new(stmt) },
        columns: Vec::new(),
    }
}

fn check_open_statement(asked: i64, action: u8, replaces: bool, late: bool) {
    let db = Db::default();
    let [first, second] = [(), ()].map(|()| Stmt::new(&db, SQLITE_INTEGER, [SQLITE_DONE; 3]));
    {
        // SAFETY: Only this value closes the database of the model.
        let mut conn = unsafe { Connection::<Model<'_>>::new(&db) };
        let number = conn.keep(open(&first));
        let taken = conn.take(asked);
        assert_eq!(
            taken.is_some(),
            asked == number,
            "only its own number reaches a statement"
        );
        if let Some(rows) = taken {
            match action {
                0 => conn.put_back(rows),
                1 => assert_eq!(rows.stmt.finish(), SQLITE_OK),
                _ => drop(rows),
            }
        }
        if replaces {
            let next = conn.keep(open(&second));
            assert_eq!(first.ends.get(), 1, "a new statement ends the old one");
            if late {
                assert!(
                    conn.take(number).is_none(),
                    "an old number reaches no statement"
                );
                assert_eq!(second.ends.get(), 0);
            }
            assert!(conn.take(next).is_some());
        } else {
            drop(open(&second));
        }
        #[cfg(kani)]
        {
            kani::cover!(asked == number && action == 0 && !replaces, "left open");
            kani::cover!(asked != number && replaces, "a late call");
        }
    }
    assert_eq!(db.finalized.get(), db.open.get(), "no statement is left");
    assert_eq!(db.closed.get(), 1, "the database closes once");
}

/// A kept statement ends exactly once and before its database, whoever ends
/// it, and a late call cannot reach the statement of the next reader.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub fn proof_sqlite_open_statement() {
    #[cfg(kani)]
    check_open_statement(kani::any(), kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for asked in [0, 1, 2] {
        for action in 0..3 {
            for flags in 0..4 {
                check_open_statement(asked, action, flags & 1 > 0, flags & 2 > 0);
            }
        }
    }
}

fn kept<'a>(stmt: &'a Stmt<'a>, text: &str) -> Kept<Model<'a>> {
    Kept {
        text: text.to_owned(),
        // SAFETY: Only this value ends the statement of the model.
        stmt: unsafe { OwnedStmt::new(stmt) },
        wanted: 0,
        short: None,
    }
}

fn check_kept_statements(first_place: usize, second_place: usize, asked: usize, same: bool) {
    let db = Db::default();
    let [first, second] = [(), ()].map(|()| Stmt::new(&db, SQLITE_INTEGER, [SQLITE_DONE; 3]));
    {
        // SAFETY: Only this value closes the database of the model.
        let mut conn = unsafe { Connection::<Model<'_>>::new(&db) };
        conn.retain(first_place, kept(&first, "a"));
        conn.retain(second_place, kept(&second, "b"));
        let replaced = first_place == second_place;
        assert_eq!(first.ends.get() == 1, replaced, "one statement at a place");
        let found = conn.reuse(asked, if same { "b" } else { "a" });
        let is_there = if same {
            asked == second_place
        } else {
            asked == first_place && !replaced
        };
        assert_eq!(found.is_some(), is_there, "only the same text is found");
        if let Some(found) = found {
            let stmt = if same { &second } else { &first };
            assert_eq!(stmt.resets.get(), 1, "a kept statement is not running");
            assert!(
                conn.reuse(asked, &found.text).is_none(),
                "a statement in use is not found again"
            );
        }
    }
    assert_eq!(db.finalized.get(), 2, "no statement is left");
    assert_eq!(db.closed.get(), 1, "the database closes once");
    #[cfg(kani)]
    {
        kani::cover!(asked == 0 && !same, "look up a at zero");
        kani::cover!(asked == 0 && same, "look up b at zero");
        kani::cover!(asked == 1 && !same, "look up a at one");
        kani::cover!(asked == 1 && same, "look up b at one");
    }
}

// Fix the two writes in each proof so the solver sees one history of the
// vector's length and one order of destruction. Try every slot and text.
fn check_places(first: usize, second: usize) {
    #[cfg(kani)]
    check_kept_statements(first, second, usize::from(kani::any::<bool>()), kani::any());
    #[cfg(not(kani))]
    for asked in 0..2 {
        check_kept_statements(first, second, asked, false);
        check_kept_statements(first, second, asked, true);
    }
}

/// Grow the cache from one slot to two. Both statements stay available.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_sqlite_kept_statement() {
    check_places(0, 1);
}

/// Fill the gap before the first statement without displacing it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_sqlite_kept_statement_reverse() {
    check_places(1, 0);
}

/// Replace the only statement in a one-slot cache.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_sqlite_kept_statement_replace_first() {
    check_places(0, 0);
}

/// Replace the second slot while the first stays empty.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_sqlite_kept_statement_replace_second() {
    check_places(1, 1);
}

fn check_block_copies(kind: c_int, end: c_int, stops_at: usize) {
    let db = Db::default();
    let stmt = Stmt::new(&db, kind, [SQLITE_ROW, SQLITE_ROW, end]);
    let mut columns = None;
    let mut asked = 0;
    // SAFETY: The statement of the model lives until the end.
    let block = unsafe {
        read_block::<Model<'_>>(
            &stmt,
            &mut columns,
            || vec![String::new()],
            || {
                asked += 1;
                if asked > stops_at {
                    Err((1, String::new()))
                } else {
                    Ok(())
                }
            },
        )
    };
    stmt.overwrite(b'!');
    assert_eq!(
        block.rows.len(),
        stops_at.min(2),
        "the rows before an error are kept"
    );
    for (at, row) in block.rows.iter().enumerate() {
        let digit = b'0' + at as u8;
        let same = match row.first() {
            Some(SqlValue::Int(n)) => kind == SQLITE_INTEGER && *n == at as i64 + 1,
            Some(SqlValue::Text(text)) => kind == SQLITE_TEXT && text.as_bytes() == [digit, b'x'],
            Some(SqlValue::Blob(blob)) => kind == SQLITE_BLOB && blob[..] == [digit, b'x'],
            Some(SqlValue::Null) => kind == 5,
            _ => false,
        };
        assert!(same && row.len() == 1, "a row keeps its own values");
    }
    let expected = if stops_at < 3 {
        matches!(block.end, End::Failed(_))
    } else if end == SQLITE_DONE {
        block.end == End::Done
    } else {
        block.end == End::Stopped(end)
    };
    assert!(expected, "the block says why it ended");
    #[cfg(kani)]
    {
        kani::cover!(stops_at == 3 && end == SQLITE_IOERR, "an error after rows");
        kani::cover!(stops_at == 1, "the time ran out");
    }
}

/// The values of a block are copies, and an error does not take the rows
/// before it.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub fn proof_sqlite_block_copies() {
    #[cfg(kani)]
    {
        // The other kinds run natively and in Miri. The UTF-8 check of a text
        // would be most of the work here.
        let end = if kani::any() {
            SQLITE_DONE
        } else {
            SQLITE_IOERR
        };
        let stops_at = if kani::any() { 1 } else { 3 };
        check_block_copies(SQLITE_BLOB, end, stops_at);
    }
    #[cfg(not(kani))]
    for kind in [SQLITE_INTEGER, SQLITE_TEXT, SQLITE_BLOB, 5] {
        for stops_at in 0..=3 {
            check_block_copies(kind, SQLITE_DONE, stops_at);
            check_block_copies(kind, SQLITE_IOERR, stops_at);
        }
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn sqlite_rows_native_and_miri() {
    proof_sqlite_open_statement();
    proof_sqlite_kept_statement();
    proof_sqlite_kept_statement_reverse();
    proof_sqlite_kept_statement_replace_first();
    proof_sqlite_kept_statement_replace_second();
    proof_sqlite_block_copies();
}
