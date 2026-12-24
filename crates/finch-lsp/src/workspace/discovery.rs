//! Package root discovery and pure manifest / manifestless directory classifiers.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use finch_bindgen::is_workspace_only_manifest;
use finch_diagnostics::{DiagnosticBag, FileId};
use finch_sema::{module_loader, target_env_for};
use finch_syntax::TargetEnv;
use finch_syntax::ast::DeclKind;

use super::{OpenDocument, PackageRootKey, Workspace, canonical_or_normalized};
use crate::position::file_uri_to_path;

/// Result of classifying a `.finch` file governed by an enclosing `[package]` `finch.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestFileScope {
    /// Normal source file inside the package's `source_root` (not a `src/bin/*.finch` binary).
    PackageSource,
    /// Standalone file outside `src/` (e.g. `examples/demo.finch`, `tests/api.finch`)
    /// or a secondary binary target inside `src/bin/*.finch`.
    StandaloneTarget,
}

/// Pure, OS-independent classification for a file under a `[package]` `finch.toml`.
pub(crate) const fn classify_manifest_file_scope(
    has_src_dir: bool,
    within_src_dir: bool,
    within_src_bin_dir: bool,
) -> ManifestFileScope {
    if !has_src_dir {
        ManifestFileScope::PackageSource
    } else if !within_src_dir || within_src_bin_dir {
        ManifestFileScope::StandaloneTarget
    } else {
        ManifestFileScope::PackageSource
    }
}

/// Result of classifying a manifestless directory containing `.finch` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestlessDirClass {
    /// Multi-entrypoint script directory (e.g. `examples/`): isolate each file as `SingleFile`.
    StandaloneSingleFile,
    /// Cohesive directory-as-module package (`main.finch` + `helpers.finch` + imported subdirs).
    SharedDirectory,
}

/// Pure, OS-independent classification for a manifestless directory.
///
/// - If `climbed_to_parent` is `true` (an ancestor directory explicitly imports this
///   subdirectory), keep it as `SharedDirectory` rooted at that ancestor.
/// - Otherwise, if 2 or more direct `.finch` files define top-level `func main`,
///   the directory is a multi-entrypoint script folder and every file MUST be isolated
///   as `StandaloneSingleFile`.
/// - Otherwise (`main_count <= 1`), preserve Finch's directory-as-module grouping.
pub(crate) const fn classify_manifestless_dir(
    climbed_to_parent: bool,
    main_count: usize,
) -> ManifestlessDirClass {
    if climbed_to_parent {
        ManifestlessDirClass::SharedDirectory
    } else if main_count >= 2 {
        ManifestlessDirClass::StandaloneSingleFile
    } else {
        ManifestlessDirClass::SharedDirectory
    }
}

/// Returns `true` if a subdirectory name should never be entered when scanning Finch modules.
pub(crate) fn is_ignored_module_subdir_name(name: &str) -> bool {
    name.is_empty() || name.starts_with('.') || name == "target" || name == "node_modules"
}

/// Pure predicate checking whether any `import` declaration in a parent directory references
/// a direct subdirectory named `child_dir_name` (e.g. `import sub`, `import sub.nested`,
/// `import main.sub`, or `import pkg.sub.nested`).
pub(crate) fn imports_reference_child_dir(imports: &[Vec<String>], child_dir_name: &str) -> bool {
    if child_dir_name.is_empty() {
        return false;
    }
    imports.iter().any(|segments| {
        segments.first().is_some_and(|s| s == child_dir_name)
            || segments.get(1).is_some_and(|s| s == child_dir_name)
    })
}

pub(super) fn dir_has_package_boundary_manifest(dir: &Path) -> bool {
    dir.join("finch.toml").is_file() || dir.join("Cargo.toml").is_file()
}

struct DirectFinchDirSummary {
    file_count: usize,
    main_count: usize,
    imports: Vec<Vec<String>>,
}

/// Inspects all `.finch` files directly in `dir` (merging disk files with open in-memory
/// document overlays) using `finch-syntax` to count top-level `func main` definitions and
/// extract exact `import` paths.
fn inspect_direct_finch_dir(
    dir: &Path,
    overlays: &HashMap<String, OpenDocument>,
    target: TargetEnv<'_>,
) -> DirectFinchDirSummary {
    let canon_dir = canonical_or_normalized(dir);
    let mut sources: BTreeMap<PathBuf, String> = BTreeMap::new();

    if let Ok(read_dir) = fs::read_dir(&canon_dir) {
        for entry in read_dir.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some("finch")
                && let Ok(text) = fs::read_to_string(&p)
            {
                sources.insert(canonical_or_normalized(&p), text);
            }
        }
    }

    for doc in overlays.values() {
        let Some(cp) = &doc.canonical_path else {
            continue;
        };
        if cp.extension().and_then(|e| e.to_str()) != Some("finch") {
            continue;
        }
        if cp.parent() == Some(canon_dir.as_path()) {
            sources.insert(cp.clone(), doc.text.clone());
        }
    }

    let mut main_count = 0usize;
    let mut imports = Vec::new();
    for text in sources.values() {
        let mut bag = DiagnosticBag::new();
        let sf = finch_syntax::parse_with_target(FileId::new(0), text, target, &mut bag);
        let mut file_has_main = false;
        for decl in &sf.decls {
            match &decl.kind {
                DeclKind::Func(f) if !f.is_test && f.name.name == "main" => {
                    file_has_main = true;
                }
                DeclKind::Import(imp) => {
                    let segs: Vec<String> =
                        imp.path.segments.iter().map(|s| s.name.clone()).collect();
                    if !segs.is_empty() {
                        imports.push(segs);
                    }
                }
                _ => {}
            }
        }
        if file_has_main {
            main_count += 1;
        }
    }

    DirectFinchDirSummary {
        file_count: sources.len(),
        main_count,
        imports,
    }
}

impl Workspace {
    pub(super) fn discover_package_root(&self, uri: &str) -> PackageRootKey {
        let Some(path) = file_uri_to_path(uri) else {
            return PackageRootKey::SingleDocument {
                uri: uri.to_string(),
            };
        };

        let Some(parent_dir) = path.parent() else {
            return PackageRootKey::SingleDocument {
                uri: uri.to_string(),
            };
        };

        let canon_doc_path = canonical_or_normalized(&path);
        if let Some((owner, _)) = module_loader::toolchain_manifest_member(&canon_doc_path) {
            return PackageRootKey::Toolchain { owner };
        }

        // 1. Walk ALL ancestors looking for a `[package]` `finch.toml`.
        //    Never stop early at `workspace_roots` (the user may have opened `src/`
        //    or a sibling Rust crate folder inside a Finch package), and skip
        //    virtual `[workspace]`-only manifests that do not declare `[package]`.
        let mut cursor = Some(parent_dir);
        while let Some(dir) = cursor {
            let manifest_path = dir.join("finch.toml");
            if manifest_path.is_file() && !is_workspace_only_manifest(&manifest_path) {
                let canon_dir = canonical_or_normalized(dir);
                let canon_manifest = canon_dir.join("finch.toml");
                let has_src_dir = canon_dir.join("src").is_dir();
                let source_root = if has_src_dir {
                    canon_dir.join("src")
                } else {
                    canon_dir.clone()
                };
                let within_src = canon_doc_path.starts_with(&source_root);
                let within_src_bin =
                    has_src_dir && canon_doc_path.starts_with(source_root.join("bin"));

                return match classify_manifest_file_scope(has_src_dir, within_src, within_src_bin) {
                    ManifestFileScope::PackageSource => PackageRootKey::Manifest {
                        manifest_dir: canon_dir,
                        manifest_path: canon_manifest,
                        source_root,
                        has_src_dir,
                    },
                    ManifestFileScope::StandaloneTarget => PackageRootKey::ManifestStandalone {
                        manifest_dir: canon_dir,
                        manifest_path: canon_manifest,
                        source_root,
                        canonical_file: canon_doc_path,
                    },
                };
            }
            cursor = dir.parent();
        }

        // 2. Manifestless directory classification:
        //    - Climb to an ancestor `up` ONLY if `up` is within workspace roots, has no
        //      `finch.toml`/`Cargo.toml`, is NOT a multi-entrypoint folder, AND a direct
        //      `.finch` file in `up` explicitly `import`s the child directory name.
        //    - If we did not climb, classify `parent_dir` using AST inspection of all direct
        //      `.finch` files (disk + open overlays): 2+ top-level `func main` files ->
        //      isolated `SingleFile` per script; <= 1 `func main` -> shared `Directory`.
        if parent_dir.is_dir() {
            let target_env = target_env_for(self.target);
            let canon_parent = canonical_or_normalized(parent_dir);

            // Never classify a filesystem root (`/` or drive root) as a multi-file package
            // directory — scanning `/` recursively would walk the entire machine.
            if canon_parent.parent().is_none() {
                return PackageRootKey::SingleFile {
                    canonical_file: canon_doc_path,
                };
            }

            let mut root = canon_parent.clone();

            while let Some(up) = root.parent() {
                // Never climb all the way into a filesystem root (`/`).
                if up.parent().is_none() {
                    break;
                }
                let up_buf = canonical_or_normalized(up);
                let within_ws = self.workspace_roots.is_empty()
                    || self.workspace_roots.iter().any(|r| up_buf.starts_with(r));
                if !within_ws {
                    break;
                }
                if dir_has_package_boundary_manifest(&up_buf) {
                    break;
                }
                let Some(child_name) = root.file_name().and_then(|s| s.to_str()) else {
                    break;
                };
                let up_summary = inspect_direct_finch_dir(&up_buf, &self.open_docs, target_env);
                if up_summary.file_count == 0 || up_summary.main_count >= 2 {
                    break;
                }
                if imports_reference_child_dir(&up_summary.imports, child_name) {
                    root = up_buf;
                } else {
                    break;
                }
            }

            let climbed_to_parent = root != canon_parent;
            let main_count = if climbed_to_parent {
                0
            } else {
                let summary = inspect_direct_finch_dir(&canon_parent, &self.open_docs, target_env);
                if summary.file_count == 0 {
                    return PackageRootKey::SingleDocument {
                        uri: uri.to_string(),
                    };
                }
                summary.main_count
            };

            return match classify_manifestless_dir(climbed_to_parent, main_count) {
                ManifestlessDirClass::StandaloneSingleFile => PackageRootKey::SingleFile {
                    canonical_file: canon_doc_path,
                },
                ManifestlessDirClass::SharedDirectory => {
                    PackageRootKey::Directory { root_dir: root }
                }
            };
        }

        PackageRootKey::SingleDocument {
            uri: uri.to_string(),
        }
    }
}
