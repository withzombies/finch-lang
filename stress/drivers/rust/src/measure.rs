//! Runs one kind of call from many tasks, and prints what it cost. See `measure.finch`.

use std::env::var;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use meter::{cpu_micros, nanos, peak_kib};

pub type Failure = Box<dyn Error + Send + Sync>;
pub type Outcome<T = ()> = Result<T, Failure>;

pub struct Settings {
    pub server: String,
    pub driver: String,
    pub work: String,
    pub callers: u64,
    pub pool: usize,
    pub millis: u64,
    pub calls: u64,
    pub host: String,
    pub port: u16,
    pub password: String,
    pub file: String,
}

impl Settings {
    pub fn from_environment() -> Outcome<Self> {
        let text = |name: &str| var(format!("BENCH_{name}")).unwrap_or_default();
        Ok(Self {
            server: text("SERVER"),
            driver: text("DRIVER"),
            work: text("WORK"),
            callers: text("CALLERS").parse()?,
            pool: text("POOL").parse()?,
            millis: text("MILLIS").parse()?,
            calls: text("CALLS").parse()?,
            host: text("HOST"),
            port: text("PORT").parse()?,
            password: text("PASSWORD"),
            file: text("FILE"),
        })
    }
}

const WARMUP_NANOS: i64 = 250_000_000;

/// Runs `call` from all callers and prints the result. Returns the number of all calls.
pub async fn measure<F, R>(s: &Settings, call: F) -> Outcome<u64>
where
    F: Fn(u64) -> R + Clone + Send + Sync + 'static,
    R: Future<Output = Outcome> + Send,
{
    let next = Arc::new(AtomicU64::new(0));
    let mut calls = s.calls;
    if calls == 0 {
        let begin = nanos();
        let mut tasks = Vec::new();
        for _ in 0..s.callers {
            let (next, call) = (next.clone(), call.clone());
            tasks.push(tokio::spawn(async move {
                loop {
                    call(next.fetch_add(1, Relaxed)).await?;
                    if nanos() - begin >= WARMUP_NANOS {
                        return Outcome::Ok(());
                    }
                }
            }));
        }
        for task in tasks {
            task.await??;
        }
        calls = planned(s, next.load(Relaxed), nanos() - begin);
    }
    let last = next.load(Relaxed) + calls;
    let cpu = cpu_micros();
    let begin = nanos();
    let mut tasks = Vec::new();
    for _ in 0..s.callers {
        let (next, call) = (next.clone(), call.clone());
        tasks.push(tokio::spawn(async move {
            let mut times = Vec::new();
            loop {
                let number = next.fetch_add(1, Relaxed);
                if number >= last {
                    return Outcome::Ok(times);
                }
                let start = nanos();
                call(number).await?;
                times.push(nanos() - start);
            }
        }));
    }
    let mut lists = Vec::new();
    for task in tasks {
        lists.push(task.await??);
    }
    print(calls, nanos() - begin, cpu_micros() - cpu, lists)?;
    Ok(last)
}

/// The same with a thread for each caller. `call` also gets the caller's own state.
pub fn measure_threads(s: &Settings, call: impl Fn(u64) -> Outcome + Sync) -> Outcome<u64> {
    let next = AtomicU64::new(0);
    let mut calls = s.calls;
    if calls == 0 {
        let begin = nanos();
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..s.callers)
                .map(|_| {
                    scope.spawn(|| {
                        loop {
                            call(next.fetch_add(1, Relaxed))?;
                            if nanos() - begin >= WARMUP_NANOS {
                                return Outcome::Ok(());
                            }
                        }
                    })
                })
                .collect();
            threads
                .into_iter()
                .try_for_each(|t| t.join().map_err(|_| "a caller failed")?)
        })?;
        calls = planned(s, next.load(Relaxed), nanos() - begin);
    }
    let last = next.load(Relaxed) + calls;
    let cpu = cpu_micros();
    let begin = nanos();
    let lists: Vec<Vec<i64>> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..s.callers)
            .map(|_| {
                scope.spawn(|| {
                    let mut times = Vec::new();
                    loop {
                        let number = next.fetch_add(1, Relaxed);
                        if number >= last {
                            return Outcome::Ok(times);
                        }
                        let start = nanos();
                        call(number)?;
                        times.push(nanos() - start);
                    }
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().map_err(|_| Failure::from("a caller failed"))?)
            .collect::<Outcome<_>>()
    })?;
    print(calls, nanos() - begin, cpu_micros() - cpu, lists)?;
    Ok(last)
}

fn planned(s: &Settings, done: u64, nanos: i64) -> u64 {
    (done * s.millis * 1_000_000 / nanos.unsigned_abs().max(1)).max(s.callers * 2)
}

fn print(calls: u64, nanos: i64, cpu: i64, lists: Vec<Vec<i64>>) -> Outcome {
    let peak = peak_kib();
    let mut times = lists.concat();
    times.sort_unstable();
    need(times.len() as u64 == calls, "the number of calls")?;
    let (half, slow) = (times[times.len() / 2], times[times.len() * 99 / 100]);
    println!(
        "result calls={calls} wall={} cpu={cpu} p50={} p99={} peak={peak}",
        nanos / 1000,
        half / 1000,
        slow / 1000
    );
    Ok(())
}

pub const ITEMS: i64 = 100_000;

/// The row for a call. Neighbouring calls read rows that are far apart.
pub fn row_for(number: u64, limit: i64) -> i64 {
    number as i64 * 7919 % limit + 1
}

pub fn need(is_true: bool, what: &str) -> Outcome {
    if is_true {
        Ok(())
    } else {
        Err(format!("wrong answer: {what}").into())
    }
}

/// A row of the table `items`.
pub struct Item {
    pub id: i64,
    pub name: String,
    pub qty: i32,
    pub price: f64,
    pub note: String,
}

impl Item {
    pub fn check(&self, id: i64) -> Outcome {
        let is_right = self.id == id
            && i64::from(self.qty) == id * 7 % 1000
            && self.price == id as f64 * 0.25
            && self.name.len() == 13
            && self.note.len() == 32;
        if is_right {
            Ok(())
        } else {
            Err(format!("wrong answer: row {id}").into())
        }
    }

    pub fn check_all(&self, id: i64) -> Outcome {
        self.check(id)?;
        need(
            self.name == format!("item-{id:08}") && self.note == format!("{id:032x}"),
            "the texts of a row",
        )
    }
}

/// The values of a new row in the table `sink`.
pub fn values(n: u64) -> (i64, String, f64) {
    (n as i64, format!("name-{n}"), n as f64 * 0.5)
}

pub fn megabyte() -> Vec<u8> {
    (0..1_048_576_u32).map(|i| ((i * 31) & 255) as u8).collect()
}

pub const STORED: &str = "SELECT count(*) AS c, CAST(sum(n) AS CHAR(30)) AS s FROM sink";

/// Every row is there once. The numbers start at 0.
pub fn check_stored(rows: i64, sum: &str, calls: u64) -> Outcome {
    let count = calls as i64;
    need(
        rows == count && sum.trim() == (count * (count - 1) / 2).to_string(),
        &format!("{rows} stored rows with the sum {sum}, not {count}"),
    )
}

pub const ALL: &str = "SELECT id, name, qty, price, note FROM items ORDER BY id";

/// The statements with `$1`.
pub mod dollars {
    pub const ONE: &str = "SELECT id, name, qty, price, note FROM items WHERE id = $1";
    pub const HUNDRED: &str =
        "SELECT id, name, qty, price, note FROM items WHERE id >= $1 ORDER BY id LIMIT 100";
    pub const INSERT: &str = "INSERT INTO sink (n, name, price) VALUES ($1, $2, $3)";
    pub const ECHO: &str = "SELECT $1::bytea AS v";
}

/// The statements with `?`.
pub mod marks {
    pub const ONE: &str = "SELECT id, name, qty, price, note FROM items WHERE id = ?";
    pub const HUNDRED: &str =
        "SELECT id, name, qty, price, note FROM items WHERE id >= ? ORDER BY id LIMIT 100";
    pub const INSERT: &str = "INSERT INTO sink (n, name, price) VALUES (?, ?, ?)";
    pub const ECHO: &str = "SELECT ? AS v";
    pub const MYSQL_ECHO: &str = "SELECT CAST(? AS BINARY) AS v";
}
