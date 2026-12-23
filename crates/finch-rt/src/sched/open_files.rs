//! Raise this program's limit for open files when it starts.
//!
//! Many systems start programs with a soft limit of 256 or 1024, because old
//! programs that call `select` can't handle larger descriptors. A process may
//! raise its own soft limit up to the hard limit. The runtime does this once,
//! before it starts any thread. If the system refuses, the program keeps its limit.
//!
//! Child processes get the old limit back, because they can be such old programs.
//! A program that changes its limit itself, for example through a Rust library,
//! passes that limit to its children, as in any other language.

#[cfg(not(any(miri, kani)))]
use std::sync::OnceLock;

use rustix::process::Rlimit;

/// Some libraries try every possible descriptor, for example to close them. With
/// the largest hard limits, over a billion, that takes minutes. A million is the
/// usual highest value on Linux, and enough for a million connections.
const MOST: u64 = 1 << 20;

/// The change that this program made to its limit at the start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Raised {
    pub(crate) before: Option<u64>,
    pub(crate) after: Rlimit,
}

impl Raised {
    /// The limit for a child process. `None` leaves the limit of this process: if it
    /// is no longer the one from the start, somebody has chosen it on purpose.
    pub(crate) fn for_child(self, now: Rlimit) -> Option<Rlimit> {
        (now == self.after).then_some(Rlimit {
            current: self.before,
            maximum: now.maximum,
        })
    }
}

/// The new soft limit, or `None` to leave it alone. `None` as an argument means no
/// limit. One less than the ceiling tells our value from one that somebody set to
/// the hard limit later. Go does the same.
pub(crate) fn raised_soft_limit(limit: Rlimit, system: Option<u64>) -> Option<u64> {
    let ceiling = [limit.maximum, system]
        .into_iter()
        .flatten()
        .fold(MOST, u64::min);
    let target = ceiling.checked_sub(1)?;
    (limit.current? < target).then_some(target)
}

/// Read a system setting of type `int`. The caller passes `sysctlbyname`, and the
/// proof a function without a system behind it.
///
/// # Safety
/// `read` may use the name, the output and its size only during the call. It must
/// write no more bytes to the output than the size says.
// SAFETY: Only `system_limit` and the proof supply this function.
// KANI: proof_open_files_system_setting
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) unsafe fn system_setting(
    name: &std::ffi::CStr,
    read: unsafe extern "C" fn(
        *const libc::c_char,
        *mut libc::c_void,
        *mut libc::size_t,
        *mut libc::c_void,
        libc::size_t,
    ) -> libc::c_int,
) -> Option<u64> {
    let mut value: libc::c_int = 0;
    let mut size = size_of_val(&value);
    let output = std::ptr::from_mut(&mut value).cast();
    // SAFETY: The name ends with NUL. The output and its size are live and writable,
    // and a null pointer of length zero means that nothing is set.
    // KANI: proof_open_files_system_setting
    let code = unsafe { read(name.as_ptr(), output, &mut size, std::ptr::null_mut(), 0) };
    if code != 0 || size != size_of_val(&value) {
        return None;
    }
    u64::try_from(value).ok()
}

/// macOS often reports no hard limit and has this one instead.
#[cfg(all(target_os = "macos", not(any(miri, kani))))]
fn system_limit() -> Option<u64> {
    // SAFETY: `sysctlbyname` keeps no pointer and respects the size of the output.
    // KANI: proof_open_files_system_setting
    unsafe { system_setting(c"kern.maxfilesperproc", libc::sysctlbyname) }
}

#[cfg(all(target_os = "linux", not(any(miri, kani))))]
fn system_limit() -> Option<u64> {
    None
}

#[cfg(not(any(miri, kani)))]
static RAISED: OnceLock<Raised> = OnceLock::new();

/// Called once at the start of a program. Failure changes nothing.
#[cfg(not(any(miri, kani)))]
pub(crate) fn raise_limit() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let Some(soft) = raised_soft_limit(limit, system_limit()) else {
        return;
    };
    let wanted = Rlimit {
        current: Some(soft),
        maximum: limit.maximum,
    };
    if setrlimit(Resource::Nofile, wanted).is_ok() {
        // The system can store another value than the one it was given.
        let _ = RAISED.set(Raised {
            before: limit.current,
            after: getrlimit(Resource::Nofile),
        });
    }
}

/// The limit that a new child process has to set for itself.
#[cfg(not(any(miri, kani)))]
pub(crate) fn limit_for_child() -> Option<Rlimit> {
    let now = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    RAISED.get()?.for_child(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raised(soft: u64, hard: Option<u64>, system: Option<u64>) -> Option<u64> {
        let limit = Rlimit {
            current: Some(soft),
            maximum: hard,
        };
        raised_soft_limit(limit, system)
    }

    #[test]
    fn the_soft_limit_goes_up_to_the_lowest_ceiling() {
        assert_eq!(raised(1024, Some(524_288), None), Some(524_287));
        assert_eq!(raised(256, None, Some(92_160)), Some(92_159));
        assert_eq!(raised(256, None, None), Some(MOST - 1));
        assert_eq!(raised(1024, Some(1_073_741_816), None), Some(MOST - 1));
        assert_eq!(raised(256, Some(256), Some(92_160)), None);
        assert_eq!(raised(2_000_000, Some(4_000_000), None), None);
        assert_eq!(raised(0, Some(0), None), None);
    }
}
