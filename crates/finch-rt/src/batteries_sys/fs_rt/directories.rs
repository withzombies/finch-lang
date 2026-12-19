//! Build a fresh directory under the chosen root and publish it with one
//! exclusive rename. The output name never points at a partial extraction.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, mkdirat, openat, statat, unlinkat};

use super::handles::check_cancel;
use super::roots::{self, Identity, identity, lookup};
use super::writers::{invalid, publish_exclusive};

struct Pending {
    parent: Arc<File>,
    destination: String,
    temporary: String,
    directory: Arc<File>,
    identity: Identity,
}

static PENDING: Mutex<BTreeMap<i64, Pending>> = Mutex::new(BTreeMap::new());

pub(super) fn remove_file(root: i64, name: &str) -> io::Result<()> {
    remove_matching(root, name, None)
}

pub(super) fn remove_matching(root: i64, name: &str, token: Option<&str>) -> io::Result<()> {
    let (parent, leaf) = roots::parent(root, name, false)?;
    check_cancel()?;
    match lookup(&parent, leaf)? {
        None => return Err(io::ErrorKind::NotFound.into()),
        Some((id, FileType::RegularFile)) => {
            if token.is_some_and(|expected| expected != roots::token(id)) {
                return Err(invalid("file replaced before removal"));
            }
        }
        Some((_, FileType::Directory)) => return Err(io::ErrorKind::IsADirectory.into()),
        Some(_) => return Err(invalid("expected a regular file below the root")),
    }
    // A competing replacement with a link cannot redirect unlinkat.
    Ok(unlinkat(&parent, leaf, AtFlags::empty())?)
}

pub(super) fn stage(root: i64, name: &str) -> io::Result<Vec<u8>> {
    let (parent, leaf) = roots::parent(root, name, false)?;
    if lookup(&parent, leaf)?.is_some() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let temporary = roots::temp_name();
    check_cancel()?;
    mkdirat(&parent, temporary.as_str(), Mode::RWXU)?;
    let directory = match roots::descend(&parent, &temporary, false) {
        Ok(file) => Arc::new(file),
        Err(error) => {
            // We have not written into this directory. Never recurse through
            // an entry we could not open with O_NOFOLLOW.
            let _ = unlinkat(&parent, temporary.as_str(), AtFlags::REMOVEDIR);
            return Err(error);
        }
    };
    let identity = identity(&directory)?;
    let pending = Pending {
        parent,
        destination: leaf.to_owned(),
        temporary,
        directory,
        identity,
    };
    let id = match roots::register_handle(Arc::clone(&pending.directory)) {
        Ok(id) => id,
        Err(e) => {
            pending.discard()?;
            return Err(e);
        }
    };
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, pending);
    let mut out = vec![1];
    out.extend_from_slice(&id.to_be_bytes());
    Ok(out)
}

impl Pending {
    fn verify(&self) -> io::Result<()> {
        if lookup(&self.parent, &self.temporary)? != Some((self.identity, FileType::Directory)) {
            return Err(invalid("staging directory was replaced"));
        }
        Ok(())
    }

    fn publish(&self) -> io::Result<()> {
        self.verify()?;
        check_cancel()?;
        publish_exclusive(
            &self.parent,
            &self.temporary,
            &self.parent,
            &self.destination,
        )
    }

    fn discard(self) -> io::Result<()> {
        self.verify()?;
        // Cleanup can run after cancellation. Do not use the cancellable
        // listing path, build a path string, follow links, or recurse on
        // the worker stack. A depth-first walk holds O(depth) descriptors.
        let mut stack = vec![Frame::open(Arc::clone(&self.directory), None)?];
        while let Some(top) = stack.last_mut() {
            let Some(entry) = top.entries.next() else {
                let Some(done) = stack.pop() else { break };
                if let (Some(name), Some(parent)) = (done.name, stack.last()) {
                    let stat = statat(
                        &parent.directory,
                        name.as_c_str(),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )?;
                    #[allow(clippy::unnecessary_cast)]
                    let observed = (stat.st_dev as u64, stat.st_ino as u64);
                    if observed != identity(&done.directory)? {
                        return Err(invalid("staged subdirectory was replaced"));
                    }
                    unlinkat(&parent.directory, name.as_c_str(), AtFlags::REMOVEDIR)?;
                }
                continue;
            };
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let stat = statat(&top.directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
                let fd = openat(&top.directory, name, flags, Mode::empty())?;
                let directory = Arc::new(File::from(fd));
                #[allow(clippy::unnecessary_cast)]
                let observed = (stat.st_dev as u64, stat.st_ino as u64);
                if observed != identity(&directory)? {
                    return Err(invalid("staged directory changed"));
                }
                stack.push(Frame::open(directory, Some(name.to_owned()))?);
            } else {
                unlinkat(&top.directory, name, AtFlags::empty())?;
            }
        }
        self.verify()?;
        Ok(unlinkat(
            &self.parent,
            self.temporary.as_str(),
            AtFlags::REMOVEDIR,
        )?)
    }
}

struct Frame {
    directory: Arc<File>,
    name: Option<CString>,
    entries: Dir,
}

impl Frame {
    fn open(directory: Arc<File>, name: Option<CString>) -> io::Result<Self> {
        let entries = Dir::read_from(&directory)?;
        Ok(Self {
            directory,
            name,
            entries,
        })
    }
}

fn take(id: i64) -> io::Result<Pending> {
    let item = PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
        .ok_or_else(|| invalid("closed staging directory"))?;
    roots::release(id);
    Ok(item)
}

pub(super) fn complete(id: i64, publish: bool) -> io::Result<()> {
    let stage = take(id)?;
    if !publish {
        return stage.discard();
    }
    match stage.publish() {
        Ok(()) => Ok(()),
        Err(primary) => {
            if let Err(cleanup) = stage.discard() {
                return Err(io::Error::new(
                    primary.kind(),
                    format!("{primary} (cleanup failed: {cleanup})"),
                ));
            }
            Err(primary)
        }
    }
}

pub(super) fn abandon(id: i64) {
    if let Ok(stage) = take(id) {
        super::super::dispose::defer(move || {
            let _ = stage.discard();
        });
    }
}

#[cfg(all(test, not(any(miri, kani))))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn start(id: i64, name: &str) -> i64 {
        let wire = stage(id, name).unwrap();
        i64::from_be_bytes(wire[1..].try_into().unwrap())
    }

    #[test]
    fn atomic_directory_publish_never_replaces_and_never_follows_links() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let root = roots::register(dir.to_str().unwrap()).unwrap();
        let child = start(root, "new");
        roots::write(child, "a/b/c", b"one", true, false).unwrap();
        assert!(!dir.join("new").exists());
        fs::create_dir(dir.join("new")).unwrap();
        let name = PENDING
            .lock()
            .unwrap()
            .get(&child)
            .unwrap()
            .temporary
            .clone();
        symlink(dir, dir.join(name).join("a/b/escape")).unwrap();
        fs::write(dir.join("protected"), b"original").unwrap();
        assert_eq!(
            complete(child, true).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(dir.join("protected")).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        assert_eq!(fs::read_dir(dir.join("new")).unwrap().count(), 0);
        let next = start(root, "fresh");
        roots::write(next, "x", b"two", true, false).unwrap();
        complete(next, true).unwrap();
        assert_eq!(fs::read(dir.join("fresh/x")).unwrap(), b"two");
        assert!(roots::write(next, "y", b"late", true, false).is_err());
        symlink(dir.join("protected"), dir.join("link")).unwrap();
        assert!(remove_file(root, "link").is_err());
        assert!(remove_file(root, "../protected").is_err());
        remove_file(root, "fresh/x").unwrap();
        assert!(dir.join("link").exists() && !dir.join("fresh/x").exists());
        roots::release(root);
    }
}
