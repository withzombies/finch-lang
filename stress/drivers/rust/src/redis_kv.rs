//! redis-rs. `redis-rs` shares one connection that carries the requests of all callers at
//! once. `redis-rs-pool` borrows a connection from deadpool-redis for each call.

use std::collections::HashMap;

use deadpool_redis::{Config, Pool, Runtime};
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::{AsyncCommands, AsyncConnectionConfig, Client};

use crate::measure::{Outcome, Settings, measure, need};

#[derive(Clone)]
enum Store {
    Shared(MultiplexedConnection),
    Pool(Pool),
}

pub async fn bench(s: &Settings) -> Outcome {
    let url = format!(
        "redis://:{}@{}:{}/?protocol=resp3",
        s.password, s.host, s.port
    );
    let client = Client::open(url.as_str())?;
    // By default a reply that takes more than half a second is an error.
    let options = AsyncConnectionConfig::new()
        .set_response_timeout(None)
        .set_connection_timeout(None);
    if s.work == "connect" {
        measure(s, move |_| {
            let (client, options) = (client.clone(), options.clone());
            async move {
                client
                    .get_multiplexed_async_connection_with_config(&options)
                    .await?;
                Ok(())
            }
        })
        .await?;
        return Ok(());
    }
    let store = if s.driver == "redis-rs-pool" {
        let pool = Config::from_url(url)
            .builder()?
            .max_size(s.pool)
            .runtime(Runtime::Tokio1)
            .build()?;
        Store::Pool(pool)
    } else {
        Store::Shared(
            client
                .get_multiplexed_async_connection_with_config(&options)
                .await?,
        )
    };
    let big: &'static str = "0123456789abcdef".repeat(65_536).leak();
    let work: &'static str = s.work.clone().leak();
    let mut own = client
        .get_multiplexed_async_connection_with_config(&options)
        .await?;
    let _: i64 = own.del("counter").await?;
    let calls = measure(s, move |number| {
        let store = store.clone();
        async move {
            match store {
                Store::Shared(mut db) => call(work, &mut db, number, big).await,
                Store::Pool(pool) => call(work, &mut pool.get().await?, number, big).await,
            }
        }
    })
    .await?;
    match work {
        "set" => {
            let last: String = own.get("s:7").await?;
            need(last == "value-0000000007", "a stored value")
        }
        "incr" => need(own.get::<_, u64>("counter").await? == calls, "the counter"),
        _ => Ok(()),
    }
}

async fn call<C: ConnectionLike + Send + Sync>(
    work: &str,
    db: &mut C,
    number: u64,
    big: &str,
) -> Outcome {
    match work {
        "get" => {
            let i = number % 100;
            let value: String = db.get(format!("k:{i}")).await?;
            need(value == format!("value-{i:010}"), "a value")
        }
        "set" => {
            let i = number % 100;
            let () = db.set(format!("s:{i}"), format!("value-{i:010}")).await?;
            Ok(())
        }
        "echo" => {
            let key = format!("big:{}", number % 16);
            let () = db.set(&key, big).await?;
            let back: String = db.get(&key).await?;
            need(back == big, "the text that came back")
        }
        "pipeline" => {
            let mut commands = redis::pipe();
            for i in 0..100 {
                commands.get(format!("k:{i}"));
            }
            let replies: Vec<String> = commands.query_async(db).await?;
            need(replies.len() == 100, "replies")?;
            for (i, reply) in replies.iter().enumerate() {
                need(*reply == format!("value-{i:010}"), "a value in a pipeline")?;
            }
            Ok(())
        }
        "hgetall" => {
            let fields: HashMap<String, String> = db.hgetall("hash").await?;
            let last = fields.get("f42").map(String::as_str);
            need(
                fields.len() == 100 && last == Some("value-0000000042"),
                "a hash",
            )
        }
        "incr" => {
            let _: i64 = db.incr("counter", 1).await?;
            Ok(())
        }
        other => Err(format!("unknown work {other}").into()),
    }
}
