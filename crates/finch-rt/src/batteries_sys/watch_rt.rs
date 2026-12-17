//! Native OS filesystem watcher runtime (`rt_batt_watch_poll`) using macOS
//! `kqueue` + `EVFILT_VNODE` + `O_EVTONLY` with directory snapshot diffing.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use std::collections::BTreeSet;

use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, WATCH_KIND_ATTRIB, WATCH_KIND_CREATED, WATCH_KIND_MODIFIED,
    WATCH_KIND_REMOVED, WATCH_KIND_RENAMED, WatchEventRecord, alloc_err_wire,
    alloc_u8_array_handle, encode_watch_events_wire, parse_watch_paths_wire, read_bytes_handle,
};

/// macOS `NOTE_*` vnode filter flag constants (stable Darwin ABI).
pub(crate) const VNODE_NOTE_DELETE: u32 = 0x0000_0001;
pub(crate) const VNODE_NOTE_WRITE: u32 = 0x0000_0002;
pub(crate) const VNODE_NOTE_EXTEND: u32 = 0x0000_0004;
pub(crate) const VNODE_NOTE_ATTRIB: u32 = 0x0000_0008;
#[cfg_attr(any(miri, kani, not(target_os = "macos")), allow(dead_code))]
pub(crate) const VNODE_NOTE_LINK: u32 = 0x0000_0010;
pub(crate) const VNODE_NOTE_RENAME: u32 = 0x0000_0020;

#[cfg_attr(any(miri, kani, not(target_os = "macos")), allow(dead_code))]
pub(crate) const VNODE_WATCH_FFLAGS: u32 = VNODE_NOTE_WRITE
    | VNODE_NOTE_EXTEND
    | VNODE_NOTE_DELETE
    | VNODE_NOTE_RENAME
    | VNODE_NOTE_ATTRIB
    | VNODE_NOTE_LINK;

/// Pure converter clamping `timeout_ms` to non-negative `(tv_sec, tv_nsec)`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const fn clamp_timeout_ms_to_timespec(timeout_ms: i64) -> (i64, i64) {
    if timeout_ms <= 0 {
        return (0, 0);
    }
    let secs = timeout_ms / 1_000;
    let rem_ms = timeout_ms % 1_000;
    (secs, rem_ms * 1_000_000)
}

/// Pure classifier mapping `EVFILT_VNODE` `fflags` to a Finch watch event kind.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const fn classify_vnode_fflags(fflags: u32) -> u8 {
    if (fflags & VNODE_NOTE_DELETE) != 0 {
        WATCH_KIND_REMOVED
    } else if (fflags & VNODE_NOTE_RENAME) != 0 {
        WATCH_KIND_RENAMED
    } else if (fflags & (VNODE_NOTE_WRITE | VNODE_NOTE_EXTEND)) != 0 {
        WATCH_KIND_MODIFIED
    } else if (fflags & VNODE_NOTE_ATTRIB) != 0 {
        WATCH_KIND_ATTRIB
    } else {
        WATCH_KIND_MODIFIED
    }
}

/// Joins a directory path and child entry name cleanly without double slashes.
pub(crate) fn join_dir_child(dir_path: &str, child_name: &str) -> String {
    if dir_path.ends_with('/') {
        format!("{dir_path}{child_name}")
    } else {
        format!("{dir_path}/{child_name}")
    }
}

/// Pure directory snapshot differ emitting deterministic created & removed
/// child events when a watched directory reports `EVFILT_VNODE` mutations.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn diff_dir_snapshots(
    dir_path: &str,
    before: &BTreeSet<String>,
    after: &BTreeSet<String>,
    raw_fflags: u32,
) -> Vec<WatchEventRecord> {
    let mut out = Vec::new();
    for created in after.difference(before) {
        out.push(WatchEventRecord {
            kind: WATCH_KIND_CREATED,
            raw_fflags,
            path: join_dir_child(dir_path, created),
        });
    }
    for removed in before.difference(after) {
        out.push(WatchEventRecord {
            kind: WATCH_KIND_REMOVED,
            raw_fflags,
            path: join_dir_child(dir_path, removed),
        });
    }
    out
}

#[cfg(all(target_os = "macos", not(any(miri, kani))))]
mod os_impl {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::CString;
    use std::fs;
    use std::io;
    use std::time::{Duration, Instant};

    use super::*;

    /// macOS `O_EVTONLY` (`0x8000`) opens a vnode solely for event notifications
    /// without preventing unmounts or requiring read/write permissions.
    const O_EVTONLY_MACOS: libc::c_int = 0x8000;

    /// RAII file descriptor guard guaranteeing every opened fd is closed once.
    struct OwnedFd(libc::c_int);

    impl OwnedFd {
        fn open_evtonly(path: &str) -> Result<Self, io::Error> {
            let cpath = CString::new(path)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
            // SAFETY: `cpath` is a valid NUL-terminated C string; `open` with `O_EVTONLY | O_CLOEXEC`
            // takes no mode argument and returns `-1` on failure.
            // KANI: proof_batt_sys_watch_wire_and_diff
            let fd = unsafe { libc::open(cpath.as_ptr(), O_EVTONLY_MACOS | libc::O_CLOEXEC) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(fd))
            }
        }

        fn new_kqueue() -> Result<Self, io::Error> {
            // SAFETY: `kqueue()` takes no arguments and returns a new fd or `-1` on failure.
            // KANI: proof_batt_sys_watch_wire_and_diff
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(fd))
            }
        }

        const fn raw(&self) -> libc::c_int {
            self.0
        }
    }

    impl Drop for OwnedFd {
        fn drop(&mut self) {
            if self.0 >= 0 {
                // SAFETY: `self.0` is a valid uniquely owned file descriptor.
                // KANI: proof_batt_sys_watch_wire_and_diff
                unsafe {
                    let _ = libc::close(self.0);
                }
                self.0 = -1;
            }
        }
    }

    struct WatchedEntry {
        fd: OwnedFd,
        path: String,
        dir_snapshot: Option<BTreeSet<String>>,
    }

    fn snapshot_dir_entries(dir_path: &str) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        if let Ok(rd) = fs::read_dir(dir_path) {
            for item in rd.flatten() {
                if let Some(name) = item.file_name().to_str() {
                    names.insert(name.to_owned());
                }
            }
        }
        names
    }

    pub(super) fn poll_watch_paths(
        paths: &[String],
        timeout_ms: i64,
    ) -> Result<Vec<WatchEventRecord>, (u8, String)> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let kq =
            OwnedFd::new_kqueue().map_err(|e| (FS_ERR_OTHER, format!("kqueue failed: {e}")))?;

        let mut watched_by_fd: BTreeMap<libc::c_int, WatchedEntry> = BTreeMap::new();
        let mut opened_paths: BTreeSet<String> = BTreeSet::new();

        for path in paths {
            if !opened_paths.insert(path.clone()) {
                continue;
            }
            let meta = fs::metadata(path).map_err(|e| {
                (
                    crate::batteries_sys::wire_sys::fs_error_code(e.kind(), e.raw_os_error()),
                    format!("watch path `{path}`: {e}"),
                )
            })?;
            let is_dir = meta.is_dir();
            let dir_snapshot = if is_dir {
                Some(snapshot_dir_entries(path))
            } else {
                None
            };
            let fd = OwnedFd::open_evtonly(path).map_err(|e| {
                (
                    crate::batteries_sys::wire_sys::fs_error_code(e.kind(), e.raw_os_error()),
                    format!("open O_EVTONLY `{path}`: {e}"),
                )
            })?;
            let raw_fd = fd.raw();

            if let Some(ref snapshot) = dir_snapshot {
                // Also watch direct children so file modifications inside the watched dir fire.
                for child_name in snapshot {
                    let child_path = join_dir_child(path, child_name);
                    if !opened_paths.insert(child_path.clone()) {
                        continue;
                    }
                    if let Ok(child_fd) = OwnedFd::open_evtonly(&child_path) {
                        let c_raw = child_fd.raw();
                        watched_by_fd.insert(
                            c_raw,
                            WatchedEntry {
                                fd: child_fd,
                                path: child_path,
                                dir_snapshot: None,
                            },
                        );
                    }
                }
            }

            watched_by_fd.insert(
                raw_fd,
                WatchedEntry {
                    fd,
                    path: path.clone(),
                    dir_snapshot,
                },
            );
        }

        let mut changes: Vec<libc::kevent> = Vec::with_capacity(watched_by_fd.len());
        for (&raw_fd, entry) in &watched_by_fd {
            debug_assert_eq!(entry.fd.raw(), raw_fd);
            changes.push(libc::kevent {
                ident: raw_fd as usize,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
                fflags: VNODE_WATCH_FFLAGS,
                data: 0,
                udata: core::ptr::null_mut(),
            });
        }

        let max_events = changes.len().clamp(16, 1024);
        // SAFETY: `libc::kevent` is a C POD struct valid when zero-initialized.
        // KANI: proof_batt_sys_watch_wire_and_diff
        let zero_ev: libc::kevent = unsafe { core::mem::zeroed() };
        let mut out_events: Vec<libc::kevent> = vec![zero_ev; max_events];

        let total_ms = timeout_ms.max(0) as u64;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(total_ms))
            .unwrap_or_else(Instant::now);

        let mut first_call = true;
        let nev: libc::c_int = loop {
            let rem_ms = if first_call {
                timeout_ms.max(0)
            } else {
                let rem = deadline.saturating_duration_since(Instant::now());
                i64::try_from(rem.as_millis()).unwrap_or(i64::MAX)
            };
            let (tv_sec, tv_nsec) = clamp_timeout_ms_to_timespec(rem_ms);
            let ts = libc::timespec {
                tv_sec: tv_sec as libc::time_t,
                tv_nsec: tv_nsec as libc::c_long,
            };

            let (ch_ptr, ch_len) = if first_call {
                let n = libc::c_int::try_from(changes.len()).unwrap_or(libc::c_int::MAX);
                (changes.as_ptr(), n)
            } else {
                (core::ptr::null(), 0)
            };
            first_call = false;

            let ev_cap = libc::c_int::try_from(out_events.len()).unwrap_or(1024);
            // SAFETY: `kq` is a valid kqueue fd; `ch_ptr`/`ch_len`, `out_events`, and `&ts`
            // are valid pointers for the duration of `kevent`.
            // KANI: proof_batt_sys_watch_wire_and_diff
            let rc = unsafe {
                libc::kevent(
                    kq.raw(),
                    ch_ptr,
                    ch_len,
                    out_events.as_mut_ptr(),
                    ev_cap,
                    &ts,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err((FS_ERR_OTHER, format!("kevent failed: {err}")));
            }
            break rc;
        };

        let mut results: Vec<WatchEventRecord> = Vec::new();
        let mut seen: BTreeSet<(u8, String)> = BTreeSet::new();

        let count = usize::try_from(nev).unwrap_or(0);
        for ev in out_events.iter().take(count) {
            if (ev.flags & libc::EV_ERROR) != 0 {
                continue;
            }
            let raw_fd = ev.ident as libc::c_int;
            let fflags = ev.fflags;
            let Some(entry) = watched_by_fd.get(&raw_fd) else {
                continue;
            };
            if let Some(ref before) = entry.dir_snapshot {
                let after = snapshot_dir_entries(&entry.path);
                let diff = diff_dir_snapshots(&entry.path, before, &after, fflags);
                if !diff.is_empty() {
                    for rec in diff {
                        if seen.insert((rec.kind, rec.path.clone())) {
                            results.push(rec);
                        }
                    }
                    continue;
                }
            }
            let kind = classify_vnode_fflags(fflags);
            if seen.insert((kind, entry.path.clone())) {
                results.push(WatchEventRecord {
                    kind,
                    raw_fflags: fflags,
                    path: entry.path.clone(),
                });
            }
        }

        // All `OwnedFd`s in `watched_by_fd` and `kq` are closed cleanly on drop.
        Ok(results)
    }
}

#[cfg(all(target_os = "linux", not(any(miri, kani))))]
mod os_impl {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::CString;
    use std::io;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::batteries_sys::wire_sys::fs_error_code;
    use crate::sched::uring_fs;

    const INOTIFY_WATCH_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_MOVE_SELF;

    const fn classify_inotify_mask(mask: u32) -> u8 {
        if (mask & (libc::IN_DELETE | libc::IN_DELETE_SELF)) != 0 {
            WATCH_KIND_REMOVED
        } else if (mask & (libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_MOVE_SELF)) != 0 {
            WATCH_KIND_RENAMED
        } else if (mask & libc::IN_CREATE) != 0 {
            WATCH_KIND_CREATED
        } else if (mask & libc::IN_MODIFY) != 0 {
            WATCH_KIND_MODIFIED
        } else if (mask & libc::IN_ATTRIB) != 0 {
            WATCH_KIND_ATTRIB
        } else {
            WATCH_KIND_MODIFIED
        }
    }

    /// RAII file descriptor guard guaranteeing the `inotify` fd is closed once.
    struct OwnedFd(libc::c_int);

    impl OwnedFd {
        fn new_inotify() -> Result<Self, io::Error> {
            // SAFETY: `inotify_init1` takes valid flag bits and returns a new fd or `-1`.
            // KANI: proof_batt_sys_watch_wire_and_diff
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(fd))
            }
        }

        const fn raw(&self) -> libc::c_int {
            self.0
        }
    }

    impl Drop for OwnedFd {
        fn drop(&mut self) {
            if self.0 >= 0 {
                if uring_fs::is_available() {
                    let _ = uring_fs::close_fd(self.0);
                } else {
                    // SAFETY: `self.0` is a valid uniquely owned file descriptor.
                    // KANI: proof_batt_sys_watch_wire_and_diff
                    unsafe {
                        let _ = libc::close(self.0);
                    }
                }
                self.0 = -1;
            }
        }
    }

    fn parse_inotify_events(
        bytes: &[u8],
        watched_by_wd: &BTreeMap<libc::c_int, String>,
    ) -> Vec<WatchEventRecord> {
        const HDR_LEN: usize = core::mem::size_of::<libc::inotify_event>();
        let mut results = Vec::new();
        let mut seen: BTreeSet<(u8, String)> = BTreeSet::new();
        let mut offset = 0usize;

        while let Some(end_hdr) = offset.checked_add(HDR_LEN) {
            let Some(hdr) = bytes.get(offset..end_hdr) else {
                break;
            };
            let (Some(wd_b), Some(mask_b), Some(len_b)) = (
                hdr.get(0..4).and_then(|s| <[u8; 4]>::try_from(s).ok()),
                hdr.get(4..8).and_then(|s| <[u8; 4]>::try_from(s).ok()),
                hdr.get(12..16).and_then(|s| <[u8; 4]>::try_from(s).ok()),
            ) else {
                break;
            };
            let wd = i32::from_ne_bytes(wd_b);
            let mask = u32::from_ne_bytes(mask_b);
            let name_len = u32::from_ne_bytes(len_b) as usize;

            let Some(next_offset) = end_hdr.checked_add(name_len) else {
                break;
            };
            let Some(name_raw) = bytes.get(end_hdr..next_offset) else {
                break;
            };
            offset = next_offset;

            if (mask & INOTIFY_WATCH_MASK) == 0 {
                continue;
            }
            let Some(base_path) = watched_by_wd.get(&wd) else {
                continue;
            };
            let trimmed_name = match name_raw.iter().position(|&b| b == 0) {
                Some(nul) => name_raw.get(..nul).unwrap_or(&[]),
                None => name_raw,
            };
            let full_path = if trimmed_name.is_empty() {
                base_path.clone()
            } else {
                let child = String::from_utf8_lossy(trimmed_name);
                join_dir_child(base_path, &child)
            };
            let kind = classify_inotify_mask(mask);
            if seen.insert((kind, full_path.clone())) {
                results.push(WatchEventRecord {
                    kind,
                    raw_fflags: mask,
                    path: full_path,
                });
            }
        }
        results
    }

    pub(super) fn poll_watch_paths(
        paths: &[String],
        timeout_ms: i64,
    ) -> Result<Vec<WatchEventRecord>, (u8, String)> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let inotify = OwnedFd::new_inotify()
            .map_err(|e| (FS_ERR_OTHER, format!("inotify_init1 failed: {e}")))?;

        let mut watched_by_wd: BTreeMap<libc::c_int, String> = BTreeMap::new();
        let mut added_paths: BTreeSet<String> = BTreeSet::new();

        for path in paths {
            if !added_paths.insert(path.clone()) {
                continue;
            }
            let cpath = CString::new(path.as_str()).map_err(|_| {
                (
                    FS_ERR_INVALID_INPUT,
                    format!("watch path `{path}` contains NUL"),
                )
            })?;
            // SAFETY: `inotify` is a valid inotify fd and `cpath` is a NUL-terminated path.
            // KANI: proof_batt_sys_watch_wire_and_diff
            let wd = unsafe {
                libc::inotify_add_watch(inotify.raw(), cpath.as_ptr(), INOTIFY_WATCH_MASK)
            };
            if wd < 0 {
                let err = io::Error::last_os_error();
                return Err((
                    fs_error_code(err.kind(), err.raw_os_error()),
                    format!("inotify_add_watch `{path}`: {err}"),
                ));
            }
            watched_by_wd.insert(wd, path.clone());
        }

        let total_ms = u64::try_from(timeout_ms.max(0)).unwrap_or(0);
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(total_ms))
            .unwrap_or_else(Instant::now);

        let mut buf = vec![0u8; 4096];
        let mut first = true;
        let bytes_read = loop {
            let rem_ms = if first {
                total_ms
            } else {
                let rem = deadline.saturating_duration_since(Instant::now());
                u64::try_from(rem.as_millis()).unwrap_or(u64::MAX)
            };
            if !first && rem_ms == 0 {
                return Ok(Vec::new());
            }
            first = false;

            match uring_fs::read_with_timeout(inotify.raw(), &mut buf, rem_ms) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(Vec::new()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // `IN_NONBLOCK` causes `IORING_OP_READ` to return `EAGAIN` immediately
                    // when no events are queued; wait up to remaining deadline via `poll`.
                    let wait_ms = if rem_ms == 0 {
                        return Ok(Vec::new());
                    } else {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        let ms = u64::try_from(rem.as_millis()).unwrap_or(u64::MAX);
                        if ms == 0 {
                            return Ok(Vec::new());
                        }
                        libc::c_int::try_from(ms).unwrap_or(libc::c_int::MAX)
                    };
                    let mut pfd = libc::pollfd {
                        fd: inotify.raw(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` is a valid 1-element `pollfd` array for a live inotify fd.
                    // KANI: proof_batt_sys_watch_wire_and_diff
                    let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                    if prc == 0 {
                        return Ok(Vec::new());
                    }
                    if prc < 0 {
                        let perr = io::Error::last_os_error();
                        if perr.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err((FS_ERR_OTHER, format!("inotify poll failed: {perr}")));
                    }
                }
                Err(e) => return Err((FS_ERR_OTHER, format!("inotify read failed: {e}"))),
            }
        };

        let slice = buf.get(..bytes_read).unwrap_or(&[]);
        Ok(parse_inotify_events(slice, &watched_by_wd))
    }
}

#[cfg(all(
    not(any(target_os = "macos", target_os = "linux")),
    not(any(miri, kani))
))]
mod os_impl {
    use std::thread;
    use std::time::Duration;

    use super::*;

    pub(super) fn poll_watch_paths(
        _paths: &[String],
        timeout_ms: i64,
    ) -> Result<Vec<WatchEventRecord>, (u8, String)> {
        if timeout_ms > 0 {
            let sleep_ms = u64::try_from(timeout_ms).unwrap_or(0).min(100);
            thread::sleep(Duration::from_millis(sleep_ms));
        }
        Ok(Vec::new())
    }
}

#[cfg(any(miri, kani))]
mod os_impl {
    use super::*;

    pub(super) fn poll_watch_paths(
        paths: &[String],
        timeout_ms: i64,
    ) -> Result<Vec<WatchEventRecord>, (u8, String)> {
        let _ = clamp_timeout_ms_to_timespec(timeout_ms);
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        Err((
            FS_ERR_OTHER,
            "watch kqueue syscall unavailable under Miri/Kani".to_owned(),
        ))
    }
}

/// Polls filesystem watch notifications on `paths_wire` for up to `timeout_ms` ms.
///
/// # Safety
/// `paths_wire` must be null or a valid live Finch `[UInt8]` `ObjHeader` handle.
#[unsafe(no_mangle)]
// KANI: proof_batt_sys_watch_wire_and_diff
pub unsafe extern "C" fn rt_batt_watch_poll(
    paths_wire: *const ObjHeader,
    timeout_ms: i64,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `paths_wire` is null or a valid live `[UInt8]` handle.
    // KANI: proof_batt_sys_watch_wire_and_diff
    let wire_bytes = unsafe { read_bytes_handle(paths_wire) };
    let paths = match parse_watch_paths_wire(&wire_bytes) {
        Ok(p) => p,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let result = {
        let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
        os_impl::poll_watch_paths(&paths, timeout_ms)
    };
    match result {
        Ok(events) => match encode_watch_events_wire(&events) {
            Ok(encoded) => alloc_u8_array_handle(&encoded),
            Err(msg) => alloc_err_wire(FS_ERR_OTHER, msg),
        },
        Err((code, msg)) => alloc_err_wire(code, &msg),
    }
}
