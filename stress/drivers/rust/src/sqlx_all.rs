//! sqlx with its own pool. The three databases differ only in the types and the statements.

use std::sync::Arc;

use futures_util::TryStreamExt;
use sqlx::{Connection, QueryBuilder, Row};

use crate::measure::{
    ALL, ITEMS, Item, Outcome, STORED, Settings, check_stored, measure, megabyte, need, row_for,
    values,
};

macro_rules! bench {
    ($name:ident, $db:ty, $row:ty, $connection:ty, $pool_options:ty, $statements:ident, $echo:expr, $options:expr) => {
        pub mod $name {
            use super::*;
            use crate::measure::$statements::{HUNDRED, INSERT, ONE};

            fn item(row: &$row) -> Outcome<Item> {
                Ok(Item {
                    id: row.try_get(0)?,
                    name: row.try_get(1)?,
                    qty: row.try_get(2)?,
                    price: row.try_get(3)?,
                    note: row.try_get(4)?,
                })
            }

            pub async fn bench(s: &Settings) -> Outcome {
                let options = $options(s);
                if s.work == "connect" {
                    let reads = s.server == "sqlite";
                    measure(s, move |number| {
                        let options = options.clone();
                        async move {
                            let mut db = <$connection>::connect_with(&options).await?;
                            if reads {
                                let id = row_for(number, ITEMS);
                                let row = sqlx::query(ONE).bind(id).fetch_one(&mut db).await?;
                                item(&row)?.check_all(id)?;
                            }
                            db.close().await?;
                            Ok(())
                        }
                    })
                    .await?;
                    return Ok(());
                }
                // SQLite allows one write at a time. Without a pool of one for the writes, tasks
                // would sleep in SQLite until the file is free.
                let is_write = matches!(s.work.as_str(), "insert" | "transaction" | "batch");
                let connections = if s.server == "sqlite" && is_write {
                    1
                } else {
                    s.pool as u32
                };
                // By default the pool sends a ping before each loan. No other driver here does.
                let pool = <$pool_options>::new()
                    .max_connections(connections)
                    .acquire_timeout(std::time::Duration::from_secs(30))
                    .test_before_acquire(false)
                    .connect_lazy_with(options);
                let db = pool.clone();
                match s.work.as_str() {
                    "one" => {
                        measure(s, move |number| {
                            let db = db.clone();
                            async move {
                                let id = row_for(number, ITEMS);
                                let row = sqlx::query(ONE).bind(id).fetch_one(&db).await?;
                                item(&row)?.check_all(id)
                            }
                        })
                        .await?;
                    }
                    "hundred" => {
                        measure(s, move |number| {
                            let db = db.clone();
                            async move {
                                let first = row_for(number, ITEMS - 100);
                                let rows = sqlx::query(HUNDRED).bind(first).fetch_all(&db).await?;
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
                                let mut rows = sqlx::query(ALL).fetch(&db);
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
                                let (n, name, price) = values(number);
                                let insert = sqlx::query(INSERT).bind(n).bind(name).bind(price);
                                let done = insert.execute(&db).await?;
                                need(done.rows_affected() == 1, "rows of an insert")
                            }
                        })
                        .await?;
                        stored(&pool, calls).await?;
                    }
                    "transaction" => {
                        let calls = measure(s, move |number| {
                            let db = db.clone();
                            async move {
                                let mut tx = db.begin().await?;
                                for i in 0..10 {
                                    let (n, name, price) = values(number * 10 + i);
                                    let insert = sqlx::query(INSERT).bind(n).bind(name).bind(price);
                                    let done = insert.execute(&mut *tx).await?;
                                    need(done.rows_affected() == 1, "rows of an insert")?;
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
                                // The driver has no call for a batch. Its documentation shows one
                                // INSERT with many rows.
                                let mut insert =
                                    QueryBuilder::<$db>::new("INSERT INTO sink (n, name, price) ");
                                let lists = (0..1000).map(|i| values(number * 1000 + i));
                                insert.push_values(lists, |mut row, (n, name, price)| {
                                    row.push_bind(n).push_bind(name).push_bind(price);
                                });
                                let mut tx = db.begin().await?;
                                let done = insert.build().execute(&mut *tx).await?;
                                tx.commit().await?;
                                need(done.rows_affected() == 1000, "rows of a batch")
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
                                let row = sqlx::query($echo)
                                    .bind(bytes.as_slice())
                                    .fetch_one(&db)
                                    .await?;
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

            async fn stored(pool: &sqlx::Pool<$db>, calls: u64) -> Outcome {
                let row = sqlx::query(STORED).fetch_one(pool).await?;
                check_stored(row.try_get(0)?, row.try_get(1)?, calls)
            }
        }
    };
}

bench!(
    postgres,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    sqlx::PgConnection,
    sqlx::postgres::PgPoolOptions,
    dollars,
    crate::measure::dollars::ECHO,
    |s: &Settings| sqlx::postgres::PgConnectOptions::new_without_pgpass()
        .host(&s.host)
        .port(s.port)
        .username("bench")
        .password(&s.password)
        .database("bench")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable)
);

bench!(
    mysql,
    sqlx::MySql,
    sqlx::mysql::MySqlRow,
    sqlx::MySqlConnection,
    sqlx::mysql::MySqlPoolOptions,
    marks,
    crate::measure::marks::MYSQL_ECHO,
    |s: &Settings| sqlx::mysql::MySqlConnectOptions::new()
        .host(&s.host)
        .port(s.port)
        .username("bench")
        .password(&s.password)
        .database("bench")
        .ssl_mode(sqlx::mysql::MySqlSslMode::Disabled)
);

bench!(
    sqlite,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    sqlx::SqliteConnection,
    sqlx::sqlite::SqlitePoolOptions,
    marks,
    crate::measure::marks::ECHO,
    |s: &Settings| sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&s.file)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5))
);
