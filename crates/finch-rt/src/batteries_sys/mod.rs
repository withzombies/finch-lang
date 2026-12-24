//! Wave 1C OS & System C-ABI runtime batteries for Finch:
//! - `fs` and `tempfile` operations
//! - `watch` scoped file notifications via kqueue and inotify
//! - `datetime` UTC wall-clock & TZif (`rt_datetime_now_utc`, `rt_datetime_read_tzif`, `rt_datetime_system_tz`)
//! - `sqlite` `-lsqlite3` (`rt_sqlite_open`, `rt_sqlite_close`, `rt_sqlite_query`)
//! - `http` `-lcurl` TLS/H1.1/H2/H3 (`rt_http_exchange`)

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

#[cfg(any(feature = "batteries", feature = "kani-check", test, kani))]
pub(crate) mod codec_input;
#[cfg(feature = "batteries")]
pub mod codec_stream;
#[cfg(feature = "batteries")]
pub use codec_stream::*;
#[cfg(any(feature = "batteries", feature = "kani-check", test, kani))]
pub(crate) mod zip_step;
#[cfg(feature = "batteries")]
pub mod zip_stream;
#[cfg(feature = "batteries")]
pub use zip_stream::*;
pub mod datetime_rt;
pub(crate) mod dispose;
pub mod fs_rt;
#[cfg_attr(any(miri, kani), allow(dead_code))]
mod http_idle;
pub mod http_rt;
#[cfg(all(test, any(target_os = "macos", target_os = "linux"), not(miri)))]
mod http_tests;
pub mod process_rt;
pub(crate) mod sqlite_place;
pub(crate) mod sqlite_rows;
pub mod sqlite_rt;
#[cfg_attr(any(miri, kani), allow(dead_code))]
mod sqlite_text;
pub mod watch_rt;
pub mod wire_sys;

pub use datetime_rt::{
    rt_datetime_now_utc, rt_datetime_read_tzif, rt_datetime_system_tz, rt_monotonic_micros,
};
pub use fs_rt::*;
pub use http_rt::rt_http_exchange;
pub use process_rt::*;
pub use sqlite_rt::{
    rt_sqlite_close, rt_sqlite_dispose, rt_sqlite_in_transaction, rt_sqlite_open, rt_sqlite_query,
    rt_sqlite_rows_end, rt_sqlite_rows_next, rt_sqlite_rows_open,
};
pub use watch_rt::{rt_watch_close, rt_watch_open, rt_watch_poll, rt_watch_read};
