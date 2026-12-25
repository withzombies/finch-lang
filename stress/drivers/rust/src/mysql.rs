//! mysql_async with its own pool and its cache of prepared statements.

use std::sync::Arc;

use futures_util::TryStreamExt;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, TxOpts};

use crate::measure::{
    ALL, ITEMS, Item, Outcome, STORED, Settings, check_stored, marks::*, measure, megabyte, need,
    row_for, values,
};

type Cells = (i64, String, i32, f64, String);

fn item((id, name, qty, price, note): Cells) -> Item {
    Item {
        id,
        name,
        qty,
        price,
        note,
    }
}

pub async fn bench(s: &Settings) -> Outcome {
    // By default the driver would change to the socket file of the server, ask it for two settings
    // after each login, and reset a connection before it goes back to the pool. No other driver
    // here does these.
    // The pool closes every idle connection above its lower limit, so that is the size too.
    let pool_options = PoolOpts::default()
        .with_constraints(PoolConstraints::new(s.pool, s.pool).ok_or("the size of the pool")?)
        .with_reset_connection(false);
    let options: Opts = OptsBuilder::default()
        .ip_or_hostname(s.host.clone())
        .tcp_port(s.port)
        .user(Some("bench"))
        .pass(Some(s.password.clone()))
        .db_name(Some("bench"))
        .prefer_socket(false)
        .max_allowed_packet(Some(256 << 20))
        .wait_timeout(Some(28_800))
        .pool_opts(pool_options)
        .into();
    if s.work == "connect" {
        measure(s, move |_| {
            let options = options.clone();
            async move {
                Conn::new(options).await?.disconnect().await?;
                Ok(())
            }
        })
        .await?;
        return Ok(());
    }
    let pool = Pool::new(options);
    let db = pool.clone();
    match s.work.as_str() {
        "one" => {
            measure(s, move |number| {
                let db = db.clone();
                async move {
                    let id = row_for(number, ITEMS);
                    let mut conn = db.get_conn().await?;
                    let row: Option<Cells> = conn.exec_first(ONE, (id,)).await?;
                    item(row.ok_or("no row")?).check_all(id)
                }
            })
            .await?;
        }
        "hundred" => {
            measure(s, move |number| {
                let db = db.clone();
                async move {
                    let first = row_for(number, ITEMS - 100);
                    let mut conn = db.get_conn().await?;
                    let items = conn
                        .exec_map(HUNDRED, (first,), |cells: Cells| item(cells))
                        .await?;
                    for (item, id) in items.iter().zip(first..) {
                        item.check(id)?;
                    }
                    need(items.len() == 100, "rows")
                }
            })
            .await?;
        }
        "stream" => {
            measure(s, move |_| {
                let db = db.clone();
                async move {
                    let mut conn = db.get_conn().await?;
                    let mut rows = conn.exec_stream::<Cells, _, _>(ALL, ()).await?;
                    let mut id = 0;
                    while let Some(cells) = rows.try_next().await? {
                        id += 1;
                        item(cells).check(id)?;
                    }
                    need(id == ITEMS, "rows of the stream")
                }
            })
            .await?;
        }
        "insert" => {
            let calls = measure(s, move |number| {
                let db = db.clone();
                async move {
                    let mut conn = db.get_conn().await?;
                    conn.exec_drop(INSERT, values(number)).await?;
                    need(conn.affected_rows() == 1, "rows of an insert")
                }
            })
            .await?;
            stored(&pool, calls).await?;
        }
        "transaction" => {
            let calls = measure(s, move |number| {
                let db = db.clone();
                async move {
                    let mut conn = db.get_conn().await?;
                    let mut tx = conn.start_transaction(TxOpts::default()).await?;
                    for i in 0..10 {
                        tx.exec_drop(INSERT, values(number * 10 + i)).await?;
                        need(tx.affected_rows() == 1, "rows of an insert")?;
                    }
                    tx.commit().await?;
                    Ok(())
                }
            })
            .await?;
            stored(&pool, calls * 10).await?;
        }
        "batch" => {
            let calls = measure(s, move |number| {
                let db = db.clone();
                async move {
                    let mut conn = db.get_conn().await?;
                    let mut tx = conn.start_transaction(TxOpts::default()).await?;
                    tx.exec_batch(INSERT, (0..1000).map(|i| values(number * 1000 + i)))
                        .await?;
                    tx.commit().await?;
                    Ok(())
                }
            })
            .await?;
            stored(&pool, calls * 1000).await?;
        }
        "echo" => {
            let bytes = Arc::new(megabyte());
            measure(s, move |_| {
                let (db, bytes) = (db.clone(), bytes.clone());
                async move {
                    let mut conn = db.get_conn().await?;
                    let back: Option<Vec<u8>> =
                        conn.exec_first(MYSQL_ECHO, (bytes.as_slice(),)).await?;
                    need(back.as_ref() == Some(&*bytes), "the bytes that came back")
                }
            })
            .await?;
        }
        other => return Err(format!("unknown work {other}").into()),
    }
    Ok(())
}

async fn stored(pool: &Pool, calls: u64) -> Outcome {
    let row: Option<(i64, String)> = pool.get_conn().await?.query_first(STORED).await?;
    let (rows, sum) = row.ok_or("no row")?;
    check_stored(rows, &sum, calls)
}
