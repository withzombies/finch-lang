//! Native UTC clock and IANA / TZif timezone runtime (`rt_datetime_now_utc`,
//! `rt_datetime_system_tz` and `rt_datetime_read_tzif`).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Input, NewBytes, buffer_export};
use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle,
    encode_utc_timestamp, extract_zoneinfo_tz, validate_tz_name,
};

/// Log records and trace spans share one process-relative clock. A microsecond
/// is the unit, not a promise that every pair of samples is distinct.
#[builtin("connections", "http", "log", "sqlite", "time", "trace", Cleanup)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_monotonic_micros() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
}

/// Stop a program that makes a negative `time.Duration`.
/// Finch declares a result, but this never returns.
#[builtin("time", Cleanup, names_caller)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_time_below_zero(number: i64) -> i64 {
    crate::trap::below_zero(number)
}

/// Pure helper normalizing a POSIX `TZ` environment value (e.g. `":America/New_York"`,
/// `"/usr/share/zoneinfo/Europe/London"`, or `"UTC"`) into a validated IANA name.
pub(crate) fn normalize_tz_env_value(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(':').unwrap_or(trimmed);
    if let Some(extracted) = extract_zoneinfo_tz(stripped) {
        return Some(extracted);
    }
    validate_tz_name(stripped).ok()
}

/// Pure signed UTC `(epoch_sec, subsec_nanos)` conversion from a pre-epoch duration.
pub(crate) fn pre_epoch_to_utc(secs_before: u64, nanos_before: u32) -> (i64, u32) {
    let base = i64::try_from(secs_before).unwrap_or(i64::MAX);
    if nanos_before == 0 {
        (base.saturating_neg(), 0)
    } else {
        let adj_sec = base.saturating_neg().saturating_sub(1);
        let adj_nsec = 1_000_000_000u32.saturating_sub(nanos_before);
        (adj_sec, adj_nsec)
    }
}

#[cfg(not(any(miri, kani)))]
mod os_impl {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::batteries_sys::wire_sys::map_fs_io_error;

    pub(super) fn now_utc_parts() -> (i64, u32) {
        let now = SystemTime::now();
        match now.duration_since(UNIX_EPOCH) {
            Ok(d) => (
                i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                d.subsec_nanos(),
            ),
            Err(err) => {
                let d = err.duration();
                pre_epoch_to_utc(d.as_secs(), d.subsec_nanos())
            }
        }
    }

    /// The zone that the machine is set to, or the setting that names none.
    /// An empty `TZ` and a missing `/etc/localtime` mean UTC, see `tzset(3)`
    /// and `localtime(5)`.
    pub(super) fn detect_system_tz() -> Result<String, String> {
        match std::env::var("TZ") {
            Ok(value) if value.trim().is_empty() => return Ok("UTC".to_owned()),
            Ok(value) => {
                return normalize_tz_env_value(&value)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("TZ={value}"));
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => return Err("TZ is not text".to_owned()),
        }
        // The first link names the zone. Its target can be another name of it.
        for path in [
            fs::read_link("/etc/localtime"),
            fs::canonicalize("/etc/localtime"),
        ] {
            match path {
                Ok(path) => {
                    if let Some(zone) = path.to_str().and_then(extract_zoneinfo_tz) {
                        return Ok(zone.to_owned());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok("UTC".to_owned());
                }
                Err(_) => {}
            }
        }
        // `/etc/localtime` can be a copy, which does not say its name.
        if let Ok(text) = fs::read_to_string("/etc/timezone")
            && let Some(zone) = normalize_tz_env_value(&text)
        {
            return Ok(zone.to_owned());
        }
        Err("/etc/localtime names no zone".to_owned())
    }

    pub(super) fn read_tzif_file(validated_tz_name: &str) -> Result<Vec<u8>, (u8, String)> {
        let full_path = format!("/usr/share/zoneinfo/{validated_tz_name}");
        fs::read(&full_path).map_err(map_fs_io_error)
    }
}

#[cfg(any(miri, kani))]
mod os_impl {
    use crate::batteries_sys::wire_sys::FS_ERR_OTHER;

    pub(super) fn now_utc_parts() -> (i64, u32) {
        // `rt_datetime_now_utc` returns a fixed 12-byte timestamp with no
        // error wire; return the zero Unix epoch when the host clock is unavailable.
        (0, 0)
    }

    pub(super) fn detect_system_tz() -> Result<String, String> {
        Ok("UTC".to_owned())
    }

    pub(super) fn read_tzif_file(_validated_tz_name: &str) -> Result<Vec<u8>, (u8, String)> {
        Err((
            FS_ERR_OTHER,
            "datetime TZif OS file unavailable under Miri/Kani".to_owned(),
        ))
    }
}

/// Returns the current UTC wall-clock time as a 12-byte RC=1 `[UInt8]`:
/// `[epoch_sec_i64_be (8B), subsec_nanos_u32_be (4B)]`.
///
/// # Safety
/// Safe to call with no pointer arguments; caller owns the returned RC=1 handle.
#[builtin("datetime", Allocate)]
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_datetime_and_tz_validation
pub unsafe extern "C" fn rt_datetime_now_utc() -> NewBytes {
    let (sec, nsec) = os_impl::now_utc_parts();
    let encoded = encode_utc_timestamp(sec, nsec);
    alloc_u8_array_handle(&encoded)
}

buffer_export! {
    /// Detect the system IANA timezone.
    #[builtin("datetime", Blocking)]
    fn rt_datetime_system_tz() -> NewBytes => system_tz;
}

fn system_tz() -> *mut ObjHeader {
    let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
    match os_impl::detect_system_tz() {
        Ok(zone) => alloc_ok_wire(zone.as_bytes()),
        Err(setting) => alloc_err_wire(FS_ERR_INVALID_INPUT, &setting),
    }
}

buffer_export! {
    /// Load a validated IANA timezone file.
    #[builtin("datetime", Blocking)]
    fn rt_datetime_read_tzif(tz_name: raw_text) -> NewBytes => read_tzif;
}

fn read_tzif(tz_name: Input<'_>) -> *mut ObjHeader {
    let Ok(name) = tz_name.text() else {
        return alloc_err_wire(FS_ERR_INVALID_INPUT, "invalid timezone UTF-8");
    };
    let validated = match validate_tz_name(name) {
        Ok(v) => v,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
    match os_impl::read_tzif_file(validated) {
        Ok(bytes) => alloc_ok_wire(&bytes),
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}
