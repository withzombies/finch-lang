//! Cargo installs executables separately from static libraries. An archive
//! left from a previous build can exist and still lack new runtime helpers.
//! Read the ar index and, for Linux targets, one ELF header. No need to
//! run nm or load the entire static library into memory.

use finch_abi::{ALL_RUNTIME_SYMBOLS, SupportedTarget, builtins, symbols::RT_RUNTIME_MAIN};
use object::read::{
    ReadCache,
    archive::{ArchiveFile, ArchiveOffset},
};
use object::{LittleEndian, elf, read::elf::FileHeader};
use std::{collections::HashSet, fs::File, path::Path};

pub(super) fn required_symbols() -> impl Iterator<Item = &'static str> {
    ALL_RUNTIME_SYMBOLS.iter().map(|s| s.name).chain(
        builtins::ALL
            .iter()
            .filter(|s| s.lowering == builtins::Lowering::Runtime)
            .map(|s| s.symbol),
    )
}

pub(super) struct Contents {
    /// The stamp of the sources. A runtime from before the stamp has none.
    pub(super) sources: Option<String>,
    /// The reason why no program can link this archive, whatever its sources.
    pub(super) usable: Result<(), String>,
}

pub(super) fn read(path: &Path, target: Option<SupportedTarget>) -> Result<Contents, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let data = ReadCache::new(file);
    let file = ArchiveFile::parse(&data).map_err(|e| e.to_string())?;
    let symbols = file
        .symbols()
        .map_err(|e| e.to_string())?
        .ok_or("missing archive symbol index")?;
    let mut entry_object = None;
    let mut exports = HashSet::new();
    let mut sources = None;
    for entry in symbols {
        let symbol = entry.map_err(|e| e.to_string())?;
        // Mach-O adds one leading underscore to C names.
        let name = symbol.name().strip_prefix(b"_").unwrap_or(symbol.name());
        if name == RT_RUNTIME_MAIN.as_bytes() {
            entry_object = Some(symbol.offset());
        }
        if name.starts_with(b"rt_") {
            exports.insert(name);
        }
        if let Some(stamp) = name.strip_prefix(finch_stamp::SYMBOL_PREFIX.as_bytes()) {
            sources = Some(String::from_utf8_lossy(stamp).into_owned());
        }
    }
    Ok(Contents {
        sources,
        usable: check(&data, &file, &exports, entry_object, target),
    })
}

fn check<'a>(
    data: &'a ReadCache<File>,
    file: &ArchiveFile<'a, &'a ReadCache<File>>,
    exports: &HashSet<&[u8]>,
    entry_object: Option<ArchiveOffset>,
    target: Option<SupportedTarget>,
) -> Result<(), String> {
    if let Some(missing) = required_symbols().find(|name| !exports.contains(name.as_bytes())) {
        return Err(format!("missing runtime symbol `{missing}`"));
    }
    let (expected, target) = match target {
        Some(t @ SupportedTarget::LinuxX64) => (elf::EM_X86_64, t),
        Some(t @ SupportedTarget::LinuxArm64) => (elf::EM_AARCH64, t),
        _ => return Ok(()),
    };
    let triple = target.canonical_triple();
    // Use the object defining the entry point. The first archive member
    // may instead be metadata, another index or a compiler support file.
    let offset = entry_object.ok_or_else(|| format!("no `{RT_RUNTIME_MAIN}` object"))?;
    let member = file.member(offset).map_err(|e| e.to_string())?;
    let (start, len) = member.file_range();
    let header = elf::FileHeader64::<LittleEndian>::parse(data.range(start, len))
        .map_err(|e| format!("expected a 64-bit ELF object for `{target}` (`{triple}`): {e}"))?;
    if !header.is_little_endian()
        || header.e_type(LittleEndian) != elf::ET_REL
        || header.e_machine(LittleEndian) != expected
    {
        return Err(format!(
            "runtime object does not match target `{target}` (`{triple}`)"
        ));
    }
    Ok(())
}

#[test]
fn inline_builtins_are_not_linker_requirements() {
    // The compiler lowers countOnes to a machine instruction. Looking for
    // that name in the archive prevented even a hello-world program linking.
    let required: HashSet<_> = required_symbols().collect();
    assert!(required.contains("rt_endian_read_u32"));
    assert!(required.contains("rt_finch_file_open"));
    assert!(required.contains("rt_codec_parse_json"));
    assert!(required.contains("rt_key_hash_string"));
    assert!(!required.contains("countOnes"));
    assert!(!required.contains("rt_unpack_par_err"));
    assert!(!required.contains("rt_codec_parse_tiny"));
    assert!(!required.contains("rt_file_open"));
    assert!(required.iter().all(|symbol| symbol.starts_with("rt_")));
}

#[test]
fn runtime_abi_entry_is_required() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("libfinch_rt.a");
    let entry = format!("rt_runtime_main_abi_{}", finch_abi::ABI_VERSION);
    for prefix in ["", "_"] {
        std::fs::write(&path, test_archive(prefix, &entry))?;
        let contents = read(&path, None)?;
        assert_eq!(contents.sources.as_deref(), Some(super::RUNTIME_SOURCES));
        let reason = contents.usable.expect_err("missing ABI entry");
        assert!(reason.contains(&entry), "{reason}");
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn test_archive(prefix: &str, omit: &str) -> Vec<u8> {
    test_archive_with_member(prefix, omit, Some(super::RUNTIME_SOURCES), &[])
}

/// Every required name, built from the given sources.
#[cfg(test)]
pub(super) fn test_archive_from(sources: Option<&str>) -> Vec<u8> {
    test_archive_with_member("_", "", sources, &[])
}

#[cfg(test)]
pub(super) fn test_elf_archive(arch: object::Architecture) -> Vec<u8> {
    let elf =
        object::write::Object::new(object::BinaryFormat::Elf, arch, object::Endianness::Little)
            .write()
            .expect("test object");
    test_archive_with_member("", "", Some(super::RUNTIME_SOURCES), &elf)
}

#[cfg(test)]
fn test_archive_with_member(
    prefix: &str,
    omit: &str,
    sources: Option<&str>,
    member: &[u8],
) -> Vec<u8> {
    // GNU ar indexes store a big-endian offset to the member header
    // for each symbol. All of our test symbols share one ELF object.
    let stamp = sources.map(|sources| format!("{}{sources}", finch_stamp::SYMBOL_PREFIX));
    let mut names: Vec<&str> = required_symbols().filter(|&name| name != omit).collect();
    names.extend(stamp.as_deref());
    let mut index = (names.len() as u32).to_be_bytes().to_vec();
    index.resize(4 + 4 * names.len(), 0);
    for name in &names {
        index.extend_from_slice(prefix.as_bytes());
        index.extend_from_slice(name.as_bytes());
        index.push(0);
    }
    let offset = 8 + 60 + index.len().next_multiple_of(2);
    for slot in index[4..4 + 4 * names.len()].chunks_exact_mut(4) {
        slot.copy_from_slice(&(offset as u32).to_be_bytes());
    }
    let mut data = format!("!<arch>\n{:<48}{:<10}`\n", "/", index.len()).into_bytes();
    data.extend_from_slice(&index);
    data.resize(offset, b'\n');
    data.extend_from_slice(format!("{:<48}{:<10}`\n", "runtime.o/", member.len()).as_bytes());
    data.extend_from_slice(member);
    data
}
