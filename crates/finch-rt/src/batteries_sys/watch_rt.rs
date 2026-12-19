//! One-shot and scoped subscriptions for macOS kqueue and Linux inotify.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use crate::batteries::input::{Input, buffer_export};
use std::collections::BTreeSet;

use finch_abi::ObjHeader;

use crate::batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, FS_ERR_OTHER, WATCH_KIND_ATTRIB, WATCH_KIND_CREATED, WATCH_KIND_MODIFIED,
    WATCH_KIND_REMOVED, WATCH_KIND_RENAMED, WatchEventRecord, alloc_err_wire,
    alloc_u8_array_handle, encode_watch_events_wire, parse_watch_paths_wire,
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
#[cfg_attr(any(miri, kani, not(target_os = "macos")), allow(dead_code))]
pub(crate) const fn clamp_timeout_ms_to_timespec(timeout_ms: i64) -> (i64, i64) {
    if timeout_ms <= 0 {
        return (0, 0);
    }
    let secs = timeout_ms / 1_000;
    let rem_ms = timeout_ms % 1_000;
    (secs, rem_ms * 1_000_000)
}

/// Pure classifier mapping `EVFILT_VNODE` `fflags` to a Finch watch event kind.
#[cfg_attr(any(miri, kani, not(target_os = "macos")), allow(dead_code))]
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
#[cfg_attr(any(miri, kani, not(target_os = "macos")), allow(dead_code))]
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

/// Keep storage bounded. Once any change was lost, partial results can no
/// longer describe the directory. A single rescan marker replaces the batch.
pub(crate) const fn requires_rescan(
    distinct: usize,
    capacity: usize,
    duplicate: bool,
    lost: bool,
) -> bool {
    lost || (!duplicate && distinct >= capacity)
}

#[cfg_attr(any(miri, kani), allow(dead_code))]
struct Batch {
    capacity: usize,
    paths: BTreeSet<(u8, String)>,
    records: Vec<WatchEventRecord>,
    lost: bool,
}

#[cfg_attr(any(miri, kani), allow(dead_code))]
impl Batch {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            paths: BTreeSet::new(),
            records: Vec::new(),
            lost: false,
        }
    }

    fn push(&mut self, kind: u8, path: String, flags: u32) {
        if self.lost {
            return;
        }
        let duplicate = !self.paths.insert((kind, path.clone()));
        if requires_rescan(
            self.records.len(),
            self.capacity,
            duplicate,
            kind == WATCH_KIND_RESCAN,
        ) {
            self.lost = true;
            self.records.clear();
            self.records.push(WatchEventRecord {
                kind: WATCH_KIND_RESCAN,
                path: String::new(),
                raw_fflags: flags,
            });
        } else if !duplicate {
            self.records.push(WatchEventRecord {
                kind,
                raw_fflags: flags,
                path,
            });
        }
    }

    fn rescan(&mut self, flags: u32) {
        self.push(WATCH_KIND_RESCAN, String::new(), flags);
    }
}

#[cfg(all(target_os = "macos", not(any(miri, kani))))]
mod macos;
#[cfg(all(target_os = "macos", not(any(miri, kani))))]
use macos::Backend;

#[cfg(all(target_os = "linux", not(any(miri, kani))))]
mod linux;
#[cfg(all(target_os = "linux", not(any(miri, kani))))]
use linux::Backend;

#[cfg(any(miri, kani, not(any(target_os = "macos", target_os = "linux"))))]
struct Backend;
#[cfg(any(miri, kani, not(any(target_os = "macos", target_os = "linux"))))]
impl Backend {
    fn open(_: &[String]) -> io::Result<Self> {
        Err(io::Error::other("native file notifications unavailable"))
    }
    fn wait(&mut self, _: u16, _: &mut Batch) -> io::Result<()> {
        Err(io::Error::other("native file notifications unavailable"))
    }
}

use crate::batteries_sys::wire_sys::{WATCH_KIND_RESCAN, fs_error_code};
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_CAPACITY: usize = 1024;
const MAX_CAPACITY: i64 = 65536;
const WAIT_SLICE: u16 = 10;

struct Subscription {
    backend: Mutex<Backend>,
    capacity: usize,
    closed: AtomicBool,
}

impl Subscription {
    fn open(paths: &[String], capacity: i64) -> io::Result<Self> {
        if paths.is_empty() || !(1..=MAX_CAPACITY).contains(&capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected at least one path and a capacity between 1 and 65536",
            ));
        }
        Self::check_cancel()?;
        let backend = Mutex::new(Backend::open(paths)?);
        Ok(Self {
            backend,
            capacity: capacity as usize,
            closed: AtomicBool::new(false),
        })
    }

    fn check_cancel() -> io::Result<()> {
        if crate::scope::deadline::expired() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if crate::sched::current_task().is_some_and(|t| t.park.is_cancel_active()) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "watch cancelled",
            ));
        }
        Ok(())
    }

    fn poll(&self, timeout_ms: i64) -> io::Result<Vec<WatchEventRecord>> {
        let mut backend = self
            .backend
            .try_lock()
            .map_err(|_| io::Error::other("watch already being read"))?;
        let limit = Duration::from_millis(timeout_ms.max(0) as u64);
        let started = Instant::now();
        let mut batch = Batch::new(self.capacity);
        loop {
            Self::check_cancel()?;
            if self.closed.load(Ordering::Acquire) {
                return Err(io::Error::other("closed watch"));
            }
            let remaining = limit.saturating_sub(started.elapsed());
            let mut wait = remaining
                .as_nanos()
                .div_ceil(1_000_000)
                .min(WAIT_SLICE as u128) as u16;
            if let Some(remaining) = crate::scope::deadline::remaining_millis() {
                wait = wait.min(remaining.clamp(0, i64::from(WAIT_SLICE)) as u16);
            }
            match backend.wait(wait, &mut batch) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            if !batch.records.is_empty() || started.elapsed() >= limit {
                return Ok(batch.records);
            }
        }
    }
}

static LIVE: Mutex<BTreeMap<i64, Arc<Subscription>>> = Mutex::new(BTreeMap::new());

fn register(paths: &[String], capacity: i64) -> io::Result<i64> {
    static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    let watch = Arc::new(Subscription::open(paths, capacity)?);
    let id = NEXT
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| io::Error::other("watch handle limit"))?;
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, watch);
    Ok(id)
}

fn get(id: i64) -> io::Result<Arc<Subscription>> {
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
        .ok_or_else(|| io::Error::other("closed watch"))
}

fn encode_result(result: io::Result<Vec<WatchEventRecord>>) -> *mut ObjHeader {
    match result {
        Ok(events) => match encode_watch_events_wire(&events) {
            Ok(encoded) => alloc_u8_array_handle(&encoded),
            Err(msg) => alloc_err_wire(FS_ERR_OTHER, msg),
        },
        Err(error) => fs_error(error),
    }
}

fn fs_error(error: io::Error) -> *mut ObjHeader {
    alloc_err_wire(
        fs_error_code(error.kind(), error.raw_os_error()),
        &error.to_string(),
    )
}

buffer_export! {
    /// One-shot notification, including the historical empty-path no-op.
    fn rt_watch_poll(paths_wire: input, timeout_ms: i64) -> *mut ObjHeader => watch_poll;
}
fn watch_poll(paths_wire: Input<'_>, timeout_ms: i64) -> *mut ObjHeader {
    let paths = match parse_watch_paths_wire(paths_wire.bytes()) {
        Ok(paths) if paths.is_empty() => return encode_result(Ok(Vec::new())),
        Ok(paths) => paths,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let result = {
        let _guard = crate::sched::worker::WorkerForeignGuard::enter();
        Subscription::open(&paths, DEFAULT_CAPACITY as i64).and_then(|watch| watch.poll(timeout_ms))
    };
    encode_result(result)
}

buffer_export! {
    fn rt_watch_open(paths_wire: input, capacity: i64) -> *mut ObjHeader => watch_open;
}
fn watch_open(paths_wire: Input<'_>, capacity: i64) -> *mut ObjHeader {
    let paths = match parse_watch_paths_wire(paths_wire.bytes()) {
        Ok(paths) => paths,
        Err(msg) => return alloc_err_wire(FS_ERR_INVALID_INPUT, msg),
    };
    let result = {
        let _guard = crate::sched::worker::WorkerForeignGuard::enter();
        register(&paths, capacity)
    };
    match result {
        Ok(id) => {
            let mut wire = [1u8; 9];
            wire[1..].copy_from_slice(&id.to_be_bytes());
            alloc_u8_array_handle(&wire)
        }
        Err(error) => fs_error(error),
    }
}

buffer_export! {
    fn rt_watch_read(id: i64, timeout_ms: i64) -> *mut ObjHeader => watch_read;
}
fn watch_read(id: i64, timeout_ms: i64) -> *mut ObjHeader {
    let result = {
        let _guard = crate::sched::worker::WorkerForeignGuard::enter();
        get(id).and_then(|watch| watch.poll(timeout_ms))
    };
    encode_result(result)
}

buffer_export! {
    fn rt_watch_close(id: i64) -> i64 => watch_close;
}
fn watch_close(id: i64) -> i64 {
    let subscription = LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    if let Some(watch) = subscription {
        watch.closed.store(true, Ordering::Release);
        // Closing a directory can release thousands of descriptors.
        super::dispose::defer(move || drop(watch));
    }
    0
}

#[cfg(all(test, not(any(kani, miri))))]
mod tests {
    use super::*;
    use std::{fs, thread};
    use tempfile::tempdir;

    fn seen(events: &[WatchEventRecord], kind: u8, suffix: &str) -> bool {
        events
            .iter()
            .any(|event| event.kind == kind && event.path.ends_with(suffix))
    }

    #[test]
    fn changes_between_reads_and_new_file_watches() {
        let temp = tempdir().unwrap();
        let name = temp.path().join("one");
        let watch = Subscription::open(&[temp.path().to_str().unwrap().into()], 512).unwrap();
        assert!(watch.poll(0).unwrap().is_empty());
        fs::write(&name, "first").unwrap();
        let first = watch.poll(1500).unwrap();
        assert!(seen(&first, WATCH_KIND_CREATED, "/one"), "{first:?}");
        fs::write(&name, "second").unwrap();
        let second = watch.poll(1500).unwrap();
        assert!(seen(&second, WATCH_KIND_MODIFIED, "/one"), "{second:?}");
        let single = Subscription::open(&[name.to_str().unwrap().into()], 64).unwrap();
        fs::rename(&name, temp.path().join("two")).unwrap();
        assert!(seen(
            &single.poll(1500).unwrap(),
            WATCH_KIND_RENAMED,
            "/one"
        ));
        // The file descriptor and the directory snapshot can both report
        // the same removal. Deduplicating it must preserve the event.
        let remove = Subscription::open(&[temp.path().to_str().unwrap().into()], 64).unwrap();
        fs::remove_file(temp.path().join("two")).unwrap();
        let deleted = remove.poll(1500).unwrap();
        assert!(seen(&deleted, WATCH_KIND_REMOVED, "/two"), "{deleted:?}");
    }

    #[test]
    fn loss_is_one_rescan_not_a_partial_batch() {
        let mut batch = Batch::new(1);
        batch.push(WATCH_KIND_MODIFIED, "a".into(), 1);
        batch.push(WATCH_KIND_MODIFIED, "a".into(), 2);
        assert_eq!(batch.records.len(), 1);
        assert!(!batch.lost);
        batch.push(WATCH_KIND_CREATED, "b".into(), 3);
        batch.push(WATCH_KIND_CREATED, "c".into(), 4);
        assert_eq!(batch.records.len(), 1);
        assert_eq!(batch.records[0].kind, WATCH_KIND_RESCAN);
        let temp = tempdir().unwrap();
        let watch = Subscription::open(&[temp.path().to_str().unwrap().into()], 1).unwrap();
        fs::write(temp.path().join("one"), "a").unwrap();
        fs::write(temp.path().join("two"), "b").unwrap();
        let events = watch.poll(1500).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, WATCH_KIND_RESCAN);
    }

    #[test]
    fn a_waiting_reader_observes_close_and_a_stale_id_never_reopens() {
        let temp = tempdir().unwrap();
        let paths = [temp.path().to_string_lossy().into_owned()];
        let id = register(&paths, 8).unwrap();
        let watch = get(id).unwrap();
        let weak = Arc::downgrade(&watch);
        let waiter = thread::spawn(move || watch.poll(20000));
        thread::sleep(Duration::from_millis(35));
        let started = Instant::now();
        watch_close(id);
        watch_close(id);
        assert!(waiter.join().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(get(id).is_err() && weak.upgrade().is_none());
        let next = register(&paths, 8).unwrap();
        assert_ne!(id, next);
        watch_close(next);
    }

    #[test]
    fn cancellation_interrupts_long_native_subscription_wait() {
        use crate::sched::sysmon::RuntimeConfig;
        use crate::sched::task::TaskTerminal;
        use crate::sched::worker::{Runtime, WorkerForeignGuard};
        let temp = tempdir().unwrap();
        let paths = [temp.path().to_string_lossy().into_owned()];
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 1,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let child = runtime
            .spawn(move || {
                let _guard = WorkerForeignGuard::enter();
                let id = register(&paths, 8).unwrap();
                tx.send(id).unwrap();
                let err = get(id).unwrap().poll(20000).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::Interrupted);
                watch_close(id);
            })
            .unwrap();
        let id = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        runtime.cancel(&child, 0);
        assert_eq!(child.join_blocking(), TaskTerminal::Completed);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(get(id).is_err());
        runtime.shutdown();
    }
}
