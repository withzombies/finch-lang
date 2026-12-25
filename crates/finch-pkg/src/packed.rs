//! The folders that `[files]` in a manifest names. The build puts their files into the
//! program and says which ones are new, because everybody who has the program can read
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_codegen::packed_object;
use finch_sema::{PackageInput, PackedModule};
use finchc::DriverError;
use serde::{Deserialize, Serialize};

use crate::linker::BuildError;
use crate::workspace::{PackageInfo, Workspace};

/// What is below one folder.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    /// Names with `/`, sorted, and where the files are.
    files: BTreeMap<String, PathBuf>,
    /// What begins with a dot.
    left_out: Vec<String>,
}

/// One folder, ready to be linked.
pub(crate) struct PackedFolder {
    module: String,
    folder: PathBuf,
    symbol: String,
    listing: Listing,
    size: u64,
    pub(crate) object: Vec<u8>,
}

/// The names in the last program that was linked at one place, by symbol. The key of its
/// sources says whether the same program would come out, and so which folders it uses.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) source_key: String,
    folders: BTreeMap<String, BTreeSet<String>>,
}

fn failed(package: &PackageInfo, name: &str, reason: impl Into<String>) -> BuildError {
    BuildError::Files {
        manifest: package.manifest_path.clone(),
        name: name.to_owned(),
        reason: reason.into(),
    }
}

/// Check that the folders of a package can be packed, without reading a file.
pub(crate) fn check(package: &PackageInfo) -> Result<(), BuildError> {
    for (name, folder) in &package.files {
        list(package, name, folder)?;
    }
    Ok(())
}

fn list(package: &PackageInfo, name: &str, folder: &Path) -> Result<Listing, BuildError> {
    let failed = |reason: String| failed(package, name, reason);
    let shown = folder.display();
    let path = package.manifest_dir.join(folder);
    if !path.is_dir() {
        return Err(failed(format!("there is no folder `{shown}`")));
    }
    // A link could lead out of the package. This also refuses a name that differs only
    // in case, which other systems would not find.
    let real = |path: &Path| fs::canonicalize(path).map_err(DriverError::io("find", path));
    if real(&path)? != real(&package.manifest_dir)?.join(folder) {
        return Err(failed(format!(
            "`{shown}` is a link, lies behind one, or is spelled differently on disk"
        )));
    }
    let mut listing = Listing::default();
    visit(&path, "", &mut listing, &failed)?;
    if listing.files.is_empty() {
        return Err(failed(format!("there is no file in `{shown}`")));
    }
    Ok(listing)
}

fn visit(
    folder: &Path,
    prefix: &str,
    listing: &mut Listing,
    failed: &dyn Fn(String) -> BuildError,
) -> Result<(), BuildError> {
    for entry in fs::read_dir(folder).map_err(DriverError::io("read the folder", folder))? {
        let entry = entry.map_err(DriverError::io("read the folder", folder))?;
        let path = entry.path();
        let Ok(part) = entry.file_name().into_string() else {
            return Err(failed(format!("the name of {path:?} is not UTF-8")));
        };
        let name = format!("{prefix}{part}");
        // The type is that of a link itself, not of what it leads to.
        let kind = entry
            .file_type()
            .map_err(DriverError::io("look at", &path))?;
        if part.starts_with('.') {
            listing.left_out.push(name);
        } else if kind.is_dir() {
            visit(&path, &format!("{name}/"), listing, failed)?;
        } else if kind.is_file() {
            listing.files.insert(name, path);
        } else if kind.is_symlink() {
            return Err(failed(format!(
                "`{name}` is a link. Put the file itself there"
            )));
        } else {
            return Err(failed(format!("`{name}` is not a regular file")));
        }
    }
    listing.left_out.sort();
    Ok(())
}

/// The program and its files, for the linker.
pub(crate) fn objects<'a>(program: &'a [u8], packed: &'a [PackedFolder]) -> Vec<&'a [u8]> {
    let folders = packed.iter().map(|folder| folder.object.as_slice());
    std::iter::once(program).chain(folders).collect()
}

/// Read the folders whose symbols the program names.
pub(crate) fn pack(
    ws: &Workspace,
    input: &PackageInput,
    used: &BTreeSet<String>,
) -> Result<Vec<PackedFolder>, BuildError> {
    let mut packed = Vec::new();
    let mut seen = BTreeSet::new();
    for module in &input.packed_modules {
        // A package that is imported under two names has its files once.
        if used.contains(&module.symbol) && seen.insert(&module.symbol) {
            packed.push(read(ws, module)?);
        }
    }
    Ok(packed)
}

fn read(ws: &Workspace, module: &PackedModule) -> Result<PackedFolder, BuildError> {
    let package = ws.package(&module.package_name)?;
    let symbol = |name: &str| finch_abi::packed::symbol(&package.name, name);
    let Some((name, folder)) = package.files.iter().find(|f| symbol(f.0) == module.symbol) else {
        return Err(failed(package, &module.name, "the entry is gone"));
    };
    let listing = list(package, name, folder)?;
    let mut contents = Vec::with_capacity(listing.files.len());
    for (name, path) in &listing.files {
        let bytes = fs::read(path).map_err(DriverError::io("read", path))?;
        contents.push((name.as_str(), bytes));
    }
    let size = contents.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    let files: Vec<_> = contents.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let object = packed_object(ws.target, &module.symbol, &files)?;
    Ok(PackedFolder {
        module: module.name.clone(),
        folder: folder.clone(),
        symbol: module.symbol.clone(),
        listing,
        size,
        object,
    })
}

impl Record {
    pub(crate) fn new(source_key: &str, packed: &[PackedFolder]) -> Self {
        let names = |folder: &PackedFolder| folder.listing.files.keys().cloned().collect();
        Self {
            source_key: source_key.to_owned(),
            folders: packed
                .iter()
                .map(|folder| (folder.symbol.clone(), names(folder)))
                .collect(),
        }
    }

    pub(crate) fn read(path: &Path) -> Self {
        let text = fs::read(path).ok();
        text.and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    pub(crate) fn used(&self) -> BTreeSet<String> {
        self.folders.keys().cloned().collect()
    }

    /// What the build says about the folders that it packs.
    pub(crate) fn describe(&self, packed: &[PackedFolder]) -> Vec<String> {
        let mut lines = Vec::new();
        for folder in packed {
            let files = &folder.listing.files;
            lines.push(format!(
                "     Packing {} from {}: {} file{}, {}",
                folder.module,
                folder.folder.display(),
                files.len(),
                if files.len() == 1 { "" } else { "s" },
                readable(folder.size),
            ));
            let before = self.folders.get(&folder.symbol);
            let new = files
                .keys()
                .filter(|name| before.is_none_or(|b| !b.contains(*name)));
            // A name can contain anything, also what moves the cursor of a terminal.
            lines.extend(new.map(|name| format!("             new: {}", shown(name))));
            let left_out = folder.listing.left_out.iter();
            lines.extend(left_out.map(|name| format!("             left out: {}", shown(name))));
        }
        lines
    }
}

fn shown(name: &str) -> String {
    if name.chars().any(char::is_control) {
        format!("{name:?}")
    } else {
        name.to_owned()
    }
}

fn readable(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["bytes", "kB", "MB"] {
        if size < 999.95 {
            return match unit {
                "bytes" => format!("{bytes} {unit}"),
                _ => format!("{size:.1} {unit}"),
            };
        }
        size /= 1000.0;
    }
    format!("{size:.1} GB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_short() {
        for (bytes, text) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1000, "1.0 kB"),
            (999_949, "999.9 kB"),
            (999_960, "1.0 MB"),
            (104_857_600, "104.9 MB"),
            (5_000_000_000, "5.0 GB"),
        ] {
            assert_eq!(readable(bytes), text);
        }
        assert_eq!(shown("größe.png"), "größe.png");
        assert_eq!(shown("a\u{1b}[2J"), "\"a\\u{1b}[2J\"");
    }
}
