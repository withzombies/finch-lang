//! `[files]` in a manifest: folders of the package that its programs carry.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use finch_sema::PackedModule;

use crate::manifest::is_valid_finch_ident;

/// The name of a module, and the folder that it opens.
pub type FileTable = BTreeMap<String, PathBuf>;

/// Checks each entry of a `[files]` table without looking at the disk.
pub fn validate_files(files: &FileTable) -> Result<(), String> {
    for (name, folder) in files {
        if !is_valid_finch_ident(name) {
            return Err(format!(
                "`{name}` in `[files]` names a module, so it has only ASCII letters, digits and `_`, and does not start with a digit"
            ));
        }
        let mut parts = folder.components();
        let inside = parts.all(|part| matches!(part, Component::Normal(_)));
        if !inside || folder.as_os_str().is_empty() {
            return Err(format!(
                "`{name} = {folder:?}` in `[files]` must be a folder in the package, such as `{name} = \"public\"`. `..`, `.` and absolute paths are not allowed"
            ));
        }
    }
    Ok(())
}

/// The modules for the files of `package`, which its user imports as `alias`.
pub fn packed_modules(
    package: &str,
    alias: &str,
    manifest: &Path,
    files: &FileTable,
) -> Vec<PackedModule> {
    let module = |name: &String| PackedModule {
        name: format!("{alias}.{name}"),
        package_name: package.to_owned(),
        symbol: finch_abi::packed::symbol(package, name),
        manifest: manifest.display().to_string(),
    };
    files.keys().map(module).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_lies_in_the_package() {
        let check = |name: &str, folder: &str| {
            validate_files(&FileTable::from([(name.to_owned(), folder.into())]))
        };
        for folder in ["public", "web/public", ".hidden", "a b"] {
            assert_eq!(check("pages", folder), Ok(()), "{folder}");
        }
        for folder in ["", ".", "..", "../public", "web/../..", "/etc", "./public"] {
            assert!(check("pages", folder).is_err(), "{folder}");
        }
        for name in ["", "_", "1a", "a-b", "a.b", "a b", "é"] {
            assert!(check(name, "public").is_err(), "{name}");
        }
    }

    #[test]
    fn packages_with_similar_names_keep_their_files_apart() {
        let files = |name: &str| FileTable::from([(name.to_owned(), "public".into())]);
        let symbol = |package: &str, name: &str| {
            packed_modules(package, package, Path::new("finch.toml"), &files(name))[0]
                .symbol
                .clone()
        };
        assert_ne!(symbol("a_b", "c"), symbol("a", "b_c"));
        let renamed = packed_modules("birds", "b", Path::new("x/finch.toml"), &files("pages"));
        assert_eq!(renamed[0].name, "b.pages");
        assert_eq!(renamed[0].symbol, symbol("birds", "pages"));
    }
}
