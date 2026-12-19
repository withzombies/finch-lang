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

use crate::batteries::input::{Input, buffer_export};
use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, alloc_err_wire, alloc_ok_wire, alloc_u8_array_handle,
    encode_utc_timestamp, extract_zoneinfo_tz, validate_tz_name,
};

/// Log records and trace spans share one process-relative clock. A microsecond
/// is the unit, not a promise that every pair of samples is distinct.
#[unsafe(no_mangle)]
pub extern "C" fn rt_monotonic_micros() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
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
    use crate::batteries_sys::wire_sys::fs_error_code;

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

    pub(super) fn detect_system_tz() -> String {
        if let Ok(tz_env) = std::env::var("TZ")
            && let Some(valid) = normalize_tz_env_value(&tz_env)
        {
            return valid.to_owned();
        }
        if let Ok(target) = fs::read_link("/etc/localtime")
            && let Some(target_s) = target.to_str()
            && let Some(extracted) = extract_zoneinfo_tz(target_s)
        {
            return extracted.to_owned();
        }
        if let Ok(canon) = fs::canonicalize("/etc/localtime")
            && let Some(canon_s) = canon.to_str()
            && let Some(extracted) = extract_zoneinfo_tz(canon_s)
        {
            return extracted.to_owned();
        }
        if let Ok(tz_file) = fs::read_to_string("/etc/timezone")
            && let Some(valid) = normalize_tz_env_value(&tz_file)
        {
            return valid.to_owned();
        }
        "UTC".to_owned()
    }

    pub(super) fn read_tzif_file(validated_tz_name: &str) -> Result<Vec<u8>, (u8, String)> {
        let full_path = format!("/usr/share/zoneinfo/{validated_tz_name}");
        fs::read(&full_path).map_err(|e| (fs_error_code(e.kind(), e.raw_os_error()), e.to_string()))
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

    pub(super) fn detect_system_tz() -> String {
        "UTC".to_owned()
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
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_datetime_and_tz_validation
pub unsafe extern "C" fn rt_datetime_now_utc() -> *mut ObjHeader {
    let (sec, nsec) = os_impl::now_utc_parts();
    let encoded = encode_utc_timestamp(sec, nsec);
    alloc_u8_array_handle(&encoded)
}

buffer_export! {
    /// Detect the system IANA timezone.
    fn rt_datetime_system_tz() -> *mut ObjHeader => system_tz;
}

fn system_tz() -> *mut ObjHeader {
    let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
    alloc_ok_wire(os_impl::detect_system_tz().as_bytes())
}

buffer_export! {
    /// Load a validated IANA timezone file.
    fn rt_datetime_read_tzif(tz_name: input) -> *mut ObjHeader => read_tzif;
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
