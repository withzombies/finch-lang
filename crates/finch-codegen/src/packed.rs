//! Files that a program carries with it, as one read-only section of an object file.
//!
//! The program's list of its packed files names the section's symbol, so the linker
//! keeps the files that the code uses and drops the others. The system loads each page when it is first read.
//! [`finch_abi::packed`] describes the bytes behind the symbol.

use std::collections::BTreeSet;

use finch_abi::SupportedTarget;
use finch_abi::packed::{ENTRY, HEAD, MAGIC, SYMBOL_PREFIX};
use object::write::{MachOBuildVersion, Object, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, Object as _, ObjectSymbol, SectionKind, SymbolFlags,
    SymbolKind, SymbolScope,
};

use crate::error::CodegenError;

const ALIGN: usize = 16;

fn failed(message: impl Into<String>) -> CodegenError {
    CodegenError::Module(message.into())
}

/// The bytes behind the symbol. Files with the same names and contents give the same
/// bytes, in whatever order they are passed.
pub fn packed_table(files: &[(&str, &[u8])]) -> Result<Vec<u8>, CodegenError> {
    let mut files = files.to_vec();
    files.sort_unstable_by_key(|(name, _)| name.as_bytes());
    if let Some([(name, _), _]) = files.array_windows::<2>().find(|[a, b]| a.0 == b.0) {
        return Err(failed(format!("`{name}` is packed twice")));
    }
    let head = HEAD + files.len() * ENTRY;
    let names: usize = files.iter().map(|(name, _)| name.len()).sum();
    let contents: usize = files
        .iter()
        .map(|(_, bytes)| bytes.len().next_multiple_of(ALIGN))
        .sum();
    let first = (head + names).next_multiple_of(ALIGN);

    let last = files.last().map_or(0, |(_, bytes)| bytes.len());
    // Nothing follows the last file. A table without files ends after its head.
    let length = match last {
        0 if files.is_empty() => head,
        _ => first + contents - last.next_multiple_of(ALIGN) + last,
    };
    let mut table = Vec::with_capacity(length);
    table.extend_from_slice(&MAGIC);
    let mut word = |value: usize| table.extend_from_slice(&(value as u64).to_le_bytes());
    word(length);
    word(files.len());
    let (mut name_at, mut content_at) = (head, first);
    for (name, bytes) in &files {
        for value in [name_at, name.len(), content_at, bytes.len()] {
            word(value);
        }
        name_at += name.len();
        content_at += bytes.len().next_multiple_of(ALIGN);
    }
    for (name, _) in &files {
        table.extend_from_slice(name.as_bytes());
    }
    for (_, bytes) in &files {
        table.resize(table.len().next_multiple_of(ALIGN), 0);
        table.extend_from_slice(bytes);
    }
    debug_assert_eq!(table.len(), length);
    Ok(table)
}

/// The packed files that an object refers to without having them.
pub fn packed_symbols(object: &[u8]) -> Result<BTreeSet<String>, CodegenError> {
    let file = object::File::parse(object).map_err(|error| failed(error.to_string()))?;
    let missing = file.symbols().filter(ObjectSymbol::is_undefined);
    // Mach-O puts an underscore before each name.
    let names = missing.filter_map(|symbol| Some(symbol.name().ok()?.trim_start_matches('_')));
    Ok(names
        .filter(|name| name.starts_with(SYMBOL_PREFIX))
        .map(str::to_owned)
        .collect())
}

/// An object file for `target` that defines `symbol` as the table of `files`. It needs
/// no compiler for that target.
pub fn packed_object(
    target: SupportedTarget,
    symbol: &str,
    files: &[(&str, &[u8])],
) -> Result<Vec<u8>, CodegenError> {
    let table = packed_table(files)?;
    let (format, architecture) = match target {
        SupportedTarget::MacOsArm64 => (BinaryFormat::MachO, Architecture::Aarch64),
        SupportedTarget::LinuxArm64 => (BinaryFormat::Elf, Architecture::Aarch64),
        SupportedTarget::LinuxX64 => (BinaryFormat::Elf, Architecture::X86_64),
    };
    let mut object = Object::new(format, architecture, Endianness::Little);
    let (segment, name) = if format == BinaryFormat::MachO {
        // Without these the linker warns, and keeps files that nobody uses.
        let mut version = MachOBuildVersion::default();
        version.platform = object::macho::PLATFORM_MACOS;
        version.minos = 11 << 16;
        version.sdk = 11 << 16;
        object.set_macho_build_version(version);
        object.set_subsections_via_symbols();
        (b"__TEXT".to_vec(), b"__finch_files".to_vec())
    } else {
        // An object without this note asks for a stack that can run code.
        object.add_section(vec![], b".note.GNU-stack".to_vec(), SectionKind::Other);
        (vec![], b".finch_files".to_vec())
    };
    let section = object.add_section(segment, name, SectionKind::ReadOnlyData);
    let size = table.len() as u64;
    let value = object.append_section_data(section, &table, ALIGN as u64);
    object.add_symbol(Symbol {
        name: symbol.as_bytes().to_vec(),
        value,
        size,
        kind: SymbolKind::Data,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(section),
        flags: SymbolFlags::None,
    });
    object.write().map_err(|error| failed(error.to_string()))
}
