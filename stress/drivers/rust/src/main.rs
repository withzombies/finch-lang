//! The Rust side of the driver benchmark. `run.py` starts it once for each measurement. The
//! Finch program in `../src` does the same work.

mod measure;
mod mysql;
mod postgres;
mod redis_kv;
mod sqlite;
mod sqlx_all;

use measure::{Outcome, Settings};

fn main() -> Outcome {
    let s = Settings::from_environment()?;
    // SQLite has no waits, so its callers are threads.
    if s.driver == "rusqlite" {
        return sqlite::bench(&s);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match (s.server.as_str(), s.driver.as_str()) {
            ("postgres", "tokio-postgres") => postgres::bench(&s).await,
            ("mysql", "mysql_async") => mysql::bench(&s).await,
            ("redis", _) => redis_kv::bench(&s).await,
            ("postgres", "sqlx") => sqlx_all::postgres::bench(&s).await,
            ("mysql", "sqlx") => sqlx_all::mysql::bench(&s).await,
            ("sqlite", "sqlx") => sqlx_all::sqlite::bench(&s).await,
            other => Err(format!("unknown driver {other:?}").into()),
        }
    })
}
