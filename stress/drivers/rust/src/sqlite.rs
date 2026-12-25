//! rusqlite with a thread for each caller, a small pool and prepared statements. Writers take
//! turns before they ask for a connection, because SQLite lets only one write at a time.

use std::ops::Deref;
use std::sync::{Condvar, Mutex};

use rusqlite::{Connection, Row, TransactionBehavior};

use crate::measure::{
    ALL, ITEMS, Item, Outcome, STORED, Settings, check_stored, marks::*, measure_threads, megabyte,
    need, row_for, values,
};

fn item(row: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get(0)?,
        name: row.get(1)?,
        qty: row.get(2)?,
        price: row.get(3)?,
        note: row.get(4)?,
    })
}

fn open(file: &str) -> Outcome<Connection> {
    let db = Connection::open(file)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL")?;
    Ok(db)
}

fn read_one(db: &Connection, id: i64) -> Outcome {
    db.prepare_cached(ONE)?.query_row([id], item)?.check_all(id)
}

struct Pool {
    free: Mutex<Vec<Connection>>,
    returned: Condvar,
    writer: Mutex<()>,
}

struct Loan<'a> {
    pool: &'a Pool,
    db: Option<Connection>,
}

impl Pool {
    fn get(&self) -> Outcome<Loan<'_>> {
        let mut free = self.free.lock().map_err(|_| "a poisoned lock")?;
        loop {
            if let Some(db) = free.pop() {
                return Ok(Loan {
                    pool: self,
                    db: Some(db),
                });
            }
            free = self.returned.wait(free).map_err(|_| "a poisoned lock")?;
        }
    }
}

impl Deref for Loan<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.db.as_ref().expect("the connection stays until drop")
    }
}

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        if let (Ok(mut free), Some(db)) = (self.pool.free.lock(), self.db.take()) {
            free.push(db);
        }
        self.pool.returned.notify_one();
    }
}

pub fn bench(s: &Settings) -> Outcome {
    if s.work == "connect" {
        measure_threads(s, |number| {
            let db = open(&s.file)?;
            read_one(&db, row_for(number, ITEMS))?;
            db.close().map_err(|(_, error)| error)?;
            Ok(())
        })?;
        return Ok(());
    }
    let mut free = Vec::new();
    for _ in 0..s.pool {
        let db = open(&s.file)?;
        db.execute_batch("PRAGMA journal_mode=WAL")?;
        free.push(db);
    }
    let pool = Pool {
        free: Mutex::new(free),
        returned: Condvar::new(),
        writer: Mutex::new(()),
    };
    let write = |count: u64, body: &(dyn Fn(&Connection) -> Outcome + Sync)| -> Outcome {
        let _turn = pool.writer.lock().map_err(|_| "a poisoned lock")?;
        let db = pool.get()?;
        if count == 1 {
            return body(&db);
        }
        let tx = rusqlite::Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
        body(&tx)?;
        Ok(tx.commit()?)
    };
    let insert = |db: &Connection, n: u64| -> Outcome {
        let (n, name, price) = values(n);
        need(
            db.prepare_cached(INSERT)?.execute((n, name, price))? == 1,
            "rows of an insert",
        )
    };
    match s.work.as_str() {
        "one" => {
            measure_threads(s, |number| read_one(&*pool.get()?, row_for(number, ITEMS)))?;
        }
        "hundred" => {
            measure_threads(s, |number| {
                let first = row_for(number, ITEMS - 100);
                let db = pool.get()?;
                let mut statement = db.prepare_cached(HUNDRED)?;
                let items = statement
                    .query_map([first], item)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (item, id) in items.iter().zip(first..) {
                    item.check(id)?;
                }
                need(items.len() == 100, "rows")
            })?;
        }
        "stream" => {
            measure_threads(s, |_| {
                let db = pool.get()?;
                let mut statement = db.prepare_cached(ALL)?;
                let mut id = 0;
                for row in statement.query_map([], item)? {
                    id += 1;
                    row?.check(id)?;
                }
                need(id == ITEMS, "rows of the stream")
            })?;
        }
        "insert" => {
            let calls = measure_threads(s, |number| write(1, &|db| insert(db, number)))?;
            stored(&*pool.get()?, calls)?;
        }
        "transaction" | "batch" => {
            let count = if s.work == "batch" { 1000 } else { 10 };
            let calls = measure_threads(s, |number| {
                write(count, &|db| {
                    (0..count).try_for_each(|i| insert(db, number * count + i))
                })
            })?;
            stored(&*pool.get()?, calls * count)?;
        }
        "echo" => {
            let bytes = megabyte();
            measure_threads(s, |_| {
                let db = pool.get()?;
                let back: Vec<u8> = db
                    .prepare_cached(ECHO)?
                    .query_row([&bytes], |row| row.get(0))?;
                need(back == bytes, "the bytes that came back")
            })?;
        }
        other => return Err(format!("unknown work {other}").into()),
    }
    Ok(())
}

fn stored(db: &Connection, calls: u64) -> Outcome {
    let (rows, sum): (i64, String) =
        db.query_row(STORED, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
    check_stored(rows, &sum, calls)
}
