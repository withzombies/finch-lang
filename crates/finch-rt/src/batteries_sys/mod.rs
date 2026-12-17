//! Wave 1C OS & System C-ABI runtime batteries for Finch:
//! - `fs` & `tempfile` (`rt_batt_fs_op`)
//! - `watch` macOS `kqueue` `EVFILT_VNODE` (`rt_batt_watch_poll`)
//! - `datetime` UTC wall-clock & TZif (`rt_batt_datetime_now_utc`, `rt_batt_datetime_tz_info`)
//! - `sqlite` `-lsqlite3` (`rt_batt_sqlite_open`, `rt_batt_sqlite_close`, `rt_batt_sqlite_query`)
//! - `http` `-lcurl` TLS/H1.1/H2/H3 (`rt_batt_http_exchange`)

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

pub mod datetime_rt;
pub mod fs_rt;
pub mod http_rt;
pub mod process_rt;
pub mod sqlite_rt;
pub mod watch_rt;
pub mod wire_sys;

pub use datetime_rt::{rt_batt_datetime_now_utc, rt_batt_datetime_tz_info};
pub use fs_rt::rt_batt_fs_op;
pub use http_rt::rt_batt_http_exchange;
pub use process_rt::{
    rt_batt_process_child_io, rt_batt_process_env_op, rt_batt_process_run, rt_batt_process_spawn,
};
pub use sqlite_rt::{rt_batt_sqlite_close, rt_batt_sqlite_open, rt_batt_sqlite_query};
pub use watch_rt::rt_batt_watch_poll;
