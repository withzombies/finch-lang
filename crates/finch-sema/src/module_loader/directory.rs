//! Directory discovery: which files on disk form which module
//! (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`).

use std::fs;
use std::path::{Path, PathBuf};

use super::{ModuleInput, PackageInput};

#[cfg(any(kani, test))]
mod contracts;

/// Whether the directory `name` holds sources: every walker of the compiler,
/// the build tool and the editor asks here, after it has decoded the file
/// name. A dot-directory and `target` never do. `bin` at the source root of
/// a library holds binaries (`library_root`), and a nested `bin` is an
/// ordinary module, as is every other name, `node_modules` included.
#[cfg_attr(kani, kani::ensures(|selected: &bool| *selected == contracts::in_scope(name, library_root)))]
pub fn include_source_dir(name: &[u8], library_root: bool) -> bool {
    !name.starts_with(b".") && name != b"target" && (!library_root || name != b"bin")
}

/// The sources of a package stand in `src`, or beside the manifest without it.
pub fn source_root_of(package_dir: &Path) -> PathBuf {
    let src = package_dir.join("src");
    if src.is_dir() {
        src
    } else {
        package_dir.to_path_buf()
    }
}

/// Loads all `.finch` files from a directory tree into a [`PackageInput`],
/// applying Finch's directory-as-module rule (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`):
/// - All `.finch` files directly inside a directory share one module scope.
/// - Subdirectories are distinct modules (`sub`, `sub.nested`).
pub fn load_directory_input(
    root_dir: &Path,
    package_name: impl Into<String>,
) -> std::io::Result<PackageInput> {
    let pkg_name = package_name.into();
    let mut modules = Vec::new();
    collect_dir_modules(root_dir, &pkg_name, &mut modules)?;
    let root_module_name = pkg_name.clone();
    Ok(PackageInput {
        package_name: pkg_name,
        root_module_name,
        modules,
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    })
}

/// The name of the module in subdirectory `dir` of module `parent`. The files
/// of `main` have no name for others to import, so it adds no prefix.
pub fn child_module_name(parent: &str, dir: &str) -> String {
    if parent.is_empty() || parent == "main" {
        dir.to_string()
    } else {
        format!("{parent}.{dir}")
    }
}

fn collect_dir_modules(
    dir: &Path,
    mod_name: &str,
    out: &mut Vec<ModuleInput>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                && include_source_dir(name.as_bytes(), false)
            {
                subdirs.push((path, name));
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("finch") {
            let content = fs::read_to_string(&path)?;
            files.push((path.display().to_string(), content));
        }
    }

    if !files.is_empty() {
        out.push(ModuleInput {
            name: mod_name.to_string(),
            package_name: None,
            files,
        });
    }

    for (sub_path, sub_name) in subdirs {
        let child_mod = child_module_name(mod_name, &sub_name);
        collect_dir_modules(&sub_path, &child_mod, out)?;
    }

    Ok(())
}
