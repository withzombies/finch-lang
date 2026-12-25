//! What the Finch and the Rust program of the benchmark measure themselves with, so that both
//! use the same clocks. The Node program calls the same functions of the system.

use std::sync::OnceLock;
use std::time::Instant;

use nix::sys::resource::{UsageWho, getrusage};

static START: OnceLock<Instant> = OnceLock::new();

/// Nanoseconds since the first call. The clock never goes back.
pub fn nanos() -> i64 {
    i64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// User and system time of all threads of this process so far, in microseconds, or -1.
pub fn cpu_micros() -> i64 {
    getrusage(UsageWho::RUSAGE_SELF).map_or(-1, |usage| {
        let (user, system) = (usage.user_time(), usage.system_time());
        (user.tv_sec() + system.tv_sec()) * 1_000_000
            + i64::from(user.tv_usec())
            + i64::from(system.tv_usec())
    })
}

/// The most memory that this process had at one time (`VmHWM`), in KiB, or -1.
pub fn peak_kib() -> i64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        })
        .unwrap_or(-1)
}
