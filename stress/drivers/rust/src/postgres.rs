//! tokio-postgres with the pool deadpool-postgres and prepared statements.

use std::sync::Arc;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use futures_util::{TryStreamExt, future::try_join_all, pin_mut};
use tokio_postgres::{Config, NoTls, Row};

use crate::measure::{
    ALL, ITEMS, Item, Outcome, STORED, Settings, check_stored, dollars::*, measure, megabyte, need,
    row_for, values,
};

fn item(row: &Row) -> Outcome<Item> {
    Ok(Item {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        qty: row.try_get(2)?,
        price: row.try_get(3)?,
        note: row.try_get(4)?,
    })
}

pub async fn bench(s: &Settings) -> Outcome {
    let mut config = Config::new();
    config
        .host(&s.host)
        .port(s.port)
        .user("bench")
        .password(&s.password)
        .dbname("bench");
    if s.work == "connect" {
        measure(s, move |_| {
            let config = config.clone();
            async move {
                let (client, connection) = config.connect(NoTls).await?;
                let open = tokio::spawn(connection);
                drop(client);
                open.await??;
                Ok(())
            }
        })
        .await?;
        return Ok(());
    }
    // `Fast` only asks whether the connection is still open.
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    let pool = Pool::builder(manager).max_size(s.pool).build()?;
    let db = pool.clone();
    match s.work.as_str() {
        "one" => {
            measure(s, move |number| {
                let db = db.clone();
                async move {
                    let id = row_for(number, ITEMS);
                    let client = db.get().await?;
                    let statement = client.prepare_cached(ONE).await?;
                    item(&client.query_one(&statement, &[&id]).await?)?.check_all(id)
                }
            })
            .await?;
        }
        "hundred" => {
            measure(s, move |number| {
                let db = db.clone();
                async move {
                    let first = row_for(number, ITEMS - 100);
                    let client = db.get().await?;
                    let statement = client.prepare_cached(HUNDRED).await?;
                    let rows = client.query(&statement, &[&first]).await?;
                    let items = rows.iter().map(item).collect::<Outcome<Vec<_>>>()?;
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
                    let client = db.get().await?;
                    let statement = client.prepare_cached(ALL).await?;
                    let none: [i64; 0] = [];
                    let rows = client.query_raw(&statement, none).await?;
                    pin_mut!(rows);
                    let mut id = 0;
                    while let Some(row) = rows.try_next().await? {
                        id += 1;
                        item(&row)?.check(id)?;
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
                    let client = db.get().await?;
                    let statement = client.prepare_cached(INSERT).await?;
                    let (n, name, price) = values(number);
                    let count = client.execute(&statement, &[&n, &name, &price]).await?;
                    need(count == 1, "rows of an insert")
                }
            })
            .await?;
            stored(&pool, calls).await?;
        }
        "transaction" => {
            let calls = measure(s, move |number| {
                let db = db.clone();
                async move {
                    let mut client = db.get().await?;
                    let tx = client.transaction().await?;
                    let statement = tx.prepare_cached(INSERT).await?;
                    for i in 0..10 {
                        let (n, name, price) = values(number * 10 + i);
                        let count = tx.execute(&statement, &[&n, &name, &price]).await?;
                        need(count == 1, "rows of an insert")?;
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
                    let mut client = db.get().await?;
                    let tx = client.transaction().await?;
                    let statement = tx.prepare_cached(INSERT).await?;
                    let lists: Vec<_> = (0..1000).map(|i| values(number * 1000 + i)).collect();
                    // The driver has no call for a batch. It sends statements that wait together
                    // in one go, which its documentation calls pipelining.
                    let tx_ref = &tx;
                    let statement = &statement;
                    let counts = try_join_all(lists.iter().map(|(n, name, price)| async move {
                        tx_ref.execute(statement, &[n, name, price]).await
                    }))
                    .await?;
                    tx.commit().await?;
                    need(counts.iter().sum::<u64>() == 1000, "rows of a batch")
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
                    let client = db.get().await?;
                    let statement = client.prepare_cached(ECHO).await?;
                    let row = client.query_one(&statement, &[&*bytes]).await?;
                    let back: Vec<u8> = row.try_get(0)?;
                    need(back == *bytes, "the bytes that came back")
                }
            })
            .await?;
        }
        other => return Err(format!("unknown work {other}").into()),
    }
    Ok(())
}

async fn stored(pool: &Pool, calls: u64) -> Outcome {
    let row = pool.get().await?.query_one(STORED, &[]).await?;
    check_stored(row.try_get(0)?, row.try_get(1)?, calls)
}
