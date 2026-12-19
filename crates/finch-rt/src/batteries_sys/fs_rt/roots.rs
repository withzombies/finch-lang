//! Descriptor-relative operations for a directory chosen by the caller.
//!
//! Every untrusted component gets its own no-follow lookup. A child is
//! addressed relative to a held directory until publication completes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use rustix::fs::{
    self, AtFlags, CWD, Dir, FileType, Mode, OFlags, mkdirat, openat, statat, unlinkat,
};
use rustix::io::Errno;

use super::handles::{check_cancel, finish};
use super::{format_hex_128, validate_relative};
use crate::batteries_sys::wire_sys::{
    FS_KIND_DIR, FS_KIND_FILE, FS_KIND_OTHER, FS_KIND_SYMLINK, encode_fs_list_dir,
};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const PLAIN: OFlags = OFlags::CLOEXEC
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);
pub(super) type Identity = (u64, u64);

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

pub(super) fn identity(file: &File) -> io::Result<Identity> {
    file.metadata().map(|m| (m.dev(), m.ino()))
}

pub(super) fn lookup(dir: &File, name: &str) -> io::Result<Option<(Identity, FileType)>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            // Darwin reports dev_t as i32, Linux uses u64.
            #[allow(clippy::unnecessary_cast)]
            let id = (st.st_dev as u64, st.st_ino as u64);
            Ok(Some((id, FileType::from_raw_mode(st.st_mode))))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn open_directory(name: &str) -> io::Result<File> {
    let path = name.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    Ok(openat(CWD, path, DIR, Mode::empty())?.into())
}

pub(super) fn descend(dir: &File, name: &str, create: bool) -> io::Result<File> {
    if create {
        match mkdirat(dir, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    // Even the winner of a concurrent mkdir must open and verify the
    // resulting directory. An intervening link must never be followed.
    Ok(openat(dir, name, DIR, Mode::empty())?.into())
}

pub(super) fn regular_input(dir: &File, name: &str) -> io::Result<File> {
    let file: File = openat(dir, name, PLAIN | OFlags::RDONLY, Mode::empty())?.into();
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    if !meta.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(file)
}

pub(super) fn new_file(dir: &File, name: &str, mode: Mode) -> io::Result<File> {
    Ok(openat(
        dir,
        name,
        PLAIN | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        mode,
    )?
    .into())
}

pub(super) fn temp_name() -> String {
    format!(".finch-{}.tmp", format_hex_128(super::random_128_bytes()))
}

pub(super) fn directory_entries(dir: &File) -> io::Result<Vec<(u8, String)>> {
    let mut entries = Vec::new();
    for entry in Dir::read_from(dir)? {
        check_cancel()?;
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| invalid("directory entry is not valid UTF-8"))?;
        if name == "." || name == ".." {
            continue;
        }
        let Some((_, kind)) = lookup(dir, name)? else {
            continue;
        };
        let tag = match kind {
            FileType::Directory => FS_KIND_DIR,
            FileType::RegularFile => FS_KIND_FILE,
            FileType::Symlink => FS_KIND_SYMLINK,
            _ => FS_KIND_OTHER,
        };
        entries.push((tag, name.to_owned()));
    }
    entries.sort_unstable_by(|a, b| a.1.cmp(&b.1));
    Ok(entries)
}

pub(super) fn encoded_directory(dir: &File) -> io::Result<Vec<u8>> {
    encode_fs_list_dir(&directory_entries(dir)?).map_err(invalid)
}

struct Files {
    serial: i64,
    live: BTreeMap<i64, Arc<File>>,
}

impl Files {
    const fn new() -> Self {
        Self {
            serial: 0,
            live: BTreeMap::new(),
        }
    }

    fn register(&mut self, handle: Arc<File>) -> io::Result<i64> {
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or_else(|| io::Error::other("file handle limit"))?;
        self.live.insert(self.serial, handle);
        Ok(self.serial)
    }
}

static ROOTS: Mutex<Files> = Mutex::new(Files::new());
static INPUTS: Mutex<Files> = Mutex::new(Files::new());

pub(super) fn register(name: &str) -> io::Result<i64> {
    register_handle(Arc::new(open_directory(name)?))
}

pub(super) fn register_handle(handle: Arc<File>) -> io::Result<i64> {
    ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(handle)
}

pub(super) fn release(id: i64) {
    let file = ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .remove(&id);
    drop(file);
}

fn root(id: i64) -> io::Result<Arc<File>> {
    ROOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .get(&id)
        .cloned()
        .ok_or_else(|| invalid("closed root"))
}

fn directories(id: i64, path: &str, create: bool) -> io::Result<Arc<File>> {
    let mut at = root(id)?;
    if path != "." {
        for name in path.split('/') {
            check_cancel()?;
            at = Arc::new(descend(&at, name, create)?);
        }
    }
    Ok(at)
}

pub(super) fn parent(id: i64, path: &str, create: bool) -> io::Result<(Arc<File>, &str)> {
    let name = validate_relative(path, false).map_err(invalid)?;
    let (prefix, leaf) = name.rsplit_once('/').unwrap_or((".", name));
    Ok((directories(id, prefix, create)?, leaf))
}

/// File identity persists across renames. A token can be reused after
/// deletion, so callers recovering older work must also verify content.
pub(super) fn token((device, inode): Identity) -> String {
    format!("file-{device:016x}-{inode:016x}")
}

pub(super) fn file_token(id: i64, path: &str) -> io::Result<String> {
    let (dir, leaf) = parent(id, path, false)?;
    let file = regular_input(&dir, leaf)?;
    identity(&file).map(token)
}

/// Check the identity of the opened object, then read only that descriptor.
/// Replacing the directory entry cannot redirect an in-progress traversal.
pub(super) fn open_input(id: i64, path: &str, expected: &str) -> io::Result<i64> {
    check_cancel()?;
    let (dir, leaf) = parent(id, path, false)?;
    let file = regular_input(&dir, leaf)?;
    if !expected.is_empty() && token(identity(&file)?) != expected {
        return Err(invalid("file identity changed"));
    }
    INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(Arc::new(file))
}

pub(super) fn read_chunk(id: i64) -> io::Result<Vec<u8>> {
    let file = INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .get(&id)
        .cloned()
        .ok_or_else(|| invalid("closed input"))?;
    let mut bytes = vec![0; 1 + 16 * 1024];
    bytes[0] = 1;
    loop {
        check_cancel()?;
        match file.as_ref().read(&mut bytes[1..]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => {
                bytes.truncate(1 + result?);
                return Ok(bytes);
            }
        }
    }
}

pub(super) fn release_input(id: i64) {
    let file = INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .live
        .remove(&id);
    drop(file);
}

pub(super) fn read(id: i64, path: &str) -> io::Result<Vec<u8>> {
    let (dir, leaf) = parent(id, path, false)?;
    let mut input = regular_input(&dir, leaf)?;
    let mut bytes = vec![1u8];
    input.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn list(id: i64, path: &str) -> io::Result<Vec<u8>> {
    let path = validate_relative(path, true).map_err(invalid)?;
    let dir = directories(id, path, false)?;
    encoded_directory(&dir)
}

pub(super) fn create_dirs(id: i64, path: &str) -> io::Result<()> {
    let path = validate_relative(path, true).map_err(invalid)?;
    directories(id, path, true)?;
    Ok(())
}

pub(super) fn reject_link(dir: &File, leaf: &str) -> io::Result<()> {
    if matches!(lookup(dir, leaf)?, Some((_, FileType::Symlink))) {
        Err(invalid("refusing a symbolic link below the root"))
    } else {
        Ok(())
    }
}

pub(super) fn write(
    id: i64,
    path: &str,
    bytes: &[u8],
    parents: bool,
    atomic: bool,
) -> io::Result<()> {
    let (dir, leaf) = parent(id, path, parents)?;
    reject_link(&dir, leaf)?;
    if atomic {
        let mut writer = super::writers::Writer::staged(dir, leaf, false)?;
        let result = writer.write(bytes);
        let finished = writer.complete(result.is_ok());
        return result.and(finished);
    }
    let mut file = new_file(&dir, leaf, Mode::RUSR | Mode::WUSR)?;
    let owned =
        identity(&file).map_err(|e| io::Error::new(e.kind(), format!("new file {leaf}: {e}")))?;
    let result = (|| {
        for chunk in bytes.chunks(64 * 1024) {
            check_cancel()?;
            file.write_all(chunk)?;
        }
        finish(file)
    })();
    if result.is_err() && lookup(&dir, leaf).ok().flatten() == Some((owned, FileType::RegularFile))
    {
        let _ = unlinkat(&dir, leaf, AtFlags::empty());
    }
    result
}

pub(super) fn disk_usage(name: &str) -> io::Result<Vec<u8>> {
    let usage = fs::statvfs(name)?;
    let unit = if usage.f_frsize == 0 {
        usage.f_bsize
    } else {
        usage.f_frsize
    };
    let mut wire = vec![1u8];
    for blocks in [usage.f_blocks, usage.f_bfree, usage.f_bavail] {
        let count = blocks
            .checked_mul(unit)
            .and_then(|v| i64::try_from(v).ok())
            .ok_or_else(|| invalid("volume size does not fit in Int"))?;
        wire.extend_from_slice(&count.to_be_bytes());
    }
    Ok(wire)
}
