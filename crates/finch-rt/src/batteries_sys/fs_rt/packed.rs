//! The files that the build put into the program. `finch_abi::packed` describes the
//! table, and `finch-codegen` writes it. It never changes, so any number of tasks
//! read it at once without a lock. The system loads a page when it is first read,
//! which can wait for the disk.
//!
//! Finch names a table by its index in the list that `main` hands over. The addresses
//! stay in this file.

use std::sync::OnceLock;

use finch_abi::packed::{ENTRY, HEAD, MAGIC, WORD};

use super::{Handle, invalid};
use crate::batteries::wire::alloc_ok_wire;
use crate::batteries_sys::wire_sys::{
    FS_ERR_IS_DIRECTORY, FS_ERR_NOT_DIRECTORY, FS_ERR_NOT_FOUND, FS_ERR_OTHER, encode_fs_list_dir,
    encode_fs_metadata_absent, encode_fs_metadata_present,
};

type Failure = (u8, String);
const FILE: u8 = 1;
const DIRECTORY: u8 = 2;

/// The tables of the program, in the order of the compiler's list. `main` sets them
/// before a task starts, and nothing changes them after that.
static TABLES: OnceLock<Box<[Table]>> = OnceLock::new();

/// Takes over the list of the tables in this program. Only the first list counts.
/// The `main` of a program with packed files calls it, and nobody else does.
///
/// # Safety
/// `list` is readable for `count` addresses, and [`Table::at`] accepts each of them.
// SAFETY: The shared ABI registry reserves this symbol. Only the `main` that the
// compiler writes calls it, with the list that it wrote.
// KANI: proof_packed_table_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_packed_files(list: *const *const u8, count: usize) {
    // SAFETY: The caller promises the same.
    // KANI: proof_packed_table_bounds
    let tables = unsafe { listed(list, count) };
    let _ = TABLES.set(tables);
}

/// # Safety
/// As for [`rt_packed_files`].
// SAFETY: The only production caller passes on its own contract.
// KANI: proof_packed_table_bounds
pub(crate) unsafe fn listed(list: *const *const u8, count: usize) -> Box<[Table]> {
    let table = |index| {
        // SAFETY: The index is below `count`, and each address starts a table or is null.
        // KANI: proof_packed_table_bounds
        unsafe { Table::at(list.add(index).read()) }
    };
    (0..count).map(table).collect()
}

/// The table that Finch means. An index that is not in the list gives the empty table,
/// which every operation answers with an error.
pub(super) fn table(index: i64) -> Table {
    Table::pick(TABLES.get().map_or(&[], |tables| tables), index)
}

/// The bytes of a whole table. Everything else reads them with checks.
#[derive(Clone, Copy)]
pub(crate) struct Table(&'static [u8]);

impl Table {
    /// # Safety
    /// `address` is null or the start of a table that `packed_object` wrote. It is
    /// readable for the length in its head and nobody changes it while the program runs.
    // SAFETY: The addresses come from the list that the compiler wrote, never from Finch.
    // KANI: proof_packed_table_bounds
    pub(crate) unsafe fn at(address: *const u8) -> Self {
        if address.is_null() {
            return Self(&[]);
        }
        // SAFETY: Each table has a head, and an array of bytes needs no alignment.
        // KANI: proof_packed_table_bounds
        let head = unsafe { address.cast::<[u8; HEAD]>().read() };
        match word(&head, WORD) {
            Some(length) if head.starts_with(&MAGIC) => {
                // SAFETY: The table is readable for the length that it names, and
                // stays as it is for as long as the program runs.
                // KANI: proof_packed_table_bounds
                Self(unsafe { core::slice::from_raw_parts(address, length) })
            }
            _ => Self(&[]),
        }
    }

    pub(crate) fn pick(tables: &[Self], index: i64) -> Self {
        let index = usize::try_from(index).ok();
        let table = index.and_then(|index| tables.get(index));
        table.copied().unwrap_or(Self(&[]))
    }

    #[cfg(any(kani, feature = "kani-check"))]
    pub(crate) fn contents(self) -> &'static [u8] {
        self.0
    }

    fn count(self) -> Result<usize, Failure> {
        word(self.0, 2 * WORD).ok_or_else(damaged)
    }

    /// The part of the table whose place and length are in the entry at `index`.
    fn part(self, index: usize, field: usize) -> Option<&'static [u8]> {
        let at = index.checked_mul(ENTRY)?.checked_add(HEAD + field * WORD)?;
        let start = word(self.0, at)?;
        let end = start.checked_add(word(self.0, at + WORD)?)?;
        self.0.get(start..end)
    }

    fn name(self, index: usize) -> Result<&'static [u8], Failure> {
        self.part(index, 0).ok_or_else(damaged)
    }

    /// The first entry whose name is not before `name`.
    fn position(self, name: &[u8]) -> Result<usize, Failure> {
        let (mut low, mut high) = (0, self.count()?);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.name(middle)? < name {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    fn file(self, name: &str) -> Result<Option<&'static [u8]>, Failure> {
        let index = self.position(name.as_bytes())?;
        if index >= self.count()? || self.name(index)? != name.as_bytes() {
            return Ok(None);
        }
        self.part(index, 2).map(Some).ok_or_else(damaged)
    }

    /// The first entry below a folder, which is there only if it has files.
    fn below(self, prefix: &str) -> Result<Option<usize>, Failure> {
        let index = self.position(prefix.as_bytes())?;
        let found = index < self.count()? && self.name(index)?.starts_with(prefix.as_bytes());
        Ok(found.then_some(index))
    }

    /// Why there is nothing with this name.
    fn missing(self, name: &str) -> Failure {
        for (end, _) in name.match_indices('/') {
            if matches!(self.file(&name[..end]), Ok(Some(_))) {
                return (FS_ERR_NOT_DIRECTORY, name[..end].to_owned());
            }
        }
        (FS_ERR_NOT_FOUND, name.to_owned())
    }

    /// Up to `limit` bytes of a file, beginning at `from`. After its end there are none.
    fn bytes(self, name: &str, from: i64, limit: i64) -> Result<&'static [u8], Failure> {
        let (Ok(from), Ok(limit)) = (usize::try_from(from), usize::try_from(limit)) else {
            return Err(invalid("a place in a file is never negative"));
        };
        let Some(content) = self.file(name)? else {
            return Err(match self.below(&format!("{name}/"))? {
                Some(_) => (FS_ERR_IS_DIRECTORY, name.to_owned()),
                None => self.missing(name),
            });
        };
        let rest = content.get(from..).unwrap_or_default();
        Ok(&rest[..rest.len().min(limit)])
    }

    /// Whether a name is a file or a folder, and the length of a file. "" is the whole
    /// table. `None` means that there is nothing with this name.
    fn find(self, name: &str) -> Result<Option<(u8, usize)>, Failure> {
        if name.is_empty() {
            return self.count().map(|_| Some((DIRECTORY, 0)));
        }
        if let Some(content) = self.file(name)? {
            return Ok(Some((FILE, content.len())));
        }
        if self.below(&format!("{name}/"))?.is_some() {
            return Ok(Some((DIRECTORY, 0)));
        }
        match self.missing(name) {
            (FS_ERR_NOT_FOUND, _) => Ok(None),
            failure => Err(failure),
        }
    }

    /// The files and folders directly in a folder, by name. "" is the whole table.
    fn list(self, name: &str) -> Result<Vec<(u8, String)>, Failure> {
        let prefix = match name {
            "" => String::new(),
            _ => format!("{name}/"),
        };
        let mut entries: Vec<(u8, String)> = Vec::new();
        let first = match self.below(&prefix)? {
            Some(first) => first,
            None if self.file(name)?.is_some() => {
                return Err((FS_ERR_NOT_DIRECTORY, name.to_owned()));
            }
            None if name.is_empty() => 0,
            None => return Err(self.missing(name)),
        };
        for index in first..self.count()? {
            let Some(rest) = self.name(index)?.strip_prefix(prefix.as_bytes()) else {
                break;
            };
            let rest = core::str::from_utf8(rest).map_err(|_| damaged())?;
            let (kind, part) = match rest.split_once('/') {
                Some((folder, _)) => (DIRECTORY, folder),
                None => (FILE, rest),
            };
            // All files of a folder stand together.
            if entries.last().is_none_or(|(_, last)| last != part) {
                entries.push((kind, part.to_owned()));
            }
        }
        entries.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        Ok(entries)
    }
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..)?.first_chunk::<WORD>()?;
    usize::try_from(u64::from_le_bytes(*bytes)).ok()
}

fn damaged() -> Failure {
    (
        FS_ERR_OTHER,
        "the files in this program are damaged".to_owned(),
    )
}

pub(super) fn bytes(table: Table, name: &str, from: i64, limit: i64) -> Result<Handle, Failure> {
    Ok(alloc_ok_wire(table.bytes(name, from, limit)?))
}

pub(super) fn list(table: Table, name: &str) -> Result<Vec<u8>, Failure> {
    encode_fs_list_dir(&table.list(name)?).map_err(invalid)
}

/// In the wire form of `fs.metadata`. Nobody can write to a packed file, and no time is
/// known when it changed.
pub(super) fn metadata(table: Table, name: &str) -> Result<[u8; 27], Failure> {
    Ok(match table.find(name)? {
        None => encode_fs_metadata_absent(),
        Some((FILE, size)) => encode_fs_metadata_present(FILE, size as u64, 0o444, 0, 0),
        Some((kind, _)) => encode_fs_metadata_present(kind, 0, 0o555, 0, 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tables of a program stay for as long as it runs.
    fn keep(bytes: Vec<u8>) -> &'static [u8] {
        static KEPT: std::sync::Mutex<Vec<&'static [u8]>> = std::sync::Mutex::new(Vec::new());
        let bytes: &'static [u8] = bytes.leak();
        KEPT.lock().expect("no test stops here").push(bytes);
        bytes
    }

    /// Written by hand, so that it does not repeat a mistake of the packer.
    fn table(files: &[(&str, &[u8])]) -> Table {
        let names: usize = files.iter().map(|f| f.0.len()).sum();
        let (mut name_at, mut content_at) = (HEAD + ENTRY * files.len(), 0);
        content_at += name_at + names;
        let mut out = MAGIC.to_vec();
        let contents: usize = files.iter().map(|f| f.1.len()).sum();
        let mut word = |n: usize| out.extend_from_slice(&(n as u64).to_le_bytes());
        word(content_at + contents);
        word(files.len());
        for (name, bytes) in files {
            for n in [name_at, name.len(), content_at, bytes.len()] {
                word(n);
            }
            name_at += name.len();
            content_at += bytes.len();
        }
        files
            .iter()
            .for_each(|f| out.extend_from_slice(f.0.as_bytes()));
        files.iter().for_each(|f| out.extend_from_slice(f.1));
        let bytes = keep(out);
        // SAFETY: The bytes above are a whole table, and are never freed.
        // KANI: proof_packed_table_bounds
        unsafe { Table::at(bytes.as_ptr()) }
    }

    fn birds() -> Table {
        table(&[
            ("a-b", b"1"),
            ("a.txt", b""),
            ("a/deep/x", b"xyz"),
            ("a/y", b"yy"),
            ("robin", b"tweet"),
        ])
    }

    fn code<T: std::fmt::Debug>(result: Result<T, Failure>) -> u8 {
        result.expect_err("an error").0
    }

    #[test]
    fn files_are_found_by_name_and_read_in_parts() {
        let all = i64::MAX;
        assert_eq!(birds().bytes("robin", 0, all), Ok(b"tweet".as_slice()));
        assert_eq!(birds().bytes("robin", 2, 2), Ok(b"ee".as_slice()));
        assert_eq!(birds().bytes("a/deep/x", 0, all), Ok(b"xyz".as_slice()));
        for from in [5, 6, all] {
            assert_eq!(birds().bytes("robin", from, all), Ok(b"".as_slice()));
        }
        assert_eq!(birds().bytes("a.txt", 0, all), Ok(b"".as_slice()));
        assert_eq!(code(birds().bytes("robin", -1, 1)), 5);
        for name in ["", "a-", "robins", "zebra", "a/deep/x2", "b/c"] {
            assert_eq!(
                code(birds().bytes(name, 0, all)),
                FS_ERR_NOT_FOUND,
                "{name}"
            );
        }
        assert_eq!(code(birds().bytes("a", 0, all)), FS_ERR_IS_DIRECTORY);
        assert_eq!(code(birds().bytes("a/deep", 0, all)), FS_ERR_IS_DIRECTORY);
        assert_eq!(code(birds().bytes("robin/x", 0, all)), FS_ERR_NOT_DIRECTORY);
    }

    #[test]
    fn a_folder_lists_what_is_directly_in_it() {
        let entries = |name: &str| birds().list(name).expect("a folder");
        let at = |kind: u8, name: &str| (kind, name.to_owned());
        assert_eq!(
            entries(""),
            [at(2, "a"), at(1, "a-b"), at(1, "a.txt"), at(1, "robin")]
        );
        assert_eq!(entries("a"), [at(2, "deep"), at(1, "y")]);
        assert_eq!(entries("a/deep"), [at(1, "x")]);
        assert_eq!(code(birds().list("robin")), FS_ERR_NOT_DIRECTORY);
        assert_eq!(code(birds().list("robin/x")), FS_ERR_NOT_DIRECTORY);
        assert_eq!(code(birds().list("b")), FS_ERR_NOT_FOUND);
        assert_eq!(table(&[]).list(""), Ok(vec![]));
    }

    #[test]
    fn a_name_is_a_file_a_folder_or_nothing() {
        let find = |name: &str| birds().find(name);
        assert_eq!(find("robin"), Ok(Some((FILE, 5))));
        assert_eq!(find("a.txt"), Ok(Some((FILE, 0))));
        assert_eq!(find("a/deep/x"), Ok(Some((FILE, 3))));
        for folder in ["", "a", "a/deep"] {
            assert_eq!(find(folder), Ok(Some((DIRECTORY, 0))), "{folder}");
        }
        for name in ["a-", "robins", "a/dee", "b/c"] {
            assert_eq!(find(name), Ok(None), "{name}");
        }
        assert_eq!(code(find("robin/x")), FS_ERR_NOT_DIRECTORY);
        assert_eq!(table(&[]).find(""), Ok(Some((DIRECTORY, 0))));
        assert_eq!(code(Table(&[]).find("")), FS_ERR_OTHER);
        let wire = metadata(birds(), "robin").expect("a file");
        assert_eq!(wire, encode_fs_metadata_present(FILE, 5, 0o444, 0, 0));
        assert_eq!(metadata(birds(), "b"), Ok(encode_fs_metadata_absent()));
    }

    /// Finch passes any `Int` here that it has. This is the only test that sets the list.
    #[test]
    fn a_forged_index_is_an_error_and_never_a_read() {
        use crate::arc::header::rt_rc_dec;
        use crate::batteries_sys::fs_rt::{
            rt_fs_packed_bytes, rt_fs_packed_list, rt_fs_packed_metadata, rt_packed_files,
        };
        use crate::batteries_sys::wire_sys::{WIRE_ERR, WIRE_OK, read_bytes_handle};
        use crate::collections::string::string_from_str;

        let name = string_from_str("robin").cast::<finch_abi::ObjHeader>();
        let read = |index: i64| {
            // SAFETY: The name and each answer are live objects that this test owns.
            unsafe {
                let answers = [
                    rt_fs_packed_bytes(index, name, 0, i64::MAX),
                    rt_fs_packed_list(index, core::ptr::null()),
                    rt_fs_packed_metadata(index, name),
                ];
                answers.map(|answer| {
                    let bytes = read_bytes_handle(answer);
                    rt_rc_dec(answer);
                    bytes
                })
            }
        };
        let refused = |index: i64| {
            for answer in read(index) {
                assert_eq!(answer.first(), Some(&WIRE_ERR), "{index}");
            }
        };
        refused(0);
        let (first, second) = (birds(), table(&[("robin", b"another")]));
        let list = [first.0.as_ptr(), second.0.as_ptr()];
        // SAFETY: Both addresses start whole tables that are never freed.
        // KANI: proof_packed_table_bounds
        unsafe { rt_packed_files(list.as_ptr(), list.len()) };
        for (index, content) in [(0, &b"tweet"[..]), (1, b"another")] {
            let answers = read(index);
            assert!(answers.iter().all(|a| a.first() == Some(&WIRE_OK)));
            assert!(answers[0].ends_with(content));
        }
        let address = first.0.as_ptr().addr().cast_signed() as i64;
        for forged in [2, -1, i64::MAX, i64::MIN, 1 << 32, address] {
            refused(forged);
        }
        // SAFETY: The test owns the name and does not use it again.
        unsafe { rt_rc_dec(name) };
    }

    #[test]
    fn a_damaged_table_is_an_error_and_never_a_read_outside() {
        let whole = birds();
        for length in 0..whole.0.len() {
            let cut = Table(&whole.0[..length]);
            for name in ["robin", "a/y", "zebra"] {
                if let Ok(found) = cut.bytes(name, 0, i64::MAX) {
                    assert_eq!(Ok(found), whole.bytes(name, 0, i64::MAX));
                }
            }
            let _ = cut.list("");
            for name in ["", "robin", "a", "zebra"] {
                if let Ok(found) = cut.find(name) {
                    assert_eq!(Ok(found), whole.find(name));
                }
            }
        }
        for at in 0..whole.0.len() {
            let mut bytes = whole.0.to_vec();
            bytes[at] ^= 0xff;
            let table = Table(keep(bytes));
            let _ = (table.bytes("robin", 0, i64::MAX), table.list(""));
            let _ = (table.find("robin"), table.find("a"));
        }
        let mut other = whole.0.to_vec();
        other[0] = b'F';
        // SAFETY: These are the bytes of a whole table that are never freed.
        // KANI: proof_packed_table_bounds
        let other = unsafe { Table::at(keep(other).as_ptr()) };
        assert_eq!(code(other.list("")), FS_ERR_OTHER);
        // SAFETY: Null stands for no table.
        // KANI: proof_packed_table_bounds
        assert_eq!(unsafe { Table::at(core::ptr::null()) }.0.len(), 0);
    }
}
