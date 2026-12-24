//! Hold kqueue, root descriptors and immediate file watches across reads.
//! Directories report name changes. Their children report content changes.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use rustix::io::{FdFlags, fcntl_setfd};

use super::*;

struct Entry {
    file: File,
    parent: Option<String>,
    children: Option<BTreeSet<String>>,
}

pub(super) struct Backend {
    queue: Kqueue,
    entries: BTreeMap<String, Entry>,
    by_fd: BTreeMap<usize, String>,
}

fn names(path: &str) -> io::Result<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    for child in fs::read_dir(path)? {
        crate::batteries_sys::wire_sys::check_cancel()?;
        let name = child?.file_name().into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "non-UTF-8 filename in watched directory",
            )
        })?;
        result.insert(name);
    }
    Ok(result)
}

fn timeout(ms: u16) -> libc::timespec {
    let (tv_sec, tv_nsec) = clamp_timeout_ms_to_timespec(i64::from(ms));
    libc::timespec { tv_sec, tv_nsec }
}

impl Backend {
    pub(super) fn open(paths: &[String]) -> io::Result<Self> {
        let queue = Kqueue::new()?;
        fcntl_setfd(&queue, FdFlags::CLOEXEC)?;
        let mut watch = Self {
            queue,
            entries: BTreeMap::new(),
            by_fd: BTreeMap::new(),
        };
        // Attach explicit roots before adding implicit children. Listing
        // only starts once the directory itself can queue notifications.
        let mut dirs = Vec::new();
        for path in paths {
            if !watch.entries.contains_key(path) && watch.attach(path, None)? {
                dirs.push(path);
            }
        }
        for dir in dirs {
            watch.refresh(dir, 0, None)?;
        }
        Ok(watch)
    }

    fn attach(&mut self, path: &str, parent: Option<&str>) -> io::Result<bool> {
        crate::batteries_sys::wire_sys::check_cancel()?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EVTONLY | libc::O_CLOEXEC)
            .open(path)?;
        let dir = parent.is_none() && file.metadata()?.is_dir();
        let fd = file.as_raw_fd() as usize;
        let change = KEvent::new(
            fd,
            EventFilter::EVFILT_VNODE,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            FilterFlag::from_bits_retain(VNODE_WATCH_FFLAGS),
            0,
            0,
        );
        self.queue.kevent(&[change], &mut [], Some(timeout(0)))?;
        self.by_fd.insert(fd, path.to_owned());
        self.entries.insert(
            path.to_owned(),
            Entry {
                file,
                parent: parent.map(str::to_owned),
                children: dir.then(BTreeSet::new),
            },
        );
        Ok(dir)
    }

    fn forget(&mut self, path: &str) {
        if let Some(old) = self.entries.remove(path) {
            self.by_fd.remove(&(old.file.as_raw_fd() as usize));
            // Closing the watched descriptor deletes its kernel filter.
        }
    }

    fn same_file(&self, path: &str, current: &fs::Metadata) -> io::Result<bool> {
        let Some(previous) = self.entries.get(path) else {
            return Ok(false);
        };
        let meta = previous.file.metadata()?;
        Ok(meta.ino() == current.ino() && meta.dev() == current.dev())
    }

    fn refresh(
        &mut self,
        dir: &str,
        flags: u32,
        mut batch: Option<&mut Batch>,
    ) -> io::Result<bool> {
        let after = names(dir)?;
        let Some(before) = self
            .entries
            .get_mut(dir)
            .and_then(|e| e.children.replace(after.clone()))
        else {
            return Ok(false);
        };
        let mut changed = before != after;
        if let Some(out) = batch.as_deref_mut() {
            for event in diff_dir_snapshots(dir, &before, &after, flags) {
                out.push(event.kind, event.path, flags);
            }
        }
        for removed in before.difference(&after) {
            let path = join_dir_child(dir, removed);
            if self.entries.get(&path).is_some_and(|e| e.parent.is_some()) {
                self.forget(&path);
            }
        }
        for child in &after {
            let path = join_dir_child(dir, child);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if let Some(out) = batch.as_deref_mut() {
                        out.rescan(flags);
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            // The directory descriptor reports links being added or removed.
            if meta.is_symlink() {
                continue;
            }
            if self.same_file(&path, &meta)? {
                continue;
            }
            if before.contains(child)
                && let Some(out) = batch.as_deref_mut()
            {
                changed = true;
                // Atomic replacement can leave the set of names unchanged.
                out.push(WATCH_KIND_MODIFIED, path.clone(), flags);
            }
            let explicit = self.entries.get(&path).is_some_and(|e| e.parent.is_none());
            self.forget(&path);
            let parent = (!explicit).then_some(dir);
            if let Err(error) = self.attach(&path, parent) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
                if let Some(out) = batch.as_deref_mut() {
                    out.rescan(flags);
                }
            }
        }
        Ok(changed)
    }

    pub(super) fn wait(&mut self, millis: u16, out: &mut Batch) -> io::Result<()> {
        let empty = KEvent::new(
            0,
            EventFilter::EVFILT_VNODE,
            EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        );
        let mut buffer = vec![empty; self.entries.len().clamp(1, 1024)];
        let count = self.queue.kevent(&[], &mut buffer, Some(timeout(millis)))?;
        let mut refresh = BTreeMap::new();
        let mut stale = Vec::new();
        // Preserve the descriptor-to-name association for the entire read,
        // even when refreshing a directory later reuses a stale descriptor.
        for ev in buffer.iter().take(count) {
            let flags = ev.fflags().bits();
            if ev.flags().contains(EvFlags::EV_ERROR) {
                if ev.data() != 0 {
                    return Err(io::Error::from_raw_os_error(ev.data() as i32));
                }
                continue;
            }
            let Some(path) = self.by_fd.get(&ev.ident()) else {
                out.rescan(flags);
                continue;
            };
            let Some(entry) = self.entries.get(path) else {
                out.rescan(flags);
                continue;
            };
            let kind = classify_vnode_fflags(flags);
            if flags & (VNODE_NOTE_RENAME | VNODE_NOTE_DELETE) != 0 {
                stale.push(path.clone());
                if let Some(parent) = &entry.parent {
                    refresh.insert(parent.clone(), flags);
                }
            } else if entry.children.is_some() {
                refresh.insert(path.clone(), flags);
                if flags & (VNODE_NOTE_WRITE | VNODE_NOTE_EXTEND) != 0 {
                    continue;
                }
            }
            out.push(kind, path.clone(), flags);
        }
        for path in stale {
            let Some(entry) = self.entries.get(&path) else {
                continue;
            };
            let is_root = entry.parent.is_none();
            if let Some(children) = &entry.children {
                let owned: Vec<_> = children
                    .iter()
                    .map(|name| join_dir_child(&path, name))
                    .filter(|name| self.entries.get(name).is_some_and(|e| e.parent.is_some()))
                    .collect();
                for name in owned {
                    self.forget(&name);
                }
                refresh.remove(&path);
            }
            self.forget(&path);
            if is_root {
                match self.attach(&path, None) {
                    Ok(true) => {
                        refresh.insert(path, 0);
                    }
                    Ok(false) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        for (dir, flags) in refresh {
            match self.refresh(&dir, flags, Some(out)) {
                Ok(changed) => {
                    if !changed && flags & VNODE_NOTE_WRITE != 0 {
                        // kqueue coalesced name changes that cancel each other.
                        out.rescan(flags);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => out.rescan(flags),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
