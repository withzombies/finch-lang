//! Cargo installs executables separately from static libraries. An archive
//! left from a previous build can exist and still lack new runtime helpers.
//! Read only the ar index, once per candidate, without running nm or loading
//! the object code into memory.

use finch_abi::{ALL_RUNTIME_SYMBOLS, builtins};
use object::read::{ReadCache, archive::ArchiveFile};
use std::{collections::HashSet, fs::File, path::Path};

fn required_symbols() -> impl Iterator<Item = &'static str> {
    ALL_RUNTIME_SYMBOLS.iter().map(|s| s.name).chain(
        builtins::ALL
            .iter()
            .filter(|s| s.lowering == builtins::Lowering::Runtime)
            .map(|s| s.symbol),
    )
}

pub(super) fn check(path: &Path) -> Result<(), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let data = ReadCache::new(file);
    let file = ArchiveFile::parse(&data).map_err(|e| e.to_string())?;
    let symbols = file
        .symbols()
        .map_err(|e| e.to_string())?
        .ok_or("missing archive symbol index")?;
    let mut exports = HashSet::new();
    for entry in symbols {
        let symbol = entry.map_err(|e| e.to_string())?;
        // Mach-O adds one leading underscore to C names.
        let name = symbol.name().strip_prefix(b"_").unwrap_or(symbol.name());
        if name.starts_with(b"rt_") {
            exports.insert(name);
        }
    }
    if let Some(missing) = required_symbols().find(|name| !exports.contains(name.as_bytes())) {
        return Err(format!("missing runtime symbol `{missing}`"));
    }
    Ok(())
}

#[test]
fn inline_builtins_are_not_linker_requirements() {
    // The compiler lowers countOnes to a machine instruction. Looking for
    // that name in the archive prevented even a hello-world program linking.
    let required: HashSet<_> = required_symbols().collect();
    assert!(required.contains("rt_endian_read_u32"));
    assert!(!required.contains("countOnes"));
    assert!(required.iter().all(|symbol| symbol.starts_with("rt_")));
}

#[cfg(test)]
pub(super) fn test_archive(prefix: &str, omit: &str) -> Vec<u8> {
    // A minimal GNU ar index. No object members are needed to test lookup.
    let names: Vec<_> = required_symbols().filter(|&name| name != omit).collect();
    let mut index = (names.len() as u32).to_be_bytes().to_vec();
    index.resize(4 + 4 * names.len(), 0);
    for name in names {
        index.extend_from_slice(prefix.as_bytes());
        index.extend_from_slice(name.as_bytes());
        index.push(0);
    }
    let mut data = format!("!<arch>\n{:<48}{:<10}`\n", "/", index.len()).into_bytes();
    data.extend_from_slice(&index);
    data
}
