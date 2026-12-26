//! `finch vendor`: copies the repositories that `finch.lock` names into
//! `vendor/<sha256>/` of the project. A build reads a copy there before
//! `~/.finch/sources`, and only if it has the hash that the lock names.
//!
//! The hash also covers what Finch does not write to the disk: the targets
//! of symbolic links and the commits of submodules. They are kept in a file
//! beside the copy, `<sha256>.left-out`, so that the hash can be computed
//! again from the disk alone.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use finch_bindgen::sources::{LOCK_FILE_NAME, Lock, VENDOR_DIR, store};
use sha2::{Digest, Sha256};

use crate::AppError;
use crate::edit::{failed, project, sources_of};

/// `finch vendor`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VendorArgs {
    pub manifest_path: Option<PathBuf>,
}

/// A part of a commit that is hashed and not written as a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recorded {
    /// `l` for a symbolic link and `s` for a submodule.
    pub(crate) letter: u8,
    pub(crate) path: String,
    pub(crate) content: Vec<u8>,
}

/// The first bytes of what is hashed for a repository.
pub(crate) const HASH_START: &[u8] = b"finch sources 1\n";

/// What is hashed before the bytes of one entry.
pub(crate) fn hash_head(hash: &mut Sha256, letter: u8, path: &str, length: u64) {
    hash.update([letter]);
    hash.update((path.len() as u64).to_le_bytes());
    hash.update(length.to_le_bytes());
    hash.update(path.as_bytes());
}

/// The file beside a copy that has what was left out of it.
pub(crate) fn record_path(copy: &Path) -> PathBuf {
    let mut name = copy.file_name().unwrap_or_default().to_os_string();
    name.push(".left-out");
    copy.with_file_name(name)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| {
        char::from(c)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        })
        .collect()
}

/// One line for each part: the letter, the path and the content, in hex.
pub(crate) fn record_text(recorded: &[Recorded]) -> String {
    let line = |part: &Recorded| {
        let letter = char::from(part.letter);
        format!(
            "{letter} {} {}\n",
            hex(part.path.as_bytes()),
            hex(&part.content)
        )
    };
    recorded.iter().map(line).collect()
}

fn read_record(path: &Path) -> Result<Vec<Recorded>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read `{}`: {error}", path.display())),
    };
    let line = |line: &str| {
        let mut parts = line.split(' ');
        let (letter, path, content) = (parts.next()?, parts.next()?, parts.next()?);
        let letter = *letter
            .as_bytes()
            .first()
            .filter(|l| matches!(l, b'l' | b's'))?;
        Some(Recorded {
            letter,
            path: String::from_utf8(unhex(path)?).ok()?,
            content: unhex(content)?,
        })
    };
    let all: Option<Vec<Recorded>> = text.lines().map(line).collect();
    all.ok_or_else(|| format!("`{}` is not a list of what was left out", path.display()))
}

enum Part {
    File {
        program: bool,
        length: u64,
        at: PathBuf,
    },
    Recorded(u8, Vec<u8>),
}

fn walk(folder: &Path, inside: &str, parts: &mut Vec<(String, Part)>) -> Result<(), String> {
    let cannot = |error: io::Error| format!("cannot read `{}`: {error}", folder.display());
    for entry in fs::read_dir(folder).map_err(cannot)? {
        let entry = entry.map_err(cannot)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(format!(
                "`{}` has a name that is not UTF-8",
                entry.path().display()
            ));
        };
        let path = if inside.is_empty() {
            name.to_owned()
        } else {
            format!("{inside}/{name}")
        };
        let meta = entry.metadata().map_err(cannot)?;
        if meta.is_dir() {
            walk(&entry.path(), &path, parts)?;
        } else if meta.is_file() {
            let part = Part::File {
                program: meta.permissions().mode() & 0o111 != 0,
                length: meta.len(),
                at: entry.path(),
            };
            parts.push((path, part));
        } else {
            return Err(format!("`{path}` is not a file or a folder"));
        }
    }
    Ok(())
}

/// The hash of a copy as `finch.lock` has it, computed from the files on the
/// disk and from what was left out of them.
pub(crate) fn hash_of(copy: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    walk(copy, "", &mut parts)?;
    for part in read_record(&record_path(copy))? {
        parts.push((part.path, Part::Recorded(part.letter, part.content)));
    }
    parts.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut hash = Sha256::new();
    hash.update(HASH_START);
    let mut buffer = vec![0; 64 * 1024];
    for (path, part) in &parts {
        match part {
            Part::Recorded(letter, content) => {
                hash_head(&mut hash, *letter, path, content.len() as u64);
                hash.update(content);
            }
            Part::File {
                program,
                length,
                at,
            } => {
                let cannot = |error: io::Error| format!("cannot read `{}`: {error}", at.display());
                hash_head(&mut hash, if *program { b'x' } else { b'f' }, path, *length);
                let mut file = fs::File::open(at).map_err(cannot)?;
                loop {
                    let count = file.read(&mut buffer).map_err(cannot)?;
                    match buffer.get(..count) {
                        Some(bytes) if count > 0 => hash.update(bytes),
                        _ => break,
                    }
                }
            }
        }
    }
    Ok(hex(&hash.finalize()))
}

/// The copy in `vendor` of the project, if it is there. It is an error if
/// the copy does not have the files that the lock names.
pub(crate) fn checked(root: &Path, name: &str, sha256: &str) -> Result<Option<PathBuf>, String> {
    let copy = root.join(VENDOR_DIR).join(sha256);
    if !copy.is_dir() {
        return Ok(None);
    }
    let found = hash_of(&copy)?;
    if found != sha256 {
        return Err(format!(
            "`{VENDOR_DIR}/{sha256}` does not have the files that {LOCK_FILE_NAME} names for `{name}`\n  = note: its files have the hash {found}\n  = help: `finch vendor` writes the copy again. To change a library, use a fork or a folder in finch.local.toml"
        ));
    }
    let copy = fs::canonicalize(&copy);
    copy.map(Some)
        .map_err(|e| format!("cannot find `{VENDOR_DIR}/{sha256}`: {e}"))
}

fn copy_folder(from: &Path, to: &Path) -> io::Result<u64> {
    fs::create_dir(to)?;
    let mut count = 0;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            count += copy_folder(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
            count += 1;
        }
    }
    Ok(count)
}

fn is_hash(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Copies what the lock names into `vendor`, and removes the copies there
/// that it names no more. `fetch` downloads and locks first.
pub(crate) fn vendor(
    cwd: &Path,
    args: &VendorArgs,
    fetch: impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    fetch()?;
    let (_, manifest) = project(cwd, args.manifest_path.as_deref())?;
    let root = manifest.parent().unwrap_or(cwd);
    let named = sources_of(&manifest)?;
    let lock = Lock::read(root).map_err(failed)?;
    let folder = root.join(VENDOR_DIR);
    let cannot = |what: &str| {
        let what = what.to_owned();
        let place = folder.display().to_string();
        move |error: io::Error| failed(format!("cannot {what} in `{place}`: {error}"))
    };
    let store =
        store().ok_or_else(|| failed("cannot find the home folder, because `HOME` is not set"))?;
    let mut kept = BTreeSet::new();
    for entry in lock.sources() {
        let sha256 = entry.sha256.as_str();
        let name = named
            .iter()
            .find(|(_, spec)| lock.entry(spec) == Some(entry));
        let name = name.map_or(entry.git.as_str(), |(name, _)| name.as_str());
        kept.insert(sha256.to_owned());
        let target = folder.join(sha256);
        if target.is_dir() && hash_of(&target).is_ok_and(|found| found == sha256) {
            eprintln!("   Unchanged {name} in {VENDOR_DIR}/{sha256}");
            continue;
        }
        let stored = store.join(sha256);
        match hash_of(&stored) {
            Ok(found) if found == sha256 => {}
            Ok(_) | Err(_) if !stored.is_dir() => {
                return Err(failed(format!(
                    "the files of `{name}` are not in `{}`\n  = help: `finch fetch` downloads them",
                    store.display()
                )));
            }
            Ok(_) => {
                return Err(failed(format!(
                    "`{}` does not have the files that {LOCK_FILE_NAME} names for `{name}`\n  = help: remove that folder and run `finch fetch`. A copy that an older Finch stored cannot be checked if its repository has symbolic links or submodules",
                    stored.display()
                )));
            }
            Err(error) => return Err(failed(error)),
        }
        fs::create_dir_all(&folder).map_err(cannot("make the folder"))?;
        // Beside its final place, so that a copy is whole or not there.
        let work = tempfile::Builder::new().prefix(".new-").tempdir_in(&folder);
        let work = work.map_err(cannot("make a folder"))?;
        let files = work.path().join("files");
        let count = copy_folder(&stored, &files).map_err(cannot("copy the files"))?;
        if target.exists() {
            fs::remove_dir_all(&target).map_err(cannot("remove the old copy"))?;
        }
        let record = record_path(&stored);
        if record.is_file() {
            fs::copy(&record, record_path(&target)).map_err(cannot("copy the files"))?;
        }
        fs::rename(&files, &target).map_err(cannot("store the files"))?;
        eprintln!("    Vendored {name} in {VENDOR_DIR}/{sha256} ({count} files)");
    }
    // Other things in `vendor` are not Finch's.
    if let Ok(entries) = fs::read_dir(&folder) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let hash = name.strip_suffix(".left-out").unwrap_or(name);
            if !is_hash(hash) || kept.contains(hash) {
                continue;
            }
            let path = entry.path();
            let removed = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            removed.map_err(cannot("remove an old copy"))?;
            if path.is_dir() || !name.ends_with(".left-out") {
                eprintln!("     Removed {VENDOR_DIR}/{name}, which {LOCK_FILE_NAME} names no more");
            }
        }
    }
    if kept.is_empty() {
        eprintln!("     Nothing to copy: {LOCK_FILE_NAME} names no repository");
    } else {
        eprintln!(
            "        Next commit `{VENDOR_DIR}`. A build reads these copies before `{}`, and checks them against {LOCK_FILE_NAME}",
            store.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_left_out_is_read_as_it_was_written() {
        let parts = vec![
            Recorded {
                letter: b'l',
                path: "docs/a b\n.md".to_owned(),
                content: b"../README.md".to_vec(),
            },
            Recorded {
                letter: b's',
                path: "lib".to_owned(),
                content: Vec::new(),
            },
        ];
        let folder = tempfile::tempdir().unwrap();
        let copy = folder.path().join("abc");
        fs::write(record_path(&copy), record_text(&parts)).unwrap();
        assert_eq!(record_path(&copy), folder.path().join("abc.left-out"));
        assert_eq!(read_record(&record_path(&copy)).unwrap(), parts);
        fs::write(record_path(&copy), "l zz 00\n").unwrap();
        assert!(read_record(&record_path(&copy)).is_err());
        assert_eq!(
            read_record(&folder.path().join("none")).unwrap(),
            Vec::new()
        );
    }
}
