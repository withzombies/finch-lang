//! A private sibling receives a copy. One exclusive rename publishes it.
//! Record names and identities as we go. Rollback and cross-volume moves
//! use this journal instead of recursively deleting a path by name.

use rustix::fs::{AtFlags, FileType, Mode, mkdirat, unlinkat};
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;

use super::glob::Pattern;
use super::handles::{check_cancel, finish, transfer};
use super::roots::{
    Identity, descend, directory_entries, identity, lookup, new_file, regular_input, temp_name,
};
use super::writers::{invalid, parent, publish_exclusive};

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct CopyStats {
    files: i64,
    directories: i64,
    bytes: i64,
}

impl CopyStats {
    pub(super) fn wire(self) -> Vec<u8> {
        let mut out = vec![1];
        for n in [self.files, self.directories, self.bytes] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out
    }

    fn add_file(&mut self, bytes: u64) -> io::Result<()> {
        self.files = self
            .files
            .checked_add(1)
            .ok_or_else(|| invalid("file count overflow"))?;
        self.bytes = i64::try_from(bytes)
            .ok()
            .and_then(|n| self.bytes.checked_add(n))
            .ok_or_else(|| invalid("byte count overflow"))?;
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp {
    id: Identity,
    directory: bool,
    size: u64,
    modified: (i64, i64),
}

impl Stamp {
    fn of(meta: &Metadata) -> Self {
        Self {
            id: (meta.dev(), meta.ino()),
            directory: meta.is_dir(),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }

    fn kind(&self) -> FileType {
        if self.directory {
            FileType::Directory
        } else {
            FileType::RegularFile
        }
    }
}

fn changed() -> io::Error {
    io::Error::other("entry changed during copy")
}

fn at(path: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{path}: {error}"))
}

fn open_source(dir: &File, leaf: &str) -> io::Result<(File, Metadata)> {
    let (id, kind) = lookup(dir, leaf)?.ok_or(io::ErrorKind::NotFound)?;
    let file = match kind {
        FileType::Directory => descend(dir, leaf, false)?,
        FileType::RegularFile => regular_input(dir, leaf)?,
        FileType::Symlink => return Err(invalid("refusing to copy a symbolic link")),
        _ => return Err(invalid("expected a regular file or directory")),
    };
    let meta = file.metadata()?;
    let stamp = Stamp::of(&meta);
    if stamp.id != id || stamp.kind() != kind {
        return Err(changed());
    }
    Ok((file, meta))
}

fn reject_descendant(source: Identity, destination_parent: &File) -> io::Result<()> {
    let mut current = destination_parent.try_clone()?;
    let mut id = identity(&current)?;
    let mut seen = HashSet::new();
    loop {
        check_cancel()?;
        if id == source {
            return Err(invalid("cannot copy a directory into itself"));
        }
        if !seen.insert(id) {
            return Err(invalid("cycle in destination ancestry"));
        }
        let up = descend(&current, "..", false)?;
        let next = identity(&up)?;
        if next == id {
            return Ok(());
        }
        current = up;
        id = next;
    }
}

struct Record {
    parent: Option<usize>,
    name: String,
    source: Stamp,
    output: Identity,
}

#[derive(Default)]
struct Journal {
    entries: Vec<Record>,
    stats: CopyStats,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Input,
    Output,
}

struct Frame {
    index: usize,
    input: File,
    output: File,
    entries: std::vec::IntoIter<(u8, String)>,
}

impl Journal {
    fn path(&self, mut cursor: Option<usize>, leaf: &str) -> String {
        let mut names = vec![leaf];
        while let Some(index) = cursor {
            let rec = &self.entries[index];
            if rec.parent.is_some() {
                names.push(&rec.name);
            }
            cursor = rec.parent;
        }
        names.reverse();
        names.join("/")
    }

    fn entry_path(&self, index: usize, root: &str) -> String {
        let rec = &self.entries[index];
        if rec.parent.is_some() {
            self.path(rec.parent, &rec.name)
        } else {
            root.to_owned()
        }
    }

    fn add(
        &mut self,
        parent: Option<usize>,
        leaf: &str,
        mut input: File,
        meta: Metadata,
        destination: &File,
    ) -> io::Result<Option<Frame>> {
        check_cancel()?;
        let source = Stamp::of(&meta);
        let mut output = if source.directory {
            mkdirat(destination, leaf, Mode::RWXU)?;
            descend(destination, leaf, false)?
        } else {
            let mut mode = Mode::RUSR | Mode::WUSR;
            if meta.mode() & 0o100 != 0 {
                mode |= Mode::XUSR;
            }
            new_file(destination, leaf, mode)?
        };
        let id = identity(&output)?;
        let index = self.entries.len();
        self.entries.push(Record {
            parent,
            name: leaf.to_owned(),
            source,
            output: id,
        });
        if source.directory {
            if parent.is_some() {
                self.stats.directories = self
                    .stats
                    .directories
                    .checked_add(1)
                    .ok_or_else(|| invalid("directory count overflow"))?;
            }
            let entries = directory_entries(&input)?.into_iter();
            Ok(Some(Frame {
                index,
                input,
                output,
                entries,
            }))
        } else {
            let size = transfer(&mut input, &mut output)?;
            if source != Stamp::of(&input.metadata()?) || size != source.size {
                return Err(changed());
            }
            finish(input)?;
            finish(output)?;
            self.stats.add_file(size)?;
            Ok(None)
        }
    }

    fn populate(&mut self, initial: Option<Frame>, ignore: &[Pattern]) -> io::Result<()> {
        // A heap stack keeps directory depth off the green thread stack.
        let mut stack = Vec::new();
        let mut open = HashSet::new();
        if let Some(frame) = initial {
            open.insert(self.entries[frame.index].source.id);
            stack.push(frame);
        }
        while let Some(top) = stack.last_mut() {
            check_cancel()?;
            let Some((_, leaf)) = top.entries.next() else {
                let index = top.index;
                let stamp = self.entries[index].source;
                if stamp != Stamp::of(&top.input.metadata()?) {
                    return Err(at(&self.entry_path(index, "."), changed()));
                }
                open.remove(&stamp.id);
                stack.pop();
                continue;
            };
            if ignore.iter().any(|pattern| pattern.matches(&leaf)) {
                continue;
            }
            let parent = Some(top.index);
            let copy = (|| {
                let (input, meta) = open_source(&top.input, &leaf)?;
                if meta.is_dir() && open.contains(&(meta.dev(), meta.ino())) {
                    return Err(invalid("directory cycle in source tree"));
                }
                self.add(parent, &leaf, input, meta, &top.output)
            })()
            .map_err(|e| at(&self.path(parent, &leaf), e))?;
            if let Some(frame) = copy {
                open.insert(self.entries[frame.index].source.id);
                stack.push(frame);
            }
        }
        Ok(())
    }

    /// Resolve only previously recorded components. A directory replaced
    /// by a link or a different directory stops the operation here.
    fn resolve<'a>(
        &'a self,
        parent: &File,
        root_name: &'a str,
        index: usize,
        side: Side,
    ) -> io::Result<(File, &'a str)> {
        let mut chain = Vec::new();
        let mut cursor = self.entries[index].parent;
        while let Some(i) = cursor {
            chain.push(i);
            cursor = self.entries[i].parent;
        }
        let mut dir = parent.try_clone()?;
        for i in chain.into_iter().rev() {
            let record = &self.entries[i];
            let leaf = if i == 0 { root_name } else { &record.name };
            dir = descend(&dir, leaf, false)?;
            let expected = if side == Side::Input {
                record.source.id
            } else {
                record.output
            };
            if identity(&dir)? != expected {
                return Err(changed());
            }
        }
        let record = &self.entries[index];
        let leaf = if index == 0 { root_name } else { &record.name };
        let id = if side == Side::Input {
            record.source.id
        } else {
            record.output
        };
        if lookup(&dir, leaf)? != Some((id, record.source.kind())) {
            return Err(changed());
        }
        Ok((dir, leaf))
    }

    fn remove(&self, parent: &File, root: &str, side: Side) -> io::Result<()> {
        if side == Side::Input {
            // Directory size and mtime can stay identical across a change
            // (e.g. two writes in one filesystem tick on overlayfs). Check
            // the exact set of names before unlinking any source entry.
            // The journal is populated in sorted, depth-first order.
            let mut children: HashMap<usize, Vec<&str>> = HashMap::new();
            for record in &self.entries {
                if let Some(parent) = record.parent {
                    children.entry(parent).or_default().push(&record.name);
                }
            }
            for (i, record) in self.entries.iter().enumerate() {
                check_cancel()?;
                let verify = || -> io::Result<()> {
                    let (dir, leaf) = self.resolve(parent, root, i, side)?;
                    let (file, meta) = open_source(&dir, leaf)?;
                    if Stamp::of(&meta) != record.source {
                        return Err(changed());
                    }
                    if meta.is_dir() {
                        let expected = children.get(&i).map(Vec::as_slice).unwrap_or_default();
                        let names = directory_entries(&file)?;
                        if names
                            .iter()
                            .map(|(_, name)| name.as_str())
                            .ne(expected.iter().copied())
                        {
                            return Err(changed());
                        }
                    }
                    Ok(())
                };
                verify().map_err(|e| at(&self.entry_path(i, root), e))?;
            }
        }
        for (i, record) in self.entries.iter().enumerate().rev() {
            if side == Side::Input {
                check_cancel()?;
            }
            let delete = || -> io::Result<()> {
                let (dir, leaf) = self.resolve(parent, root, i, side)?;
                let flags = if record.source.directory {
                    AtFlags::REMOVEDIR
                } else {
                    AtFlags::empty()
                };
                Ok(unlinkat(&dir, leaf, flags)?)
            };
            delete().map_err(|e| at(&self.entry_path(i, root), e))?;
        }
        Ok(())
    }
}

struct Site<'a> {
    parent: File,
    leaf: &'a str,
}

impl<'a> Site<'a> {
    fn new(path: &'a str) -> io::Result<Self> {
        let (parent, leaf) = parent(path).map_err(|e| at(path, e))?;
        Ok(Self { parent, leaf })
    }

    fn check_free(&self) -> io::Result<()> {
        if lookup(&self.parent, self.leaf)?.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(())
    }
}

fn copy(
    source: &Site<'_>,
    destination: &Site<'_>,
    directory_only: bool,
    ignore: &[Pattern],
) -> io::Result<Journal> {
    let (input, meta) = open_source(&source.parent, source.leaf).map_err(|e| at(source.leaf, e))?;
    if directory_only && !meta.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    if meta.is_dir() {
        reject_descendant((meta.dev(), meta.ino()), &destination.parent)?;
    }
    destination.check_free()?;
    let stage = temp_name();
    let mut journal = Journal::default();
    let result = (|| {
        let first = journal
            .add(None, &stage, input, meta, &destination.parent)
            .map_err(|e| at(source.leaf, e))?;
        journal.populate(first, ignore)?;
        check_cancel()?;
        journal.resolve(&destination.parent, &stage, 0, Side::Output)?;
        publish_exclusive(
            &destination.parent,
            &stage,
            &destination.parent,
            destination.leaf,
        )
        .map_err(|e| at(destination.leaf, e))
    })();
    if let Err(error) = result {
        if let Err(cleanup) = journal.remove(&destination.parent, &stage, Side::Output) {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; could not remove staging name {stage}: {cleanup}"),
            ));
        }
        return Err(error);
    }
    Ok(journal)
}

pub(super) fn copy_tree(
    source: &str,
    destination: &str,
    exclusions: &str,
) -> io::Result<CopyStats> {
    if exclusions.contains('/') {
        return Err(invalid("ignore patterns must match a single name"));
    }
    let patterns = exclusions
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(Pattern::new)
        .collect::<Vec<_>>();
    let stripped = source.trim_end_matches('/');
    let input = if stripped.is_empty()
        || stripped == "."
        || stripped == ".."
        || stripped.ends_with("/.")
        || stripped.ends_with("/..")
    {
        let directory = if stripped.is_empty() { "/" } else { stripped };
        Site {
            parent: super::roots::open_directory(directory)?,
            leaf: ".",
        }
    } else {
        Site::new(stripped)?
    };
    let output = Site::new(destination)?;
    copy(&input, &output, true, &patterns).map(|journal| journal.stats)
}

#[derive(Debug)]
pub(super) enum MoveError {
    Before(io::Error),
    After(io::Error),
}

impl From<io::Error> for MoveError {
    fn from(error: io::Error) -> Self {
        Self::Before(error)
    }
}

fn move_by(
    from: &str,
    to: &str,
    allow_copy: bool,
    rename: impl FnOnce(&Site<'_>, &Site<'_>) -> io::Result<()>,
    after_publish: impl FnOnce() -> io::Result<()>,
) -> Result<(), MoveError> {
    check_cancel()?;
    let source = Site::new(from)?;
    let destination = Site::new(to)?;
    destination.check_free()?;
    match rename(&source, &destination) {
        Ok(()) => return Ok(()),
        Err(e) if allow_copy && e.raw_os_error() == Some(libc::EXDEV) => {}
        Err(e) => return Err(e.into()),
    }
    let journal = copy(&source, &destination, false, &[])?;
    after_publish().map_err(MoveError::After)?;
    journal
        .remove(&source.parent, source.leaf, Side::Input)
        .map_err(MoveError::After)
}

pub(super) fn move_path(from: &str, to: &str, allow_copy: bool) -> Result<(), MoveError> {
    move_by(
        from,
        to,
        allow_copy,
        |a, b| publish_exclusive(&a.parent, a.leaf, &b.parent, b.leaf),
        check_cancel,
    )
}
#[cfg(all(test, not(any(miri, kani))))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    use std::path::Path;
    use tempfile::tempdir;

    fn as_text(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn cross_device(_: &Site<'_>, _: &Site<'_>) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EXDEV))
    }

    #[test]
    fn reject_links_special_entries_and_invalid_utf8_without_publishing() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("destination");
        fs::create_dir_all(src.join("a/empty")).unwrap();
        fs::write(src.join("a/page"), b"unchanged").unwrap();
        symlink(&src, tmp.path().join("alias")).unwrap();
        let copy = || copy_tree(as_text(&src), as_text(&dst), "");
        let nested = tmp.path().join("alias/inner");
        assert!(copy_tree(as_text(&src), as_text(&nested), "").is_err());
        assert!(!nested.exists());
        symlink("missing", src.join("z")).unwrap();
        let err = copy().unwrap_err();
        assert!(err.to_string().contains('z'));
        fs::remove_file(src.join("z")).unwrap();
        let socket = std::os::unix::net::UnixListener::bind(src.join("socket")).unwrap();
        assert!(copy().is_err());
        drop(socket);
        fs::remove_file(src.join("socket")).unwrap();
        let bad = src.join(std::ffi::OsStr::from_bytes(&[0xff]));
        // APFS rejects non-UTF-8 names at creation. On byte-oriented
        // filesystems the copy itself must fail and reclaim its staging tree.
        match fs::write(&bad, b"bad") {
            Ok(()) => assert!(copy().is_err()),
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EILSEQ)),
        }
        assert_eq!(fs::read(src.join("a/page")).unwrap(), b"unchanged");
        assert!(!dst.exists());
        assert_eq!(tmp.path().read_dir().unwrap().count(), 2);
    }

    #[test]
    fn hard_links_are_independent_and_large_files_span_several_chunks() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join(".empty")).unwrap();
        let data = vec![12; 3 * 65536 + 19];
        fs::write(src.join("one"), &data).unwrap();
        fs::hard_link(src.join("one"), src.join("two")).unwrap();
        let stats = copy_tree(as_text(&src), as_text(&dst), "").unwrap();
        assert_eq!(
            stats,
            CopyStats {
                files: 2,
                directories: 1,
                bytes: 2 * data.len() as i64
            }
        );
        assert!(dst.join(".empty").is_dir());
        fs::write(dst.join("one"), b"changed").unwrap();
        assert_eq!(fs::read(dst.join("two")).unwrap(), data);
        assert_eq!(fs::read(src.join("one")).unwrap(), data);
    }

    #[test]
    fn cross_volume_fallback_is_opt_in_and_never_runs_on_other_errors() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join("nested/empty")).unwrap();
        fs::write(src.join("nested/page"), b"page").unwrap();
        let (a, b) = (as_text(&src), as_text(&dst));
        assert!(
            matches!(move_by(a,b,false,cross_device,||Ok(())),Err(MoveError::Before(ref e)) if e.kind()==io::ErrorKind::CrossesDevices)
        );
        assert!(
            matches!(move_by(a,b,true,|_,_|Err(io::ErrorKind::PermissionDenied.into()),||Ok(())),
                         Err(MoveError::Before(ref e)) if e.kind()==io::ErrorKind::PermissionDenied)
        );
        assert!(src.exists() && !dst.exists());
        move_by(a, b, true, cross_device, || Ok(())).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(dst.join("nested/page")).unwrap(), b"page");
        assert!(dst.join("nested/empty").is_dir());
        let to = tmp.path().join("single");
        move_by(
            as_text(&dst.join("nested/page")),
            as_text(&to),
            true,
            cross_device,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"page");
        assert!(!dst.join("nested/page").exists());
    }

    #[test]
    fn interrupted_cleanup_never_rolls_back_published_copy_or_deletes_replacements() {
        for kind in 0..4 {
            let tmp = tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");
            fs::create_dir_all(src.join("nested")).unwrap();
            let original = src.join("nested/page");
            fs::write(&original, b"page").unwrap();
            let result = move_by(as_text(&src), as_text(&dst), true, cross_device, || {
                assert_eq!(fs::read(dst.join("nested/page"))?, b"page");
                match kind {
                    0 => Err(io::ErrorKind::Interrupted.into()),
                    1 => {
                        let directory = File::open(&src)?;
                        let before = directory.metadata()?.modified()?;
                        fs::write(src.join("arrived"), b"keep")?;
                        directory.set_modified(before)
                    }
                    2 => {
                        fs::rename(&original, tmp.path().join("saved"))?;
                        fs::write(&original, b"replacement")
                    }
                    _ => {
                        fs::rename(src.join("nested"), tmp.path().join("saved"))?;
                        symlink(tmp.path().join("saved"), src.join("nested"))
                    }
                }
            });
            assert!(matches!(result, Err(MoveError::After(_))));
            assert_eq!(fs::read(dst.join("nested/page")).unwrap(), b"page");
            if kind == 1 {
                assert_eq!(fs::read(src.join("arrived")).unwrap(), b"keep");
            }
            if kind == 2 {
                assert_eq!(fs::read(original).unwrap(), b"replacement");
            } else {
                assert_eq!(fs::read(original).unwrap(), b"page");
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn real_cross_device_move_to_tmpfs_when_available() {
        let source = tempdir().unwrap();
        let Ok(dest) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if source.path().metadata().unwrap().dev() == dest.path().metadata().unwrap().dev() {
            return;
        }
        let src = source.path().join("source");
        let dst = dest.path().join("out");
        fs::write(&src, b"cross-volume").unwrap();
        assert!(
            matches!(move_path(as_text(&src),as_text(&dst),false),Err(MoveError::Before(ref e)) if e.kind()==io::ErrorKind::CrossesDevices)
        );
        move_path(as_text(&src), as_text(&dst), true).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(dst).unwrap(), b"cross-volume");
    }
}
