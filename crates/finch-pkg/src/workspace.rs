//! Cargo-style workspace & multi-project package graph discovery, target
//! layout resolution (`src/lib.finch`, `src/main.finch`, `src/bin/*.finch`,
//! `tests/*.finch`), diamond deduplication, cycle detection, and topological sorting.

mod folder;

use core::fmt;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use finch_abi::SupportedTarget;
use finch_bindgen::{BindgenError, CargoPolicy};
use finch_diagnostics::{DiagnosticBag, FileId};
use finch_project::files::{FileTable, packed_modules};
use finch_project::sources::{SourceTable, inside, repository_of};
use finch_project::{DependencySpec, RustPackageConfig, validate_target};
use finch_sema::{
    ModuleInput, PackedModule, child_module_name, include_source_dir, source_root_of,
};
use finch_syntax::lexer::lex;
use finch_syntax::lexer::token::{Keyword, TokenKind};

use crate::manifest::{
    MANIFEST_FILE_NAME, ManifestError, RawManifest, canonicalize_best_effort,
    find_enclosing_workspace, locate_manifest, parse_manifest, read_manifest_with_source,
    resolve_target,
};

use crate::sources::{ProjectSources, SourceAccess, SourceError};

pub use finch_project::CACHE_DIR_NAME;

/// A library target discovered inside a package (`src/lib.finch` or library `src/`).
#[derive(Debug, Clone)]
pub struct LibTarget {
    /// Entry file (typically `src/lib.finch`, or the first root `.finch` file).
    pub entry_path: PathBuf,
    /// Root directory containing library source files (`<pkg>/src`).
    pub source_root: PathBuf,
    /// `true` if `src/lib.finch` explicitly exists.
    pub has_lib_file: bool,
}

/// A binary target discovered inside a package (`src/main.finch` or `src/bin/<name>.finch`).
#[derive(Debug, Clone)]
pub struct BinTarget {
    /// Binary name (package name for `src/main.finch`, stem for `src/bin/<name>.finch`).
    pub name: String,
    /// Entry `.finch` source file.
    pub path: PathBuf,
    /// `true` for `src/main.finch`, `false` for `src/bin/*.finch`.
    pub is_default_main: bool,
}

/// An external integration test suite discovered under `tests/<name>.finch`.
#[derive(Debug, Clone)]
pub struct IntegrationTestTarget {
    /// Suite name derived from the file stem.
    pub name: String,
    /// Path to `tests/<name>.finch`.
    pub path: PathBuf,
}

/// All Cargo-style compilation targets discovered for a Finch package.
#[derive(Debug, Clone, Default)]
pub struct PackageTargets {
    pub lib: Option<LibTarget>,
    pub bins: Vec<BinTarget>,
    pub integration_tests: Vec<IntegrationTestTarget>,
}

/// Resolved Finch package dependency edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDepEdge {
    /// Import alias / key in `[dependencies]` or `[dev-dependencies]`.
    pub alias: String,
    /// Canonical directory of the dependency package.
    pub dir: PathBuf,
    /// Actual declared `[package].name` of the dependency package.
    pub package_name: String,
}

/// Metadata and targets for one loaded Finch package in the workspace graph.
#[derive(Debug, Clone)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    pub manifest_dir: PathBuf,
    pub manifest_path: PathBuf,
    /// Source used to resolve this package in the current workspace snapshot.
    pub manifest_source: String,
    pub target_override: Option<String>,
    pub is_workspace_member: bool,
    pub targets: PackageTargets,
    pub dependencies: BTreeMap<String, ResolvedDepEdge>,
    pub dev_dependencies: BTreeMap<String, ResolvedDepEdge>,
    pub rust_deps: BTreeMap<String, RustPackageConfig>,
    /// Folders that a program carries, by the name of their module.
    pub files: FileTable,
}

impl PackageInfo {
    /// The modules for `[files]`, for somebody who imports this package as `alias`.
    pub(crate) fn packed_modules(&self, alias: &str) -> Vec<PackedModule> {
        packed_modules(&self.name, alias, &self.manifest_path, &self.files)
    }

    /// The binary that runs when none is named: `src/main.finch`, or the
    /// only binary of the package.
    pub fn default_bin(&self) -> Option<&BinTarget> {
        match self.targets.bins.as_slice() {
            [only] => Some(only),
            bins => bins.iter().find(|bin| bin.is_default_main),
        }
    }

    /// Returns the package's `src/` directory if it exists, otherwise the manifest directory.
    pub fn source_root(&self) -> PathBuf {
        source_root_of(&self.manifest_dir)
    }

    /// Collects all `.finch` files belonging to this package (sources + integration tests),
    /// sorted deterministically.
    pub fn all_finch_files(&self) -> Result<Vec<PathBuf>, WorkspaceError> {
        let mut files = Vec::new();
        let src_dir = self.manifest_dir.join("src");
        if src_dir.is_dir() {
            collect_finch_files(&src_dir, false, &mut files)?;
        }
        let tests_dir = self.manifest_dir.join("tests");
        if tests_dir.is_dir() {
            collect_finch_files(&tests_dir, false, &mut files)?;
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

/// Complete resolved Finch workspace or standalone package graph.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Canonical workspace root directory when inside a `[workspace]`, else `None`.
    pub workspace_root: Option<PathBuf>,
    /// Effective root directory owning shared `target/` and `.finch-cache/`.
    pub root_dir: PathBuf,
    /// Shared build output directory (`<root_dir>/target`).
    pub target_dir: PathBuf,
    /// Shared cache directory (`<root_dir>/.finch-cache`).
    pub cache_dir: PathBuf,
    /// What the packages of this workspace share. `None` for a package alone.
    shared: Option<Arc<Shared>>,
    /// The repositories that this project names, and where their files are.
    pub sources: ProjectSources,
    /// Which Rust crates Cargo may use for this project.
    pub cargo: CargoPolicy,
    /// Ordered list of workspace member package names (or single package name for standalone).
    pub members: Vec<String>,
    /// Current package corresponding to `cwd` / `--manifest-path` (`None` at a virtual workspace root).
    pub current_package: Option<String>,
    /// All packages in the resolved graph keyed by package name.
    pub packages: BTreeMap<String, PackageInfo>,
    /// Reverse index from canonical manifest directory to package name.
    pub dir_to_name: BTreeMap<PathBuf, String>,
    /// Validated target triple for this invocation.
    pub target: SupportedTarget,
}

/// Errors produced while loading or validating a workspace or dependency graph.
#[derive(Debug)]
pub enum WorkspaceError {
    Manifest(ManifestError),
    Bindgen(BindgenError),
    Source(SourceError),
    MemberNotFound {
        workspace_root: PathBuf,
        member: String,
        expected_manifest: PathBuf,
    },
    MemberMissingPackage {
        manifest_path: PathBuf,
    },
    DependencyNotFound {
        package: String,
        dependency: String,
        path: PathBuf,
    },
    UnknownWorkspaceDependency {
        package: String,
        dependency: String,
    },
    WorkspaceDependencyOutsideWorkspace {
        package: String,
        dependency: String,
    },
    DuplicatePackageName {
        name: String,
        first_dir: PathBuf,
        second_dir: PathBuf,
    },
    CyclicDependency {
        chain: Vec<String>,
    },
    /// `tests/support/` and a package want to be the same module.
    TestSupportNameTaken {
        manifest_path: PathBuf,
        folder: PathBuf,
    },
    UnknownPackage {
        name: String,
        available: Vec<String>,
    },
    UnknownBinary {
        package: String,
        bin_name: String,
        available: Vec<String>,
    },
    AmbiguousBinary {
        available: Vec<String>,
    },
    /// `finch interpret` has no `-p` and no `--bin`: it takes a path.
    AmbiguousInterpretTarget {
        available: Vec<String>,
        /// A path that names one of them.
        example: PathBuf,
        /// The path is a package, not the file of one binary.
        whole_package: bool,
    },
    NoBinaryTarget {
        package: String,
    },
    NoLibraryTarget {
        package: String,
    },
    NoSourceFiles {
        package: String,
        source_root: PathBuf,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

finchc::wrap_errors!(WorkspaceError {
    Manifest(ManifestError),
    Bindgen(BindgenError),
    Bindgen(finch_project::Error),
    Source(SourceError),
});

impl WorkspaceError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(err) => write!(f, "{err}"),
            Self::Bindgen(err) => write!(f, "{err}"),
            Self::Source(err) => write!(f, "{err}"),
            Self::MemberNotFound {
                workspace_root,
                member,
                expected_manifest,
            } => write!(
                f,
                "workspace member `{member}` in `{}` is missing `{}`",
                workspace_root.display(),
                expected_manifest.display()
            ),
            Self::MemberMissingPackage { manifest_path } => write!(
                f,
                "workspace member `{}` must declare a `[package]` section",
                manifest_path.display()
            ),
            Self::DependencyNotFound {
                package,
                dependency,
                path,
            } => write!(
                f,
                "dependency `{dependency}` of package `{package}` not found at `{}`",
                path.display()
            ),
            Self::UnknownWorkspaceDependency {
                package,
                dependency,
            } => write!(
                f,
                "dependency `{dependency}` in `{package}` specifies `workspace = true`, but `{dependency}` is not defined in `[workspace.dependencies]`"
            ),
            Self::TestSupportNameTaken {
                manifest_path,
                folder,
            } => write!(
                f,
                "{}: the name `support` is taken by the shared helpers of the tests in {}\n  = help: import the package under another name, or move the helpers",
                manifest_path.display(),
                folder.display()
            ),
            Self::WorkspaceDependencyOutsideWorkspace {
                package,
                dependency,
            } => write!(
                f,
                "dependency `{dependency}` in `{package}` specifies `workspace = true`, but no enclosing `[workspace]` manifest was found"
            ),
            Self::DuplicatePackageName {
                name,
                first_dir,
                second_dir,
            } => write!(
                f,
                "duplicate package name `{name}` found at `{}` and `{}`",
                first_dir.display(),
                second_dir.display()
            ),
            Self::CyclicDependency { chain } => write!(
                f,
                "cyclic Finch package dependency detected: {}",
                chain.join(" -> ")
            ),
            Self::UnknownPackage { name, available } => {
                if available.is_empty() {
                    write!(f, "package `{name}` not found in workspace")
                } else {
                    write!(
                        f,
                        "package `{name}` not found in workspace (available: {})",
                        available.join(", ")
                    )
                }
            }
            Self::UnknownBinary {
                package,
                bin_name,
                available,
            } => {
                if available.is_empty() {
                    write!(
                        f,
                        "binary target `{bin_name}` not found in package `{package}` (package defines no binaries)"
                    )
                } else {
                    write!(
                        f,
                        "binary target `{bin_name}` not found in package `{package}` (available: {})",
                        available.join(", ")
                    )
                }
            }
            Self::AmbiguousBinary { available } => write!(
                f,
                "multiple binary targets found ({}); specify `-p <pkg>` or `--bin <name>`",
                available.join(", ")
            ),
            Self::AmbiguousInterpretTarget {
                available,
                example,
                whole_package,
            } => {
                write!(
                    f,
                    "multiple binary targets found ({}); pass one, as in `finch interpret {}`",
                    available.join(", "),
                    example.display()
                )?;
                if !whole_package {
                    f.write_str(
                        " (a file runs without the library and dependencies of its package)",
                    )?;
                }
                Ok(())
            }
            Self::NoBinaryTarget { package } => write!(
                f,
                "package `{package}` has no binary target (`src/main.finch` or `src/bin/*.finch`)"
            ),
            Self::NoLibraryTarget { package } => {
                write!(f, "package `{package}` has no library target")
            }
            Self::NoSourceFiles {
                package,
                source_root,
            } => write!(
                f,
                "package `{package}` has no `.finch` source files under `{}`",
                source_root.display()
            ),
            Self::Io { path, source } => {
                write!(f, "I/O error at `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl Workspace {
    /// Discovers and loads the enclosing workspace or standalone package starting
    /// from `cwd` (or `--manifest-path`), validating the target triple upfront.
    pub fn discover(
        cwd: &Path,
        explicit_manifest_path: Option<&Path>,
        explicit_target: Option<&str>,
        access: SourceAccess,
    ) -> Result<Self, WorkspaceError> {
        if let Some(triple) = explicit_target {
            let _ = validate_target(Some(triple))?;
        }

        let manifest_path = locate_manifest(cwd, explicit_manifest_path)?;
        let manifest_dir = manifest_path
            .parent()
            .map(canonicalize_best_effort)
            .unwrap_or_else(|| canonicalize_best_effort(cwd));
        let (manifest, manifest_source) = read_manifest_with_source(&manifest_path)?;

        // Check if this manifest IS a workspace root, or is enclosed by an ancestor workspace.
        let (ws_root_opt, ws_manifest_opt) = if manifest.workspace.is_some() {
            (Some(manifest_dir.clone()), Some(manifest.clone()))
        } else {
            owning_workspace(&manifest_dir)?.unzip()
        };

        let root_dir = ws_root_opt.clone().unwrap_or_else(|| manifest_dir.clone());
        let target = resolve_target(&manifest, explicit_target)?;

        let shared = match (&ws_root_opt, &ws_manifest_opt) {
            (Some(root), Some(manifest)) => Some(Arc::new(Shared::of(root, manifest))),
            _ => None,
        };
        let project = ws_manifest_opt.as_ref().unwrap_or(&manifest);
        let sources = ProjectSources::new(&root_dir, &project.sources, access)?;
        let cargo = CargoPolicy::read(&root_dir)
            .map_err(SourceError::Failed)?
            .offline(access == SourceAccess::Offline)
            // A changed library may need a crate that the lock does not have yet.
            .may_add(access == SourceAccess::Update || sources.has_local());

        let is_package = manifest.package.is_some();
        let mut loader = GraphLoader {
            discovered: Some((manifest_path, manifest, manifest_source)),
            workspace_root: ws_root_opt.clone(),
            shared: shared.clone(),
            sources,
            has_rust_lock: cargo.has_lock(),
            packages: BTreeMap::new(),
            dir_to_name: BTreeMap::new(),
            owners: BTreeMap::new(),
            visiting_stack: Vec::new(),
        };

        let mut members = Vec::new();
        if let (Some(ws_root), Some(ws_manifest)) = (&ws_root_opt, &ws_manifest_opt) {
            if let Some(ws_sec) = &ws_manifest.workspace {
                for member_rel in &ws_sec.members {
                    let member_dir = canonicalize_best_effort(&ws_root.join(member_rel));
                    let member_manifest = member_dir.join(MANIFEST_FILE_NAME);
                    if !member_manifest.is_file() {
                        return Err(WorkspaceError::MemberNotFound {
                            workspace_root: ws_root.clone(),
                            member: member_rel.clone(),
                            expected_manifest: member_manifest,
                        });
                    }
                    let pkg_name = loader.load_package_recursive(&member_dir, true)?;
                    if !members.contains(&pkg_name) {
                        members.push(pkg_name);
                    }
                }
            }
            if ws_manifest.package.is_some() {
                let root_pkg_name = loader.load_package_recursive(ws_root, true)?;
                if !members.contains(&root_pkg_name) {
                    members.push(root_pkg_name);
                }
            }
        } else {
            let pkg_name = loader.load_package_recursive(&manifest_dir, true)?;
            members.push(pkg_name);
        }

        loader.sources.finish()?;
        let GraphLoader {
            packages,
            dir_to_name,
            sources,
            ..
        } = loader;

        // Verify no dependency cycles exist across the normal dependency graph,
        // sharing DFS state so already-verified subgraphs are visited once.
        let mut topo_state = BTreeMap::new();
        let mut topo_order = Vec::new();
        for member in &members {
            visit_topo_order(&packages, member, false, &mut topo_state, &mut topo_order)?;
        }

        let current_package = if is_package {
            dir_to_name.get(&manifest_dir).cloned()
        } else {
            None
        };

        let target_dir = root_dir.join("target");
        let cache_dir = root_dir.join(CACHE_DIR_NAME);

        Ok(Self {
            workspace_root: ws_root_opt,
            root_dir,
            target_dir,
            cache_dir,
            shared,
            sources,
            cargo,
            members,
            current_package,
            packages,
            dir_to_name,
            target,
        })
    }

    /// Extend only the selected packages with their direct test dependencies.
    /// A dependency's private tests and dev dependencies are never transitive.
    pub fn with_dev_dependencies(mut self, selected: &[String]) -> Result<Self, WorkspaceError> {
        let mut loader = GraphLoader {
            discovered: None,
            workspace_root: self.workspace_root.clone(),
            shared: self.shared.clone(),
            sources: self.sources,
            has_rust_lock: self.cargo.has_lock(),
            packages: self.packages,
            dir_to_name: self.dir_to_name,
            owners: BTreeMap::new(),
            visiting_stack: Vec::new(),
        };
        for name in selected {
            let pkg = loader
                .packages
                .get(name)
                .ok_or_else(|| WorkspaceError::UnknownPackage {
                    name: name.clone(),
                    available: self.members.clone(),
                })?;
            let directory = pkg.manifest_dir.clone();
            let manifest = parse_manifest(&pkg.manifest_path, &pkg.manifest_source)?;
            let mut resolved = BTreeMap::new();
            for (alias, spec) in manifest.dev_dependencies {
                let user = (name.as_str(), directory.as_path(), &manifest.sources);
                let Some(dir) = loader.resolve_dep_path(user, &alias, &spec)? else {
                    continue;
                };
                let package_name = loader.load_package_recursive(&dir, false)?;
                resolved.insert(
                    alias.clone(),
                    ResolvedDepEdge {
                        alias,
                        dir,
                        package_name,
                    },
                );
            }
            if let Some(info) = loader.packages.get_mut(name) {
                info.dev_dependencies = resolved;
            }
            compute_topo_order(&loader.packages, name, true)?;
        }
        loader.sources.finish()?;
        self.sources = loader.sources;
        self.packages = loader.packages;
        self.dir_to_name = loader.dir_to_name;
        Ok(self)
    }

    /// Name, version and place of a package, for messages.
    pub fn describe(&self, package: &PackageInfo) -> String {
        let PackageInfo {
            name,
            version,
            manifest_dir,
            ..
        } = package;
        let folder = || manifest_dir.display().to_string();
        let place = self.sources.place(manifest_dir).unwrap_or_else(folder);
        format!("{name} v{version} ({place})")
    }

    /// Looks up a package by name.
    pub fn package(&self, name: &str) -> Result<&PackageInfo, WorkspaceError> {
        self.packages
            .get(name)
            .ok_or_else(|| WorkspaceError::UnknownPackage {
                name: name.to_string(),
                available: self.members.clone(),
            })
    }

    /// Selects target packages according to `-p <pkg>`, `--workspace`, and `cwd`.
    pub fn select_packages(
        &self,
        package_flag: Option<&str>,
        workspace_flag: bool,
    ) -> Result<Vec<String>, WorkspaceError> {
        if let Some(pkg_name) = package_flag {
            let _ = self.package(pkg_name)?;
            return Ok(vec![pkg_name.to_string()]);
        }
        if workspace_flag {
            return Ok(self.members.clone());
        }
        if let Some(cur) = &self.current_package {
            return Ok(vec![cur.clone()]);
        }
        Ok(self.members.clone())
    }

    /// Returns all transitive Finch library dependencies + `root_pkg` itself in
    /// deterministic topological order (upstream dependencies first, diamond-deduplicated).
    pub fn topo_order_for(
        &self,
        root_pkg: &str,
        include_root_dev_deps: bool,
    ) -> Result<Vec<String>, WorkspaceError> {
        compute_topo_order(&self.packages, root_pkg, include_root_dev_deps)
    }

    /// Resolves a binary target for `finch run` given optional `-p` and `--bin`.
    pub fn resolve_run_target(
        &self,
        package_flag: Option<&str>,
        bin_flag: Option<&str>,
    ) -> Result<(&PackageInfo, &BinTarget), WorkspaceError> {
        if let Some(pkg_name) = package_flag {
            let pkg = self.package(pkg_name)?;
            let bin = select_package_bin(pkg, bin_flag)?;
            return Ok((pkg, bin));
        }

        if let Some(cur) = &self.current_package {
            let pkg = self.package(cur)?;
            if let Some(bin_name) = bin_flag {
                if let Some(b) = pkg.targets.bins.iter().find(|b| b.name == bin_name) {
                    return Ok((pkg, b));
                }
            } else {
                let bin = select_package_bin(pkg, None)?;
                return Ok((pkg, bin));
            }
        }

        // Virtual workspace root or `--bin` search across workspace members.
        let mut matches: Vec<(&PackageInfo, &BinTarget)> = Vec::new();
        for member_name in &self.members {
            let pkg = self.package(member_name)?;
            match bin_flag {
                Some(wanted) => {
                    let named = pkg.targets.bins.iter().filter(|bin| bin.name == wanted);
                    matches.extend(named.map(|bin| (pkg, bin)));
                }
                None => matches.extend(pkg.default_bin().map(|bin| (pkg, bin))),
            }
        }

        if matches.len() == 1
            && let Some(&(pkg, bin)) = matches.first()
        {
            return Ok((pkg, bin));
        }

        if matches.is_empty() {
            if let Some(wanted) = bin_flag {
                let mut all_bins = Vec::new();
                for m in &self.members {
                    if let Some(p) = self.packages.get(m) {
                        for b in &p.targets.bins {
                            all_bins.push(b.name.clone());
                        }
                    }
                }
                return Err(WorkspaceError::UnknownBinary {
                    package: "<workspace>".to_string(),
                    bin_name: wanted.to_string(),
                    available: all_bins,
                });
            }
            return Err(WorkspaceError::NoBinaryTarget {
                package: self
                    .current_package
                    .clone()
                    .unwrap_or_else(|| "<workspace>".to_string()),
            });
        }

        let available = matches
            .iter()
            .map(|(p, b)| format!("{} ({})", b.name, p.name))
            .collect();
        Err(WorkspaceError::AmbiguousBinary { available })
    }
}

fn select_package_bin<'a>(
    pkg: &'a PackageInfo,
    bin_flag: Option<&str>,
) -> Result<&'a BinTarget, WorkspaceError> {
    if let Some(wanted) = bin_flag {
        return pkg
            .targets
            .bins
            .iter()
            .find(|b| b.name == wanted)
            .ok_or_else(|| WorkspaceError::UnknownBinary {
                package: pkg.name.clone(),
                bin_name: wanted.to_string(),
                available: pkg.targets.bins.iter().map(|b| b.name.clone()).collect(),
            });
    }

    if let Some(default_bin) = pkg.default_bin() {
        return Ok(default_bin);
    }
    if pkg.targets.bins.is_empty() {
        return Err(WorkspaceError::NoBinaryTarget {
            package: pkg.name.clone(),
        });
    }

    Err(WorkspaceError::AmbiguousBinary {
        available: pkg.targets.bins.iter().map(|b| b.name.clone()).collect(),
    })
}

/// What a workspace gives to its members.
#[derive(Debug, Clone)]
struct Shared {
    root: PathBuf,
    dependencies: BTreeMap<String, DependencySpec>,
    sources: SourceTable,
}

impl Shared {
    fn of(root: &Path, manifest: &RawManifest) -> Self {
        let section = manifest.workspace.as_ref();
        Self {
            root: root.to_path_buf(),
            dependencies: section.map_or_else(BTreeMap::new, |s| s.dependencies.clone()),
            sources: manifest.sources.clone(),
        }
    }
}

/// The package that declares a dependency: its name, folder and `[sources]`.
type User<'a> = (&'a str, &'a Path, &'a SourceTable);

struct GraphLoader {
    /// Reuse the manifest opened for workspace discovery when we visit its package.
    discovered: Option<(PathBuf, RawManifest, String)>,
    workspace_root: Option<PathBuf>,
    shared: Option<Arc<Shared>>,
    sources: ProjectSources,
    has_rust_lock: bool,
    packages: BTreeMap<String, PackageInfo>,
    dir_to_name: BTreeMap<PathBuf, String>,
    /// The workspace of each package that asked for it.
    owners: BTreeMap<PathBuf, Option<Arc<Shared>>>,
    visiting_stack: Vec<(PathBuf, String)>,
}

/// The nearest workspace above a package, if its member list names it.
pub(crate) fn owning_workspace(
    package: &Path,
) -> Result<Option<(PathBuf, RawManifest)>, WorkspaceError> {
    let found = find_enclosing_workspace(package)?;
    Ok(found.filter(|(root, manifest)| {
        root == package
            || manifest.workspace.as_ref().is_some_and(|section| {
                let mut members = section.members.iter();
                members.any(|member| canonicalize_best_effort(&root.join(member)) == package)
            })
    }))
}

impl GraphLoader {
    /// The version of a package: its own, or that of its workspace. A
    /// workspace has one version, so a member that names one names the same.
    fn version_of(
        &self,
        package: &Path,
        manifest_path: &Path,
        own: &str,
    ) -> Result<String, WorkspaceError> {
        let workspace = owning_workspace(package)?;
        let shared = workspace.as_ref().and_then(|(root, manifest)| {
            let version = manifest.workspace.as_ref()?.version.clone()?;
            Some((root.join(MANIFEST_FILE_NAME), version))
        });
        let wrong = |reason: String| {
            WorkspaceError::Manifest(ManifestError::InvalidVersion {
                path: manifest_path.to_path_buf(),
                reason,
            })
        };
        match (own.is_empty(), shared) {
            (false, None) => Ok(own.to_owned()),
            (true, Some((_, version))) => Ok(version),
            (false, Some((_, version))) if version == own => Ok(version),
            (false, Some((root, version))) => Err(wrong(format!(
                "`version = {own:?}` differs from `version = {version:?}` of the workspace in `{}`\n  = help: a workspace has one version. Remove this line",
                root.display()
            ))),
            (true, None) => Err(wrong(
                "`[package]` needs a `version`, such as `version = \"0.1.0\"`".to_owned(),
            )),
        }
    }

    fn load_package_recursive(
        &mut self,
        dir: &Path,
        is_workspace_member: bool,
    ) -> Result<String, WorkspaceError> {
        let canonical = canonicalize_best_effort(dir);
        if let Some(existing_name) = self.dir_to_name.get(&canonical) {
            if is_workspace_member && let Some(info) = self.packages.get_mut(existing_name) {
                info.is_workspace_member = true;
            }
            return Ok(existing_name.clone());
        }

        let manifest_path = canonical.join(MANIFEST_FILE_NAME);
        let (raw, manifest_source) = match self
            .discovered
            .take_if(|(path, _, _)| *path == manifest_path)
        {
            Some((_, manifest, source)) => (manifest, source),
            None => read_manifest_with_source(&manifest_path)?,
        };
        let pkg_sec = raw
            .package
            .ok_or_else(|| WorkspaceError::MemberMissingPackage {
                manifest_path: manifest_path.clone(),
            })?;

        if let Some(pos) = self
            .visiting_stack
            .iter()
            .position(|(d, _)| d == &canonical)
        {
            let mut chain: Vec<String> = self.visiting_stack[pos..]
                .iter()
                .map(|(_, n)| n.clone())
                .collect();
            chain.push(pkg_sec.name.clone());
            return Err(WorkspaceError::CyclicDependency { chain });
        }

        if let Some(existing) = self.packages.get(&pkg_sec.name)
            && existing.manifest_dir != canonical
        {
            return Err(WorkspaceError::DuplicatePackageName {
                name: pkg_sec.name,
                first_dir: existing.manifest_dir.clone(),
                second_dir: canonical,
            });
        }

        self.sources.warn_left_out(&canonical, &pkg_sec.name);
        if !raw.rust.is_empty()
            && let Some(repository) = repository_of(&canonical)
        {
            let paths = raw.rust.values().flat_map(|c| [&c.path, &c.adapter]);
            for path in paths.flatten() {
                inside(&repository, &canonical, path).map_err(|reason| SourceError::Outside {
                    package: pkg_sec.name.clone(),
                    reason,
                })?;
            }
            self.sources
                .check_rust(&canonical, &pkg_sec.name, self.has_rust_lock)?;
        }
        if !raw.sources.is_empty()
            && let Some((root, _)) = owning_workspace(&canonical)?
            && root != canonical
        {
            return Err(SourceError::InMember {
                package: pkg_sec.name,
                root,
            }
            .into());
        }

        self.visiting_stack
            .push((canonical.clone(), pkg_sec.name.clone()));

        let mut resolved_deps = BTreeMap::new();
        for (alias, spec) in &raw.dependencies {
            let user = (pkg_sec.name.as_str(), canonical.as_path(), &raw.sources);
            let Some(dep_dir) = self.resolve_dep_path(user, alias, spec)? else {
                continue;
            };
            let dep_pkg_name = self.load_package_recursive(&dep_dir, false)?;
            resolved_deps.insert(
                alias.clone(),
                ResolvedDepEdge {
                    alias: alias.clone(),
                    dir: dep_dir,
                    package_name: dep_pkg_name,
                },
            );
        }

        self.visiting_stack.pop();

        let targets = discover_package_targets(&canonical, &pkg_sec.name)?;
        let version = self.version_of(&canonical, &manifest_path, &pkg_sec.version)?;
        let info = PackageInfo {
            name: pkg_sec.name.clone(),
            version,
            manifest_dir: canonical.clone(),
            manifest_path,
            manifest_source,
            target_override: pkg_sec.target,
            is_workspace_member,
            targets,
            dependencies: resolved_deps,
            dev_dependencies: BTreeMap::new(),
            rust_deps: raw.rust,
            files: raw.files,
        };

        self.dir_to_name.insert(canonical, pkg_sec.name.clone());
        self.packages.insert(pkg_sec.name.clone(), info);

        Ok(pkg_sec.name)
    }

    /// The workspace that a package belongs to, which can differ from the one
    /// being built. A package below the current root that no member list names
    /// keeps using the current one.
    fn owner(&mut self, package: &Path) -> Result<Option<Arc<Shared>>, WorkspaceError> {
        if let Some(owner) = self.owners.get(package) {
            return Ok(owner.clone());
        }
        let owner = match (owning_workspace(package)?, &self.workspace_root) {
            (Some((root, _)), Some(current)) if root == *current => self.shared.clone(),
            (Some((root, manifest)), _) => Some(Arc::new(Shared::of(&root, &manifest))),
            (None, Some(current)) if package.starts_with(current) => self.shared.clone(),
            (None, _) => None,
        };
        self.owners.insert(package.to_path_buf(), owner.clone());
        Ok(owner)
    }

    /// The folder of a dependency. `None` leaves it out of the graph.
    fn resolve_dep_path(
        &mut self,
        (pkg_name, pkg_dir, own_sources): User<'_>,
        dep_alias: &str,
        spec: &DependencySpec,
    ) -> Result<Option<PathBuf>, WorkspaceError> {
        let unsupported = |version: Option<&String>| {
            WorkspaceError::Manifest(ManifestError::UnsupportedRegistryDependency {
                manifest_path: pkg_dir.join(MANIFEST_FILE_NAME),
                package: pkg_name.to_string(),
                dependency: dep_alias.to_string(),
                version: version.map_or_else(|| "*".to_string(), Clone::clone),
            })
        };
        let detail = match spec {
            DependencySpec::Version(version) => return Err(unsupported(Some(version))),
            DependencySpec::Detailed(detail) => detail,
        };
        let owner = self.owner(pkg_dir)?;

        // `workspace = true` stands for what the workspace says, seen from its root.
        let (base, path, from, version) = if detail.workspace == Some(true) {
            let Some(shared) = &owner else {
                return Err(WorkspaceError::WorkspaceDependencyOutsideWorkspace {
                    package: pkg_name.to_string(),
                    dependency: dep_alias.to_string(),
                });
            };
            match shared.dependencies.get(dep_alias) {
                Some(DependencySpec::Detailed(d)) => {
                    (shared.root.as_path(), &d.path, &d.from, &d.version)
                }
                _ => {
                    return Err(WorkspaceError::UnknownWorkspaceDependency {
                        package: pkg_name.to_string(),
                        dependency: dep_alias.to_string(),
                    });
                }
            }
        } else {
            (pkg_dir, &detail.path, &detail.from, &detail.version)
        };

        let candidate = if let Some(path) = path {
            match repository_of(pkg_dir) {
                Some(repository) => {
                    inside(&repository, base, path).map_err(|reason| SourceError::Outside {
                        package: pkg_name.to_string(),
                        reason,
                    })?
                }
                // Joining an absolute path replaces the folder.
                None => base.join(path),
            }
        } else if let Some(name) = from {
            let shared = owner.as_ref().map(|owner| &owner.sources);
            let spec = own_sources
                .get(name)
                .or_else(|| shared.and_then(|sources| sources.get(name)))
                .ok_or_else(|| {
                    let place = owner.as_ref().map_or(pkg_dir, |owner| owner.root.as_path());
                    SourceError::UnknownName {
                        package: pkg_name.to_string(),
                        dependency: dep_alias.to_string(),
                        name: name.clone(),
                        manifest: place.join(MANIFEST_FILE_NAME),
                    }
                })?;
            let user = (pkg_name, pkg_dir);
            let found = self.sources.package(user, dep_alias, (name, spec))?;
            let Some(folder) = found else { return Ok(None) };
            folder
        } else {
            return Err(unsupported(version.as_ref()));
        };

        let dep_manifest = candidate.join(MANIFEST_FILE_NAME);
        if !candidate.is_dir() || !dep_manifest.is_file() {
            return Err(WorkspaceError::DependencyNotFound {
                package: pkg_name.to_string(),
                dependency: dep_alias.to_string(),
                path: candidate,
            });
        }

        Ok(Some(canonicalize_best_effort(&candidate)))
    }
}

pub(crate) fn compute_topo_order(
    packages: &BTreeMap<String, PackageInfo>,
    root_pkg: &str,
    include_root_dev_deps: bool,
) -> Result<Vec<String>, WorkspaceError> {
    let mut state = BTreeMap::new();
    let mut order = Vec::new();
    visit_topo_order(
        packages,
        root_pkg,
        include_root_dev_deps,
        &mut state,
        &mut order,
    )?;
    Ok(order)
}

fn visit_topo_order(
    packages: &BTreeMap<String, PackageInfo>,
    root_pkg: &str,
    include_root_dev_deps: bool,
    state: &mut BTreeMap<String, u8>,
    order: &mut Vec<String>,
) -> Result<(), WorkspaceError> {
    // 0 = unvisited, 1 = visiting, 2 = done
    struct DfsCtx<'a> {
        packages: &'a BTreeMap<String, PackageInfo>,
        root_pkg: &'a str,
        include_root_dev_deps: bool,
        state: &'a mut BTreeMap<String, u8>,
        stack: Vec<String>,
        order: &'a mut Vec<String>,
    }

    impl DfsCtx<'_> {
        fn visit(&mut self, name: &str) -> Result<(), WorkspaceError> {
            match self.state.get(name).copied().unwrap_or(0) {
                2 => return Ok(()),
                1 => {
                    let pos = self.stack.iter().position(|s| s == name).unwrap_or(0);
                    let mut chain = self.stack[pos..].to_vec();
                    chain.push(name.to_string());
                    return Err(WorkspaceError::CyclicDependency { chain });
                }
                _ => {}
            }

            let Some(pkg) = self.packages.get(name) else {
                return Err(WorkspaceError::UnknownPackage {
                    name: name.to_string(),
                    available: self.packages.keys().cloned().collect(),
                });
            };

            self.state.insert(name.to_string(), 1);
            self.stack.push(name.to_string());

            for edge in pkg.dependencies.values() {
                self.visit(&edge.package_name)?;
            }
            if self.include_root_dev_deps && name == self.root_pkg {
                for edge in pkg.dev_dependencies.values() {
                    self.visit(&edge.package_name)?;
                }
            }

            self.stack.pop();
            self.state.insert(name.to_string(), 2);
            self.order.push(name.to_string());
            Ok(())
        }
    }

    let mut ctx = DfsCtx {
        packages,
        root_pkg,
        include_root_dev_deps,
        state,
        stack: Vec::new(),
        order,
    };
    ctx.visit(root_pkg)
}

/// Discovers Cargo-style `lib`, `bin`, and `tests/*.finch` targets for a package.
pub fn discover_package_targets(
    manifest_dir: &Path,
    package_name: &str,
) -> Result<PackageTargets, WorkspaceError> {
    let source_root = source_root_of(manifest_dir);

    let lib_file = source_root.join("lib.finch");
    let main_file = source_root.join("main.finch");
    let has_lib_file = lib_file.is_file();
    let has_main_file = main_file.is_file();

    let main_has_entry_fn = if has_main_file {
        let src = fs::read_to_string(&main_file).map_err(WorkspaceError::io(&main_file))?;
        source_defines_top_level_main(&src)
    } else {
        false
    };

    let mut bins = Vec::new();
    if has_main_file && main_has_entry_fn {
        bins.push(BinTarget {
            name: package_name.to_string(),
            path: main_file.clone(),
            is_default_main: true,
        });
    }

    // Discover `src/bin/*.finch`.
    let programs = finch_programs(&source_root.join("bin"))?;
    bins.extend(programs.into_iter().map(|(name, path)| BinTarget {
        name,
        path,
        is_default_main: false,
    }));

    // Discover library target:
    // - Explicit `src/lib.finch`, OR
    // - Any package without `func main()` in `src/` that contains `.finch` files outside `src/bin/`.
    let lib = if has_lib_file {
        Some(LibTarget {
            entry_path: lib_file,
            source_root: source_root.clone(),
            has_lib_file: true,
        })
    } else if !main_has_entry_fn {
        let non_bin_files = collect_non_bin_finch_files(&source_root)?;
        non_bin_files.first().map(|first| LibTarget {
            entry_path: first.clone(),
            source_root: source_root.clone(),
            has_lib_file: false,
        })
    } else {
        None
    };

    // Discover integration tests under `tests/*.finch`.
    let integration_tests = finch_programs(&manifest_dir.join("tests"))?
        .into_iter()
        .map(|(name, path)| IntegrationTestTarget { name, path })
        .collect();

    Ok(PackageTargets {
        lib,
        bins,
        integration_tests,
    })
}

/// Checks whether a Finch source string declares a top-level `func main(`.
pub fn source_defines_top_level_main(source: &str) -> bool {
    let mut bag = DiagnosticBag::new();
    let tokens = lex(FileId::new(0), source, &mut bag);
    let mut brace_depth: usize = 0;

    for (idx, tok) in tokens.iter().enumerate() {
        match &tok.kind {
            TokenKind::LBrace => {
                brace_depth = brace_depth.saturating_add(1);
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            TokenKind::Kw(Keyword::Func) if brace_depth == 0 => {
                if let Some(next) = tokens.get(idx + 1)
                    && matches!(&next.kind, TokenKind::Ident(name) if name == "main")
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Loads all library `ModuleInput`s for `pkg` under root module name `root_mod_name`,
/// excluding `src/bin/` and excluding `src/main.finch` when it is a separate binary entry.
pub fn load_library_modules(
    pkg: &PackageInfo,
    root_mod_name: &str,
) -> Result<Vec<ModuleInput>, WorkspaceError> {
    let Some(lib) = &pkg.targets.lib else {
        return Err(WorkspaceError::NoLibraryTarget {
            package: pkg.name.clone(),
        });
    };
    let exclude_main = pkg.targets.bins.iter().any(|b| b.is_default_main);
    let mut modules = Vec::new();
    collect_module_tree(
        &lib.source_root,
        root_mod_name,
        &pkg.name,
        true,
        exclude_main,
        &mut modules,
    )?;
    if modules.is_empty() {
        return Err(WorkspaceError::NoSourceFiles {
            package: pkg.name.clone(),
            source_root: lib.source_root.clone(),
        });
    }
    Ok(modules)
}

/// Loads all `ModuleInput`s for a pure-binary package's default `src/main.finch`
/// (when there is no separate `src/lib.finch`), including sibling `.finch` files
/// and non-`bin` subdirectories under `src/`.
pub fn load_pure_main_modules(pkg: &PackageInfo) -> Result<Vec<ModuleInput>, WorkspaceError> {
    let source_root = pkg.source_root();
    let mut modules = Vec::new();
    collect_module_tree(
        &source_root,
        &pkg.name,
        &pkg.name,
        true,
        false,
        &mut modules,
    )?;
    if modules.is_empty() {
        return Err(WorkspaceError::NoSourceFiles {
            package: pkg.name.clone(),
            source_root,
        });
    }
    Ok(modules)
}

/// The modules of a folder that is no source folder of a package.
pub(crate) fn load_module_folder(
    dir: &Path,
    module: &str,
    package: &str,
) -> Result<Vec<ModuleInput>, WorkspaceError> {
    let mut modules = Vec::new();
    collect_module_tree(dir, module, package, false, false, &mut modules)?;
    Ok(modules)
}

fn collect_module_tree(
    dir: &Path,
    mod_name: &str,
    pkg_name: &str,
    is_src_root: bool,
    exclude_root_main: bool,
    out: &mut Vec<ModuleInput>,
) -> Result<(), WorkspaceError> {
    let entries = read_sorted_dir(dir)?;
    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
        else {
            continue;
        };
        if path.is_dir() {
            if !include_source_dir(name.as_bytes(), is_src_root) {
                continue;
            }
            subdirs.push((path, name));
        } else if is_finch_file(&path) {
            if is_src_root && exclude_root_main && name == "main.finch" {
                continue;
            }
            let content = fs::read_to_string(&path).map_err(WorkspaceError::io(&path))?;
            files.push((path.display().to_string(), content));
        }
    }

    if !files.is_empty() {
        out.push(ModuleInput {
            name: mod_name.to_string(),
            package_name: Some(pkg_name.to_string()),
            files,
        });
    }

    for (sub_path, sub_name) in subdirs {
        let child_mod = child_module_name(mod_name, &sub_name);
        collect_module_tree(&sub_path, &child_mod, pkg_name, false, false, out)?;
    }

    Ok(())
}

fn collect_non_bin_finch_files(source_root: &Path) -> Result<Vec<PathBuf>, WorkspaceError> {
    let mut out = Vec::new();
    collect_finch_files(source_root, true, &mut out)?;
    out.sort();
    Ok(out)
}

/// Add every Finch file below `dir`. The root of a library leaves out `bin`.
pub(crate) fn collect_finch_files(
    dir: &Path,
    is_src_root: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), WorkspaceError> {
    for entry in read_sorted_dir(dir)? {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if include_source_dir(name.as_bytes(), is_src_root) {
                collect_finch_files(&path, false, out)?;
            }
        } else if is_finch_file(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_finch_file(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some("finch")
}

/// Each Finch file directly in `dir`, with its name. A missing directory has none.
fn finch_programs(dir: &Path) -> Result<Vec<(String, PathBuf)>, WorkspaceError> {
    let mut programs = Vec::new();
    if dir.is_dir() {
        for entry in read_sorted_dir(dir)? {
            let path = entry.path();
            if path.is_file()
                && is_finch_file(&path)
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !stem.is_empty()
            {
                programs.push((stem.to_string(), path));
            }
        }
    }
    Ok(programs)
}

fn read_sorted_dir(dir: &Path) -> Result<Vec<fs::DirEntry>, WorkspaceError> {
    let rd = fs::read_dir(dir).map_err(WorkspaceError::io(dir))?;
    let mut entries = Vec::new();
    for item in rd {
        let entry = item.map_err(WorkspaceError::io(dir))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

#[cfg(all(test, not(kani)))]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn directory_walk_separates_only_root_binaries() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for sub in [
            "bin",
            "kit/bin",
            "kit/target",
            "kit/.cache",
            "target",
            "targets",
            "目标",
        ] {
            let dir = root.join(sub);
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("unit.finch"), "")?;
            fs::write(dir.join("notes.txt"), "")?;
        }
        let mut expected = vec![
            root.join("kit/bin/unit.finch"),
            root.join("targets/unit.finch"),
            root.join("目标/unit.finch"),
        ];
        expected.sort();
        assert_eq!(collect_non_bin_finch_files(root)?, expected);
        let mut all = Vec::new();
        collect_finch_files(root, false, &mut all)?;
        expected.push(root.join("bin/unit.finch"));
        expected.sort();
        all.sort();
        assert_eq!(all, expected);
        Ok(())
    }

    /// A package may be called `main`. Its subdirectory is the module `sub`,
    /// as under `finchc` and in the editor, and was `main.sub` here before.
    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn a_subdirectory_of_a_package_named_main_has_no_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir_all(root.join("src/sub/deep"))?;
        fs::create_dir_all(root.join("src/node_modules"))?;
        fs::write(
            root.join(MANIFEST_FILE_NAME),
            "[package]\nname = \"main\"\nversion = \"0.1.0\"\n",
        )?;
        fs::write(root.join("src/main.finch"), "func main() {}\n")?;
        fs::write(root.join("src/sub/one.finch"), "")?;
        fs::write(root.join("src/sub/deep/two.finch"), "")?;
        fs::write(root.join("src/node_modules/three.finch"), "")?;
        let ws = Workspace::discover(root, None, None, SourceAccess::Offline)?;
        let names = |modules: Vec<ModuleInput>| -> Vec<String> {
            modules.into_iter().map(|module| module.name).collect()
        };
        let modules = load_pure_main_modules(ws.package("main")?)?;
        assert_eq!(names(modules), ["main", "node_modules", "sub", "sub.deep"]);

        // Another root name keeps its prefix.
        let renamed = root.join(MANIFEST_FILE_NAME);
        fs::write(
            &renamed,
            "[package]\nname = \"birds\"\nversion = \"0.1.0\"\n",
        )?;
        let ws = Workspace::discover(root, None, None, SourceAccess::Offline)?;
        let modules = load_pure_main_modules(ws.package("birds")?)?;
        assert_eq!(
            names(modules),
            ["birds", "birds.node_modules", "birds.sub", "birds.sub.deep"]
        );
        Ok(())
    }
}
