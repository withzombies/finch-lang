//! A writer owns its descriptor until finish or cancellation. A replacement
//! also holds its parent directory and a private, exclusive sibling name.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};

use rustix::fs::{AtFlags, FileType, Mode, RenameFlags, renameat, renameat_with, unlinkat};
use rustix::io::Errno;

use super::handles::{check_cancel, finish};
use super::roots::{self, Identity, identity, lookup, new_file, reject_link, temp_name};

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn parent(name: &str) -> io::Result<(File, &str)> {
    let (directory, leaf) = match name.rsplit_once('/') {
        Some(("", leaf)) => ("/", leaf),
        Some(pair) => pair,
        None => (".", name),
    };
    if matches!(leaf, "" | "." | "..") {
        return Err(invalid("expected a file or directory name"));
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(directory)?;
    Ok((dir, leaf))
}

pub(super) fn publish_exclusive(
    source: &File,
    name: &str,
    destination: &File,
    leaf: &str,
) -> io::Result<()> {
    match renameat_with(source, name, destination, leaf, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::NOSYS | Errno::OPNOTSUPP) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "exclusive rename unavailable on this volume",
        )),
        Err(error) => Err(error.into()),
    }
}

struct Staging {
    dir: Arc<File>,
    leaf: String,
    name: String,
    id: Identity,
    exclusive: bool,
}

impl Staging {
    fn is_ours(&self) -> io::Result<bool> {
        Ok(lookup(&self.dir, &self.name)? == Some((self.id, FileType::RegularFile)))
    }

    fn publish(&self) -> io::Result<()> {
        check_cancel()?;
        if !self.is_ours()? {
            return Err(invalid("staging file replaced during write"));
        }
        if self.exclusive {
            publish_exclusive(&self.dir, &self.name, &self.dir, &self.leaf)
        } else {
            reject_link(&self.dir, &self.leaf)?;
            Ok(renameat(
                &self.dir,
                self.name.as_str(),
                &self.dir,
                self.leaf.as_str(),
            )?)
        }
    }

    fn discard(&self) -> io::Result<()> {
        if self.is_ours()? {
            unlinkat(&self.dir, self.name.as_str(), AtFlags::empty())?;
        }
        Ok(())
    }
}

pub(super) enum ModeOfWrite {
    CreateNew,
    Truncate,
    Append,
    Replace,
}

pub(super) struct Writer {
    file: File,
    stage: Option<Staging>,
    failure: Option<String>,
}

impl Writer {
    fn open(name: &str, mode: ModeOfWrite) -> io::Result<Self> {
        check_cancel()?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NONBLOCK);
        match mode {
            ModeOfWrite::CreateNew => {
                options.create_new(true);
            }
            ModeOfWrite::Truncate => {
                options.create(true).truncate(true);
            }
            ModeOfWrite::Append => {
                options.create(true).append(true);
            }
            ModeOfWrite::Replace => {
                let (dir, leaf) = parent(name)?;
                return Self::staged(Arc::new(dir), leaf, false);
            }
        }
        let file = options.open(name)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("expected a regular file"));
        }
        Ok(Self {
            file,
            stage: None,
            failure: None,
        })
    }

    pub(super) fn staged(dir: Arc<File>, leaf: &str, exclusive: bool) -> io::Result<Self> {
        check_cancel()?;
        match lookup(&dir, leaf)? {
            Some(_) if exclusive => return Err(io::ErrorKind::AlreadyExists.into()),
            Some((_, FileType::RegularFile)) | None => {}
            Some((_, FileType::Directory)) => return Err(io::ErrorKind::IsADirectory.into()),
            Some(_) => return Err(invalid("expected a regular file below the root")),
        }
        let name = temp_name();
        let file = new_file(&dir, &name, Mode::RUSR | Mode::WUSR)?;
        // Never blindly unlink a name when the identity could not be
        // established. Keep its exact spelling in the returned error.
        let id = identity(&file)
            .map_err(|e| io::Error::new(e.kind(), format!("staging file {name}: {e}")))?;
        let stage = Staging {
            dir,
            leaf: leaf.to_owned(),
            name,
            id,
            exclusive,
        };
        Ok(Self {
            file,
            stage: Some(stage),
            failure: None,
        })
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(err) = &self.failure {
            return Err(io::Error::other(err.clone()));
        }
        for chunk in bytes.chunks(64 * 1024) {
            if let Err(error) = check_cancel().and_then(|()| self.file.write_all(chunk)) {
                self.failure = Some(error.to_string());
                return Err(error);
            }
        }
        Ok(())
    }

    /// Consumes the descriptor. A previous failed write poisons publication,
    /// even if the callback handled its error and then returned success.
    pub(super) fn complete(self, publish: bool) -> io::Result<()> {
        self.complete_with(publish, finish)
    }

    fn complete_with(
        self,
        publish: bool,
        close: impl FnOnce(File) -> io::Result<()>,
    ) -> io::Result<()> {
        let Self {
            mut file,
            stage,
            failure,
        } = self;
        // The caller has already seen a failed write. It poisons finish(),
        // but a successful discard() must not replay it as a cleanup error.
        let written = if publish {
            match failure {
                Some(error) => Err(io::Error::other(error)),
                None => file.flush().and_then(|()| {
                    if stage.is_some() {
                        file.sync_all()
                    } else {
                        Ok(())
                    }
                }),
            }
        } else {
            Ok(())
        };
        let result = match (written, close(file)) {
            (Err(first), Err(last)) => Err(io::Error::new(
                first.kind(),
                format!("{first}; could not close output: {last}"),
            )),
            (Err(first), _) => Err(first),
            (Ok(()), closed) => closed,
        };
        let Some(stage) = stage else { return result };
        let result = result.and_then(|()| if publish { stage.publish() } else { Ok(()) });
        if (!publish || result.is_err())
            && let Err(cleanup) = stage.discard()
        {
            let msg = format!("could not discard {}: {cleanup}", stage.name);
            return Err(match result {
                Ok(()) => io::Error::other(msg),
                Err(error) => io::Error::new(error.kind(), format!("{error}; {msg}")),
            });
        }
        result
    }
}

struct OpenWriters {
    next: i64,
    live: BTreeMap<i64, Writer>,
}

static WRITERS: Mutex<OpenWriters> = Mutex::new(OpenWriters {
    next: 0,
    live: BTreeMap::new(),
});

fn register(writer: Writer) -> io::Result<Vec<u8>> {
    let mut table = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(id) = table.next.checked_add(1) else {
        drop(table);
        writer.complete(false)?;
        return Err(io::Error::other("file writer limit"));
    };
    table.next = id;
    table.live.insert(id, writer);
    let mut out = vec![1u8];
    out.extend_from_slice(&id.to_be_bytes());
    Ok(out)
}

pub(super) fn open(path: &str, mode: ModeOfWrite) -> io::Result<Vec<u8>> {
    register(Writer::open(path, mode)?)
}

pub(super) fn stage(root: i64, path: &str, parents: bool, exclusive: bool) -> io::Result<Vec<u8>> {
    let (dir, name) = roots::parent(root, path, parents)?;
    register(Writer::staged(dir, name, exclusive)?)
}

fn take(id: i64) -> io::Result<Writer> {
    WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .remove(&id)
        .ok_or_else(|| invalid("closed file writer"))
}

pub(super) fn file_token(id: i64) -> io::Result<String> {
    let writer = take(id)?;
    let result = identity(&writer.file).map(roots::token);
    WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .insert(id, writer);
    result
}

pub(super) fn write(id: i64, bytes: &[u8]) -> io::Result<()> {
    // The Finch type is task-local. No registry lock spans a disk call.
    let mut writer = take(id)?;
    let result = writer.write(bytes);
    WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .insert(id, writer);
    result
}

pub(super) fn complete(id: i64, publish: bool) -> io::Result<()> {
    take(id)?.complete(publish)
}

pub(super) fn abandon(id: i64) {
    if let Ok(writer) = take(id) {
        super::super::dispose::defer(move || {
            let _ = writer.complete(false);
        });
    }
}
#[cfg(all(test, not(any(miri, kani))))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn atomic_replacement_survives_close_failure_and_body_error() {
        let tmp = tempdir().unwrap();
        let open = || {
            let dir = Arc::new(File::open(tmp.path()).unwrap());
            let mut writer = Writer::staged(dir, "copy", false).unwrap();
            writer.write(b"replacement").unwrap();
            writer
        };
        let path = tmp.path().join("copy");
        fs::write(&path, b"original").unwrap();
        open().complete(false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        let error = open()
            .complete_with(true, |file| {
                finish(file)?;
                Err(io::Error::other("injected close error"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("close error"));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(tmp.path().read_dir().unwrap().count(), 1);
        let writer = open();
        let wire = register(writer).unwrap();
        let id = i64::from_be_bytes(wire[1..].try_into().unwrap());
        abandon(id);
        assert!(complete(id, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(tmp.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn failed_write_prevents_publication_even_if_handled() {
        let tmp = tempdir().unwrap();
        let dir = Arc::new(File::open(tmp.path()).unwrap());
        let mut writer = Writer::staged(dir, "dest", false).unwrap();
        // Substitute a read-only descriptor to exercise the real write error path.
        let name = &writer.stage.as_ref().unwrap().name;
        writer.file = File::open(tmp.path().join(name)).unwrap();
        assert!(writer.write(b"lost").is_err());
        assert!(writer.write(b"more").is_err());
        assert!(writer.complete(true).is_err());
        assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn discard_reports_only_its_own_failure_after_a_failed_write() {
        let tmp = tempdir().unwrap();
        let dir = Arc::new(File::open(tmp.path()).unwrap());
        for (publish, fail_close) in [(false, false), (false, true), (true, true)] {
            let mut writer = Writer::staged(dir.clone(), "dest", false).unwrap();
            let name = &writer.stage.as_ref().unwrap().name;
            writer.file = File::open(tmp.path().join(name)).unwrap();
            let cause = writer.write(b"data").unwrap_err().to_string();
            let outcome = writer.complete_with(publish, |file| {
                drop(file);
                if fail_close {
                    Err(io::Error::other("close failed"))
                } else {
                    Ok(())
                }
            });
            if fail_close {
                let message = outcome.unwrap_err().to_string();
                assert!(message.contains("close failed"));
                assert_eq!(message.contains(&cause), publish);
            } else {
                outcome.unwrap();
            }
            assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
        }
    }

    #[test]
    fn another_writer_can_win_before_publication() {
        let tmp = tempdir().unwrap();
        let dir = Arc::new(File::open(tmp.path()).unwrap());
        let mut writer = Writer::staged(dir.clone(), "fresh", true).unwrap();
        writer.write(b"loser").unwrap();
        let path = tmp.path().join("fresh");
        fs::write(&path, b"winner").unwrap();
        assert_eq!(
            writer.complete(true).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"winner");
        assert_eq!(tmp.path().read_dir().unwrap().count(), 1);

        let mut writer = Writer::staged(dir, "fresh", false).unwrap();
        writer.write(b"another loser").unwrap();
        let stage = tmp.path().join(&writer.stage.as_ref().unwrap().name);
        fs::rename(&stage, tmp.path().join("moved")).unwrap();
        fs::write(&stage, b"other file").unwrap();
        assert!(writer.complete(true).is_err());
        assert_eq!(fs::read(stage).unwrap(), b"other file");
        assert_eq!(fs::read(path).unwrap(), b"winner");
    }
}
