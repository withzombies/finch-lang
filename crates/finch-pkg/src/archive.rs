//! A source that is a `.tar.gz` archive: `url = "https://…/feathers-0.3.1.tar.gz"`.
//!
//! The installed `curl` downloads it, as the installed `git` fetches a
//! repository: the proxy, the certificates and the sign-in of the machine are
//! right there. Finch unpacks it itself, because every name has to be checked
//! before anything is written. The files get the hash that a commit with the
//! same files has, so the bytes of the archive itself do not count.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use finch_project::MANIFEST_FILE_NAME;
use finch_project::sources::store;

use crate::fetch::{Fetched, LeftOut, Written};
use crate::vendor::{Recorded, hash_of, record_path, record_text};

/// An archive that unpacks to more is refused. Go has this limit for a module.
const LIMIT: u64 = 500 * 1024 * 1024;

const BLOCK: usize = 512;

/// The first bytes of an AppleDouble file, which holds the attributes that
/// macOS keeps for another file.
const APPLE_DOUBLE: [u8; 4] = [0x00, 0x05, 0x16, 0x07];

/// Downloads and unpacks the archive at `url` into the store, unless the
/// files are not those that `expected` names.
pub(crate) fn fetch(url: &str, expected: Option<&str>) -> Result<Fetched, String> {
    let store = store().ok_or("cannot find the home folder, because `HOME` is not set")?;
    let problem = |what: &str| {
        let place = store.display().to_string();
        let what = what.to_owned();
        move |error: io::Error| format!("cannot {what} in `{place}`: {error}")
    };
    fs::create_dir_all(&store).map_err(problem("make a folder"))?;
    // Beside its final place, so that the rename at the end is one step.
    let work = tempfile::Builder::new().prefix(".new-").tempdir_in(&store);
    let work = work.map_err(problem("make a folder"))?;
    let archive = open(url, work.path())?;
    let files = work.path().join("files");
    fs::create_dir(&files).map_err(problem("make a folder"))?;
    let unzipped = flate2::read::GzDecoder::new(BufReader::new(archive));
    let mut left_out =
        unpack(unzipped, &files, LIMIT).map_err(|why| format!("cannot use {url}\n{why}"))?;
    if !left_out.attributes.is_empty() {
        eprintln!(
            "note: {} files of {url} hold attributes of macOS, such as `{}`. They are left out, as if the archive did not have them",
            left_out.attributes.len(),
            left_out.attributes.first().map_or("", String::as_str)
        );
    }
    let root = without_top_folder(&files, &mut left_out);
    if !root.join(MANIFEST_FILE_NAME).is_file() {
        let mut top: Vec<String> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        top.sort();
        let more = if top.len() > 8 { ", ..." } else { "" };
        top.truncate(8);
        return Err(format!(
            "the archive {url} has no finch.toml at its top, so it has no Finch packages\n  = note: at its top it has: {}{more}\n  = help: an archive has the files of a repository, in one folder or in none",
            top.join(", ")
        ));
    }
    if !left_out.recorded.is_empty() {
        let text = record_text(&left_out.recorded);
        fs::write(record_path(&root), text).map_err(problem("write a file"))?;
    }
    let sha256 = hash_of(&root)?;
    if let Some(expected) = expected
        && expected != sha256
    {
        return Err(format!(
            "the files of {url} are not those that finch.lock was written for\n  = note: finch.lock has the hash {expected}\n  = note: the downloaded files have {sha256}\n  = help: the archive or the lock was changed by somebody. Find out why before you trust either"
        ));
    }
    let folder = store.join(&sha256);
    // First what was left out, so that a stored copy can always be checked.
    if !left_out.recorded.is_empty() {
        fs::rename(record_path(&root), record_path(&folder)).map_err(problem("store a file"))?;
    }
    if let Err(error) = fs::rename(&root, &folder)
        // Another build stored the same files first.
        && !folder.is_dir()
    {
        return Err(problem("store the files")(error));
    }
    Ok(Fetched {
        folder: fs::canonicalize(&folder).map_err(problem("find the files"))?,
        sha256,
        left_out,
    })
}

/// The archive as a file: the one that a `file` address names, or a download.
fn open(url: &str, work: &Path) -> Result<File, String> {
    if let Some(path) = url.strip_prefix("file://") {
        return File::open(path).map_err(|error| format!("cannot read {url}: {error}"));
    }
    let file = work.join("archive");
    let mut curl = Command::new("curl");
    // Only https, also after a redirect. A private server gets the credential
    // from `~/.netrc`, and nothing ever asks at the terminal.
    curl.args(["--proto", "=https", "--proto-redir", "=https"])
        .args(["--fail", "--location", "--netrc-optional"])
        .args(["--silent", "--show-error"])
        .args(["--max-filesize", &LIMIT.to_string()])
        .arg("--output")
        .arg(&file)
        .args(["--url", url])
        .stdin(Stdio::null());
    let output = match curl.output() {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "cannot download {url}: Finch downloads an archive with the program `curl`, which is not installed"
            ));
        }
        Err(error) => return Err(format!("cannot start `curl`: {error}")),
    };
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cannot download {url}\n{}", said.trim_end()));
    }
    File::open(&file).map_err(|error| format!("cannot read the download of {url}: {error}"))
}

/// One entry of a tar archive.
struct Header {
    kind: u8,
    name: Vec<u8>,
    link: Vec<u8>,
    size: u64,
    program: bool,
}

/// The text of a field, which ends at the first NUL.
fn field(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    bytes.get(..end).unwrap_or(bytes)
}

/// A number in a header: octal digits, or bytes after a set first bit.
fn number(bytes: &[u8]) -> Option<u64> {
    if let Some((first, rest)) = bytes.split_first()
        && first & 0x80 != 0
    {
        let start = u64::from(first & 0x7f);
        return rest.iter().try_fold(start, |value, &byte| {
            value.checked_mul(256)?.checked_add(u64::from(byte))
        });
    }
    let mut digits = field(bytes)
        .iter()
        .filter(|byte| !byte.is_ascii_whitespace());
    digits.try_fold(0u64, |value, &byte| {
        let digit = char::from(byte).to_digit(8)?;
        value.checked_mul(8)?.checked_add(u64::from(digit))
    })
}

fn parse_header(block: &[u8; BLOCK]) -> Result<Header, String> {
    let part = |from: usize, to: usize| block.get(from..to).unwrap_or_default();
    let damaged = || "this is not a tar archive, or it is damaged".to_owned();
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(at, &byte)| {
            if (148..156).contains(&at) {
                32
            } else {
                u64::from(byte)
            }
        })
        .sum();
    if number(part(148, 156)) != Some(sum) {
        return Err(damaged());
    }
    let mut name = field(part(0, 100)).to_vec();
    let prefix = field(part(345, 500));
    if part(257, 262) == b"ustar" && !prefix.is_empty() {
        name = [prefix, b"/", &name].concat();
    }
    Ok(Header {
        kind: block.get(156).copied().unwrap_or(0),
        name,
        link: field(part(157, 257)).to_vec(),
        size: number(part(124, 136)).ok_or_else(damaged)?,
        program: number(part(100, 108)).ok_or_else(damaged)? & 0o111 != 0,
    })
}

/// Reads the data of an entry that is kept in memory, such as a long name.
fn data(archive: &mut impl Read, size: u64) -> Result<Vec<u8>, String> {
    // A name or a list of settings. More is not one.
    if size > 1024 * 1024 {
        return Err("the archive has a header of more than 1 MiB".to_owned());
    }
    let mut bytes = Vec::new();
    let read = archive.by_ref().take(size).read_to_end(&mut bytes);
    read.map_err(|error| format!("cannot read the archive: {error}"))?;
    skip_padding(archive, size)?;
    Ok(bytes)
}

fn skip_padding(archive: &mut impl Read, size: u64) -> Result<(), String> {
    let rest = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
    let skipped = io::copy(&mut archive.take(rest), &mut io::sink());
    skipped
        .map(drop)
        .map_err(|error| format!("cannot read the archive: {error}"))
}

/// The settings `path`, `linkpath` and `size` of a pax header.
fn pax(
    records: &[u8],
    name: &mut Option<Vec<u8>>,
    link: &mut Option<Vec<u8>>,
    size: &mut Option<u64>,
) {
    let mut rest = records;
    // Each record is `<length> <key>=<value>\n`, and the length counts all of it.
    while let Some(space) = rest.iter().position(|&byte| byte == b' ') {
        let length = std::str::from_utf8(rest.get(..space).unwrap_or_default());
        let Some(length) = length.ok().and_then(|text| text.parse::<usize>().ok()) else {
            return;
        };
        let Some(record) = rest.get(space + 1..length.saturating_sub(1)) else {
            return;
        };
        if let Some(equals) = record.iter().position(|&byte| byte == b'=') {
            let (key, value) = record.split_at(equals);
            let value = value.get(1..).unwrap_or_default();
            match key {
                b"path" => *name = Some(value.to_vec()),
                b"linkpath" => *link = Some(value.to_vec()),
                b"size" => *size = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok()),
                _ => {}
            }
        }
        rest = rest.get(length..).unwrap_or_default();
    }
}

/// The path of an entry from the root of the archive, or `None` for the
/// root itself. A path that leads out of the archive is refused.
fn clean(name: &[u8]) -> Result<Option<String>, String> {
    let shown = String::from_utf8_lossy(name);
    let Ok(name) = std::str::from_utf8(name) else {
        return Err(format!(
            "the archive has the name `{shown}`, which is not UTF-8"
        ));
    };
    if name.starts_with('/') {
        return Err(format!(
            "the archive has `{name}`, a path from the root of the disk"
        ));
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(format!(
                    "the archive has `{name}`, a path that leads out of it"
                ));
            }
            part => parts.push(part),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

/// Writes the files of a tar archive into `folder`, which is empty. Nothing
/// is written before its name is checked, and no link is made.
fn unpack(mut archive: impl Read, folder: &Path, limit: u64) -> Result<LeftOut, String> {
    let cannot = |error: io::Error| format!("cannot read the archive: {error}");
    let mut left_out = LeftOut::default();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut total = 0u64;
    let (mut long_name, mut long_link, mut long_size) = (None, None, None);
    loop {
        let mut block = [0u8; BLOCK];
        match archive.read_exact(&mut block) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(cannot(error)),
        }
        // Two empty blocks end an archive.
        if block.iter().all(|&byte| byte == 0) {
            break;
        }
        let header = parse_header(&block)?;
        match header.kind {
            b'x' => {
                let records = data(&mut archive, header.size)?;
                pax(&records, &mut long_name, &mut long_link, &mut long_size);
                continue;
            }
            // Settings for the whole archive, such as the commit that `git archive` notes.
            b'g' => {
                data(&mut archive, header.size)?;
                continue;
            }
            b'L' | b'K' => {
                let name = field(&data(&mut archive, header.size)?).to_vec();
                let slot = if header.kind == b'L' {
                    &mut long_name
                } else {
                    &mut long_link
                };
                *slot = Some(name);
                continue;
            }
            _ => {}
        }
        let name = long_name.take().unwrap_or(header.name);
        let link = long_link.take().unwrap_or(header.link);
        let size = long_size.take().unwrap_or(header.size);
        let Some(path) = clean(&name)? else {
            skip(&mut archive, size)?;
            continue;
        };
        match header.kind {
            b'5' => {
                skip(&mut archive, size)?;
                continue;
            }
            b'2' => {
                same_name(&mut seen, &path)?;
                left_out.links.push(path.clone());
                left_out.recorded.push(Recorded {
                    letter: b'l',
                    path,
                    content: link,
                });
                skip(&mut archive, size)?;
                continue;
            }
            0 | b'0' | b'7' => {}
            kind => {
                let what = match kind {
                    b'1' => "a hard link",
                    b'3' | b'4' => "a device",
                    b'6' => "a pipe",
                    _ => "of a kind that Finch does not know",
                };
                return Err(format!(
                    "the archive has `{path}`, which is {what}. A source has files, folders and symbolic links"
                ));
            }
        }
        // The `tar` of macOS stores the attributes of `x` in a file `._x`
        // beside it. Such a file is known by its first bytes, not its name.
        let base = path.rsplit('/').next().unwrap_or(&path);
        let mut start = Vec::new();
        if base.starts_with("._") {
            let read = (&mut archive).take(size.min(4)).read_to_end(&mut start);
            read.map_err(cannot)?;
            if start == APPLE_DOUBLE {
                skip_rest(&mut archive, size, 4)?;
                left_out.attributes.push(path);
                continue;
            }
        }
        same_name(&mut seen, &path)?;
        total = total.saturating_add(size);
        if total > limit {
            return Err(format!(
                "the archive unpacks to more than {} MiB, which is the limit for a source",
                limit / (1024 * 1024)
            ));
        }
        let failed = |error: io::Error| format!("cannot write `{path}` of the archive: {error}");
        let target = folder.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        // `create_new` also refuses two names that this disk takes for one.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if header.program { 0o555 } else { 0o444 })
            .open(&target)
            .map_err(failed)?;
        let mut file = Written::new(file);
        file.write_all(&start).map_err(failed)?;
        let rest = size - start.len() as u64;
        let copied = io::copy(&mut (&mut archive).take(rest), &mut file).map_err(failed)?;
        if copied != rest {
            return Err("the archive ends in the middle of a file".to_owned());
        }
        file.flush().map_err(failed)?;
        if file.finish().map_err(failed)? {
            left_out.large.push(path.clone());
        }
        skip_padding(&mut archive, size)?;
    }
    Ok(left_out)
}

/// Skips an entry of which `read` bytes were taken already.
fn skip_rest(archive: &mut impl Read, size: u64, read: u64) -> Result<(), String> {
    let skipped = io::copy(&mut archive.by_ref().take(size - read), &mut io::sink());
    skipped.map_err(|error| format!("cannot read the archive: {error}"))?;
    skip_padding(archive, size)
}

fn skip(archive: &mut impl Read, size: u64) -> Result<(), String> {
    let skipped = io::copy(&mut archive.by_ref().take(size), &mut io::sink());
    skipped.map_err(|error| format!("cannot read the archive: {error}"))?;
    skip_padding(archive, size)
}

/// Refuses a name that is there already, also in other letter case, and a
/// file where a folder is.
fn same_name(seen: &mut BTreeMap<String, String>, path: &str) -> Result<(), String> {
    let ends: Vec<usize> = path.match_indices('/').map(|(at, _)| at).collect();
    for end in &ends {
        let name = path.get(..*end).unwrap_or(path);
        let first = seen
            .entry(name.to_lowercase())
            .or_insert_with(|| name.to_owned());
        if first != name {
            return Err(format!(
                "the archive has `{first}` and `{name}`, which are the same file on many disks"
            ));
        }
    }
    // A folder may come again. A file may not, and not under a folder's name.
    let mut file = path.to_lowercase();
    file.push('\n');
    let taken = seen.contains_key(&path.to_lowercase()) || seen.contains_key(&file);
    if taken {
        return Err(format!(
            "the archive has `{path}` twice, or with other capital letters"
        ));
    }
    seen.insert(file, path.to_owned());
    for end in ends {
        let folder = path.get(..end).unwrap_or(path).to_lowercase() + "\n";
        if seen.contains_key(&folder) {
            return Err(format!("the archive has `{path}` in a file"));
        }
    }
    Ok(())
}

/// Most archives have one folder that holds everything, such as
/// `feathers-0.3.1/`. The source is then that folder.
fn without_top_folder(files: &Path, left_out: &mut LeftOut) -> PathBuf {
    let entries: Vec<_> = fs::read_dir(files)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    let [only] = entries.as_slice() else {
        return files.to_path_buf();
    };
    let top = only.file_name();
    let (Some(top), true) = (top.to_str(), only.path().is_dir()) else {
        return files.to_path_buf();
    };
    let inside = format!("{top}/");
    if !left_out
        .recorded
        .iter()
        .all(|part| part.path.starts_with(&inside))
    {
        return files.to_path_buf();
    }
    let strip = |path: &mut String| {
        if let Some(rest) = path.strip_prefix(&inside) {
            *path = rest.to_owned();
        }
    };
    left_out.links.iter_mut().for_each(strip);
    left_out.large.iter_mut().for_each(strip);
    left_out
        .recorded
        .iter_mut()
        .for_each(|part| strip(&mut part.path));
    only.path()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One header block, and the data with its padding.
    fn entry(name: &str, kind: u8, mode: &str, content: &[u8], link: &str) -> Vec<u8> {
        let mut block = [0u8; BLOCK];
        fn put(block: &mut [u8; BLOCK], at: usize, text: &[u8]) {
            for (offset, byte) in text.iter().enumerate() {
                block[at + offset] = *byte;
            }
        }
        put(&mut block, 0, name.as_bytes());
        put(&mut block, 100, mode.as_bytes());
        put(
            &mut block,
            124,
            format!("{:011o}", content.len()).as_bytes(),
        );
        put(&mut block, 156, &[kind]);
        put(&mut block, 157, link.as_bytes());
        put(&mut block, 257, b"ustar");
        put(&mut block, 148, b"        ");
        let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
        put(&mut block, 148, format!("{sum:06o}\0 ").as_bytes());
        let mut bytes = block.to_vec();
        bytes.extend_from_slice(content);
        bytes.resize(bytes.len().next_multiple_of(BLOCK), 0);
        bytes
    }

    fn file(name: &str, content: &str) -> Vec<u8> {
        entry(name, b'0', "0000644", content.as_bytes(), "")
    }

    fn unpacked(parts: &[Vec<u8>]) -> Result<(tempfile::TempDir, LeftOut), String> {
        let folder = tempfile::tempdir().unwrap();
        let mut bytes = parts.concat();
        bytes.extend_from_slice(&[0; 2 * BLOCK]);
        let left_out = unpack(bytes.as_slice(), folder.path(), LIMIT)?;
        Ok((folder, left_out))
    }

    fn refused(parts: &[Vec<u8>]) -> String {
        unpacked(parts).map(drop).unwrap_err()
    }

    #[test]
    fn files_are_written_and_links_are_recorded() {
        let long = "x".repeat(120);
        let record = format!(" path=top/{long}\n");
        let pax = format!("{}{record}", record.len() + 3);
        let (folder, mut left_out) = unpacked(&[
            entry(
                "pax_global_header",
                b'g',
                "0000644",
                b"52 comment=abc\n",
                "",
            ),
            entry("top/", b'5', "0000755", b"", ""),
            file("top/finch.toml", "[package]\n"),
            entry("top/run", b'0', "0000755", b"#!/bin/sh\n", ""),
            entry("top/notes", b'2', "0000777", b"", "finch.toml"),
            entry("x", b'x', "0000644", pax.as_bytes(), ""),
            file("short", "long name"),
            file("./top/./src//lib.finch", "pub"),
        ])
        .unwrap();
        let root = without_top_folder(folder.path(), &mut left_out);
        assert_eq!(root, folder.path().join("top"));
        assert_eq!(
            fs::read_to_string(root.join("finch.toml")).unwrap(),
            "[package]\n"
        );
        assert_eq!(fs::read_to_string(root.join(&long)).unwrap(), "long name");
        assert_eq!(
            fs::read_to_string(root.join("src/lib.finch")).unwrap(),
            "pub"
        );
        let mode = |name: &str| fs::metadata(root.join(name)).unwrap().permissions();
        assert!(std::os::unix::fs::PermissionsExt::mode(&mode("run")) & 0o111 != 0);
        assert!(mode("finch.toml").readonly());
        assert!(!root.join("notes").exists());
        assert_eq!(left_out.links, ["notes"]);
        let recorded = Recorded {
            letter: b'l',
            path: "notes".to_owned(),
            content: b"finch.toml".to_vec(),
        };
        assert_eq!(left_out.recorded, [recorded]);
    }

    #[test]
    fn a_name_is_checked_before_anything_is_written() {
        let out = refused(&[file("top/../../etc/passwd", "x")]);
        assert!(out.contains("a path that leads out of it"), "{out}");
        let root = refused(&[file("/etc/passwd", "x")]);
        assert!(root.contains("a path from the root of the disk"), "{root}");
        let case = refused(&[file("src/a.finch", ""), file("SRC/b.finch", "")]);
        assert!(
            case.contains("`src` and `SRC`, which are the same file"),
            "{case}"
        );
        let twice = refused(&[file("a", ""), file("A", "")]);
        assert!(
            twice.contains("`A` twice, or with other capital letters"),
            "{twice}"
        );
        let under = refused(&[file("a", ""), file("a/b", "")]);
        assert!(under.contains("`a/b` in a file"), "{under}");
        // A link is never made, so nothing can be written through one.
        let (folder, _) = unpacked(&[entry("a", b'2', "0000777", b"", "/tmp")]).unwrap();
        assert!(!folder.path().join("a").exists());
        let through = refused(&[entry("a", b'2', "0000777", b"", "/tmp"), file("a/b", "")]);
        assert!(
            through.contains("twice") || through.contains("in a file"),
            "{through}"
        );
        let hard = refused(&[entry("a", b'1', "0000644", b"", "b")]);
        assert!(hard.contains("`a`, which is a hard link"), "{hard}");
        let mut damaged = file("a", "x");
        damaged[3] = b'!';
        assert!(refused(&[damaged]).contains("not a tar archive"));
    }

    #[test]
    fn a_large_archive_is_refused_and_only_one_top_folder_is_taken_off() {
        // The size in a header counts before a byte of the file is written.
        let big = [file("a", "12345"), file("b", "123456")].concat();
        let folder = tempfile::tempdir().unwrap();
        let refused = unpack(big.as_slice(), folder.path(), 10)
            .map(drop)
            .unwrap_err();
        assert!(refused.contains("unpacks to more than 0 MiB"), "{refused}");
        assert!(!folder.path().join("b").exists());

        for parts in [
            vec![file("finch.toml", ""), file("src/lib.finch", "")],
            vec![file("one/finch.toml", ""), file("two/finch.toml", "")],
            vec![file("one", "")],
        ] {
            let (folder, mut left_out) = unpacked(&parts).unwrap();
            assert_eq!(
                without_top_folder(folder.path(), &mut left_out),
                folder.path()
            );
        }
    }

    #[test]
    fn attribute_files_of_macos_are_left_out() {
        let attributes = [&APPLE_DOUBLE[..], b"\0\0Mac OS X"].concat();
        let apple = |name: &str| entry(name, b'0', "0000644", &attributes, "");
        let (folder, mut left_out) = unpacked(&[
            apple("._top"),
            file("top/finch.toml", ""),
            apple("top/._finch.toml"),
            // A file of the source that only has such a name stays.
            file("top/._notes", "ours"),
            file("top/._x", ""),
        ])
        .unwrap();
        assert_eq!(left_out.attributes, ["._top", "top/._finch.toml"]);
        let root = without_top_folder(folder.path(), &mut left_out);
        assert_eq!(root, folder.path().join("top"));
        assert_eq!(fs::read_to_string(root.join("._notes")).unwrap(), "ours");
        assert!(root.join("._x").is_file() && !root.join("._finch.toml").exists());
    }

    #[test]
    fn numbers_in_a_header_have_two_forms() {
        assert_eq!(number(b"0000644\0"), Some(0o644));
        assert_eq!(number(b"     17 "), Some(0o17));
        assert_eq!(number(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]), Some(256));
        assert_eq!(number(b"9"), None);
    }
}
