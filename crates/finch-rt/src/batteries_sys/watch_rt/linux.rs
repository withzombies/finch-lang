//! The kernel keeps changes between calls. A queue overflow must be
//! reported even though it has no corresponding watch descriptor.

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::inotify::{AddWatchFlags as Flags, InitFlags, Inotify, WatchDescriptor};
use std::collections::BTreeMap;
use std::os::fd::AsFd;

use super::*;

pub(super) struct Backend {
    queue: Inotify,
    names: BTreeMap<WatchDescriptor, BTreeSet<String>>,
}

fn classify(mask: Flags) -> u8 {
    if mask.intersects(Flags::IN_DELETE | Flags::IN_DELETE_SELF) {
        WATCH_KIND_REMOVED
    } else if mask.intersects(Flags::IN_MOVE | Flags::IN_MOVE_SELF) {
        WATCH_KIND_RENAMED
    } else if mask.contains(Flags::IN_CREATE) {
        WATCH_KIND_CREATED
    } else if mask.contains(Flags::IN_MODIFY) {
        WATCH_KIND_MODIFIED
    } else {
        WATCH_KIND_ATTRIB
    }
}

impl Backend {
    pub(super) fn open(paths: &[String]) -> io::Result<Self> {
        let queue = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        let flags = Flags::IN_CREATE
            | Flags::IN_DELETE
            | Flags::IN_DELETE_SELF
            | Flags::IN_MODIFY
            | Flags::IN_ATTRIB
            | Flags::IN_MOVE
            | Flags::IN_MOVE_SELF;
        let mut names: BTreeMap<WatchDescriptor, BTreeSet<String>> = BTreeMap::new();
        for path in paths {
            crate::batteries_sys::wire_sys::check_cancel()?;
            let descriptor = queue.add_watch(path.as_str(), flags)?;
            names.entry(descriptor).or_default().insert(path.clone());
        }
        Ok(Self { queue, names })
    }

    pub(super) fn wait(&mut self, millis: u16, out: &mut Batch) -> io::Result<()> {
        let mut fds = [PollFd::new(self.queue.as_fd(), PollFlags::POLLIN)];
        if poll(&mut fds, millis)? == 0 {
            return Ok(());
        }
        let ready = fds[0].revents().unwrap_or_else(PollFlags::empty);
        if ready.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL | PollFlags::POLLHUP) {
            return Err(io::Error::other("inotify queue closed"));
        }
        // Bound the work per read even for a continuously changing path.
        for _ in 0..16 {
            let events = match self.queue.read_events() {
                Ok(events) => events,
                Err(Errno::EAGAIN) => break,
                Err(e) => return Err(e.into()),
            };
            if events.is_empty() {
                break;
            }
            for event in events {
                let flags = event.mask.bits();
                if event
                    .mask
                    .intersects(Flags::IN_Q_OVERFLOW | Flags::IN_UNMOUNT)
                {
                    out.rescan(flags);
                    continue;
                }
                if event.mask.contains(Flags::IN_IGNORED) {
                    self.names.remove(&event.wd);
                    continue;
                }
                let Some(roots) = self.names.get(&event.wd) else {
                    out.rescan(flags);
                    continue;
                };
                for root in roots {
                    let path = match &event.name {
                        None => root.clone(),
                        Some(name) => {
                            let Some(text) = name.to_str() else {
                                out.rescan(flags);
                                continue;
                            };
                            join_dir_child(root, text)
                        }
                    };
                    out.push(classify(event.mask), path, flags);
                }
            }
        }
        Ok(())
    }
}
