//! Cargo-style `finch.toml` manifest parsing and ancestor discovery for both
//! `[workspace]` roots and individual `[package]` manifests.

use core::fmt;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;
use finch_bindgen::files::{FileTable, validate_files};
use finch_bindgen::sources::{SourceTable, repository_of, validate_sources};
use finch_bindgen::version::Version;
use finch_bindgen::{
    BindgenError, PackageSection, RustPackageConfig, refuse_unused_dependency_keys, validate_target,
};
pub use finchc::scaffold::is_valid_package_name;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};

/// Canonical manifest filename recognized by `finch`.
pub const MANIFEST_FILE_NAME: &str = "finch.toml";

/// Raw parsed representation of a `finch.toml` manifest, which may define
/// `[workspace]`, `[package]`, or both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawManifest {
    /// Optional Cargo-style workspace configuration.
    #[serde(default)]
    pub workspace: Option<WorkspaceSection>,
    /// Optional package metadata section.
    #[serde(default)]
    pub package: Option<PackageSection>,
    /// Normal Finch package dependencies (`[dependencies]`).
    #[serde(default)]
    pub dependencies: BTreeMap<String, PkgDependencySpec>,
    /// Test-only Finch package dependencies (`[dev-dependencies]`).
    #[serde(rename = "dev-dependencies", default)]
    pub dev_dependencies: BTreeMap<String, PkgDependencySpec>,
    /// Git repositories that `from` refers to (`[sources.<name>]`).
    #[serde(default)]
    pub sources: SourceTable,
    /// Folders that a program of this package carries (`[files]`).
    #[serde(default)]
    pub files: FileTable,
    /// Rust crate bindings (`[rust.<pkg>]`).
    #[serde(default)]
    pub rust: BTreeMap<String, RustPackageConfig>,
    /// Releases that the authors took back (`[release]`). Only the manifest
    /// at the root of a repository counts.
    #[serde(default)]
    pub release: Option<finch_bindgen::manifest::ReleaseSection>,
}

/// `[workspace]` section in a workspace root `finch.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSection {
    /// Relative paths to member package directories.
    #[serde(default)]
    pub members: Vec<String>,
    /// Shared workspace dependencies referenced via `{ workspace = true }`.
    #[serde(default)]
    pub dependencies: BTreeMap<String, WorkspaceDependencySpec>,
    /// The version of every package in the workspace. A repository has one
    /// version, because a project uses one commit of it.
    #[serde(default)]
    pub version: Option<String>,
}

/// Serde also fills a struct from a list, field by field. `x = ["../x"]` would
/// then mean a path.
fn table_only<'de, D: Deserializer<'de>, T: DeserializeOwned>(source: D) -> Result<T, D::Error> {
    let table = toml::Table::deserialize(source)?;
    T::deserialize(table).map_err(D::Error::custom)
}

/// Dependency entry inside `[workspace.dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected a table such as `{ path = \"../name\" }` or `{ from = \"source\" }`"
)]
pub enum WorkspaceDependencySpec {
    /// Shorthand version string (deferred until a third-party registry exists).
    Version(String),
    /// Detailed table (`{ path = "..." }`).
    Detailed(#[serde(deserialize_with = "table_only")] WorkspaceDetailedDep),
}

/// Detailed table entry in `[workspace.dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDetailedDep {
    /// Local path relative to the workspace root.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Name of an entry in `[sources]` whose repository has the package.
    #[serde(default)]
    pub from: Option<String>,
    /// Optional version requirement.
    #[serde(default)]
    pub version: Option<String>,
    /// Optional feature flags.
    #[serde(default)]
    pub features: Vec<String>,
}

/// Dependency entry inside `[dependencies]` or `[dev-dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected a table such as `{ path = \"../name\" }` or `{ from = \"source\" }`"
)]
pub enum PkgDependencySpec {
    /// Shorthand version requirement (e.g. `http = "0.2"`), currently deferred.
    Version(String),
    /// Detailed table (`{ path = "..." }` or `{ workspace = true }`).
    Detailed(#[serde(deserialize_with = "table_only")] PkgDetailedDep),
}

/// Detailed dependency table in `[dependencies]` or `[dev-dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PkgDetailedDep {
    /// Local path relative to the declaring package directory.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Name of an entry in `[sources]` whose repository has the package.
    #[serde(default)]
    pub from: Option<String>,
    /// Inherit dependency path from enclosing `[workspace.dependencies]`.
    #[serde(default)]
    pub workspace: Option<bool>,
    /// Optional version requirement.
    #[serde(default)]
    pub version: Option<String>,
    /// Optional feature flags.
    #[serde(default)]
    pub features: Vec<String>,
}

/// Errors produced when discovering, parsing, or validating `finch.toml`.
#[derive(Debug)]
pub enum ManifestError {
    /// No `finch.toml` found in `start_dir` or any ancestor directory.
    NotFound { start_dir: PathBuf },
    /// Explicit `--manifest-path` does not point to a valid `finch.toml` or directory.
    InvalidManifestPath { path: PathBuf },
    /// TOML syntax or schema error while parsing `finch.toml`.
    Parse { path: PathBuf, message: String },
    /// Manifest defines neither `[package]` nor `[workspace]`.
    MissingPackageOrWorkspace { path: PathBuf },
    /// Package name fails identifier rules.
    InvalidPackageName { path: PathBuf, name: String },
    /// Target triple validation failed.
    Target(BindgenError),
    /// An entry of `[sources]` is wrong.
    InvalidSource { path: PathBuf, reason: String },
    /// A `version` is not one, is missing, or differs from that of the workspace.
    InvalidVersion { path: PathBuf, reason: String },
    /// An entry of `[files]` is wrong.
    InvalidFiles { path: PathBuf, reason: String },
    /// Dependency uses a version-only third-party registry specification.
    UnsupportedRegistryDependency {
        manifest_path: PathBuf,
        package: String,
        dependency: String,
        version: String,
    },
    /// Dependency specifies conflicting or incomplete table keys.
    InvalidDependencySpec {
        manifest_path: PathBuf,
        package: String,
        dependency: String,
        reason: String,
    },
    /// Underlying filesystem error.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<BindgenError> for ManifestError {
    fn from(err: BindgenError) -> Self {
        Self::Target(err)
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { start_dir } => write!(
                f,
                "could not find `{MANIFEST_FILE_NAME}` in `{}` or any parent directory; run `finch init` or `finch new <name>`",
                start_dir.display()
            ),
            Self::InvalidManifestPath { path } => write!(
                f,
                "manifest path `{}` does not exist or is not a `{MANIFEST_FILE_NAME}` file",
                path.display()
            ),
            Self::Parse { path, message } => {
                write!(f, "failed to parse `{}`: {message}", path.display())
            }
            Self::MissingPackageOrWorkspace { path } => write!(
                f,
                "manifest `{}` must declare `[package]`, `[workspace]`, or both",
                path.display()
            ),
            Self::InvalidPackageName { path, name } => write!(
                f,
                "invalid package name `{name}` in `{}`: must start with an ASCII letter or `_` and contain only ASCII letters, digits, `_`, or `-`",
                path.display()
            ),
            Self::Target(err) => write!(f, "{err}"),
            Self::InvalidSource { path, reason }
            | Self::InvalidVersion { path, reason }
            | Self::InvalidFiles { path, reason } => {
                write!(f, "{reason} (`{}`)", path.display())
            }
            Self::UnsupportedRegistryDependency {
                manifest_path,
                package,
                dependency,
                version,
            } => write!(
                f,
                "third-party registry dependencies are deferred: `{dependency} = \"{version}\"` in `{package}` (`{}`) cannot be fetched from a registry yet; name a git repository in `[sources]` and write `{dependency} = {{ from = \"<source>\" }}`, or use a local path `{dependency} = {{ path = \"../{dependency}\" }}` or workspace dependency `{dependency} = {{ workspace = true }}`",
                manifest_path.display()
            ),
            Self::InvalidDependencySpec {
                manifest_path,
                package,
                dependency,
                reason,
            } => write!(
                f,
                "invalid dependency `{dependency}` in `{package}` (`{}`): {reason}",
                manifest_path.display()
            ),
            Self::Io { path, source } => {
                write!(f, "I/O error reading `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ManifestError {}

impl RawManifest {
    /// Reads and validates a `finch.toml` manifest from disk.
    pub fn from_path(path: &Path) -> Result<Self, ManifestError> {
        Self::read_with_source(path).map(|(manifest, _)| manifest)
    }

    /// Keep the exact bytes used for dependency resolution available to the build cache.
    pub(crate) fn read_with_source(path: &Path) -> Result<(Self, String), ManifestError> {
        let src = fs::read_to_string(path).map_err(|source| ManifestError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok((Self::parse_str(path, &src)?, src))
    }

    /// Parses and validates a `finch.toml` manifest from string contents.
    pub fn parse_str(path: &Path, src: &str) -> Result<Self, ManifestError> {
        let manifest: Self = toml::from_str(src).map_err(|err| ManifestError::Parse {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        manifest.validate(path)?;
        Ok(manifest)
    }

    /// Validates structural invariants of this manifest.
    pub fn validate(&self, path: &Path) -> Result<(), ManifestError> {
        if self.package.is_none() && self.workspace.is_none() {
            return Err(ManifestError::MissingPackageOrWorkspace {
                path: path.to_path_buf(),
            });
        }

        if let Some(pkg) = &self.package {
            if !is_valid_package_name(&pkg.name) {
                return Err(ManifestError::InvalidPackageName {
                    path: path.to_path_buf(),
                    name: pkg.name.clone(),
                });
            }
            if let Some(target_triple) = &pkg.target {
                let _ = validate_target(Some(target_triple))?;
            }
        }

        let own = self.package.as_ref().map(|package| &package.version);
        let shared = self.workspace.as_ref().and_then(|w| w.version.as_ref());
        for version in [own, shared].into_iter().flatten() {
            // A member may leave its version to the workspace.
            if !version.is_empty() {
                Version::parse(version).map_err(|reason| ManifestError::InvalidVersion {
                    path: path.to_path_buf(),
                    reason: format!("`version = {version:?}`: {reason}"),
                })?;
            }
        }

        if let Some(release) = &self.release {
            release
                .validate()
                .map_err(|reason| ManifestError::InvalidVersion {
                    path: path.to_path_buf(),
                    reason,
                })?;
        }

        validate_sources(&self.sources).map_err(|reason| ManifestError::InvalidSource {
            path: path.to_path_buf(),
            reason,
        })?;

        validate_files(&self.files)
            .and_then(|()| match &self.package {
                None if !self.files.is_empty() => {
                    Err("`[files]` belongs into the manifest of a package".to_owned())
                }
                _ => Ok(()),
            })
            .map_err(|reason| ManifestError::InvalidFiles {
                path: path.to_path_buf(),
                reason,
            })?;

        if let Some(ws) = &self.workspace {
            for (dep_name, spec) in &ws.dependencies {
                match spec {
                    WorkspaceDependencySpec::Version(ver) => {
                        return Err(ManifestError::UnsupportedRegistryDependency {
                            manifest_path: path.to_path_buf(),
                            package: "[workspace.dependencies]".to_string(),
                            dependency: dep_name.clone(),
                            version: ver.clone(),
                        });
                    }
                    WorkspaceDependencySpec::Detailed(d)
                        if d.path.is_none() && d.from.is_none() =>
                    {
                        return Err(ManifestError::UnsupportedRegistryDependency {
                            manifest_path: path.to_path_buf(),
                            package: "[workspace.dependencies]".to_string(),
                            dependency: dep_name.clone(),
                            version: d.version.clone().unwrap_or_else(|| "*".to_string()),
                        });
                    }
                    WorkspaceDependencySpec::Detailed(d) => {
                        let both = d.path.is_some() && d.from.is_some();
                        refuse_two_places(both)
                            .and_then(|()| {
                                refuse_unused_dependency_keys(d.version.as_deref(), &d.features)
                            })
                            .map_err(|reason| ManifestError::InvalidDependencySpec {
                                manifest_path: path.to_path_buf(),
                                package: "[workspace.dependencies]".to_string(),
                                dependency: dep_name.clone(),
                                reason,
                            })?;
                    }
                }
            }
        }

        let pkg_label = self
            .package
            .as_ref()
            .map(|p| p.name.as_str())
            .unwrap_or("<workspace>");
        validate_dep_table(path, pkg_label, &self.dependencies)?;
        validate_dep_table(path, pkg_label, &self.dev_dependencies)?;

        Ok(())
    }

    /// Validates and resolves the target platform for this manifest given an optional CLI override.
    pub fn resolve_target(
        &self,
        explicit_target: Option<&str>,
    ) -> Result<SupportedTarget, ManifestError> {
        let pkg_target = self.package.as_ref().and_then(|p| p.target.as_deref());
        validate_target(explicit_target.or(pkg_target)).map_err(ManifestError::from)
    }
}

fn refuse_two_places(both: bool) -> Result<(), String> {
    if both {
        return Err("cannot specify both `path` and `from`".to_owned());
    }
    Ok(())
}

fn validate_dep_table(
    manifest_path: &Path,
    pkg_name: &str,
    deps: &BTreeMap<String, PkgDependencySpec>,
) -> Result<(), ManifestError> {
    for (dep_name, spec) in deps {
        match spec {
            PkgDependencySpec::Version(ver) => {
                return Err(ManifestError::UnsupportedRegistryDependency {
                    manifest_path: manifest_path.to_path_buf(),
                    package: pkg_name.to_string(),
                    dependency: dep_name.clone(),
                    version: ver.clone(),
                });
            }
            PkgDependencySpec::Detailed(d) => {
                let uses_ws = d.workspace == Some(true);
                let has_place = d.path.is_some() || d.from.is_some();
                if uses_ws && has_place {
                    return Err(ManifestError::InvalidDependencySpec {
                        manifest_path: manifest_path.to_path_buf(),
                        package: pkg_name.to_string(),
                        dependency: dep_name.clone(),
                        reason: format!(
                            "cannot specify both `workspace = true` and `{}`",
                            if d.path.is_some() { "path" } else { "from" }
                        ),
                    });
                }
                if d.workspace == Some(false) && !has_place {
                    return Err(ManifestError::InvalidDependencySpec {
                        manifest_path: manifest_path.to_path_buf(),
                        package: pkg_name.to_string(),
                        dependency: dep_name.clone(),
                        reason: "`workspace = false` requires a local `path = \"...\"` or `from = \"...\"`".to_string(),
                    });
                }
                if !uses_ws && !has_place {
                    return Err(ManifestError::UnsupportedRegistryDependency {
                        manifest_path: manifest_path.to_path_buf(),
                        package: pkg_name.to_string(),
                        dependency: dep_name.clone(),
                        version: d.version.clone().unwrap_or_else(|| "*".to_string()),
                    });
                }
                let both = d.path.is_some() && d.from.is_some();
                refuse_two_places(both)
                    .and_then(|()| refuse_unused_dependency_keys(d.version.as_deref(), &d.features))
                    .map_err(|reason| ManifestError::InvalidDependencySpec {
                        manifest_path: manifest_path.to_path_buf(),
                        package: pkg_name.to_string(),
                        dependency: dep_name.clone(),
                        reason,
                    })?;
            }
        }
    }
    Ok(())
}

/// Resolves an explicit `--manifest-path` or walks upward from `cwd` to find
/// the nearest `finch.toml`.
pub fn locate_manifest(
    cwd: &Path,
    explicit_manifest_path: Option<&Path>,
) -> Result<PathBuf, ManifestError> {
    if let Some(explicit) = explicit_manifest_path {
        let candidate = if explicit.is_absolute() {
            explicit.to_path_buf()
        } else {
            cwd.join(explicit)
        };
        if candidate.is_file() {
            if candidate.file_name().and_then(|n| n.to_str()) == Some(MANIFEST_FILE_NAME) {
                return Ok(canonicalize_best_effort(&candidate));
            }
            return Err(ManifestError::InvalidManifestPath { path: candidate });
        }
        if candidate.is_dir() {
            let nested = candidate.join(MANIFEST_FILE_NAME);
            if nested.is_file() {
                return Ok(canonicalize_best_effort(&nested));
            }
        }
        return Err(ManifestError::InvalidManifestPath { path: candidate });
    }

    find_nearest_manifest(cwd).ok_or_else(|| ManifestError::NotFound {
        start_dir: cwd.to_path_buf(),
    })
}

/// Walks upward from `start_dir` returning the first `finch.toml` found.
pub fn find_nearest_manifest(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = canonicalize_best_effort(start_dir);
    loop {
        let candidate = cur.join(MANIFEST_FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Walks upward from `start_dir` looking for an ancestor `finch.toml` declaring `[workspace]`.
/// In a stored repository, the search ends at the root of the repository.
pub fn find_enclosing_workspace(
    start_dir: &Path,
) -> Result<Option<(PathBuf, RawManifest)>, ManifestError> {
    let mut cur = canonicalize_best_effort(start_dir);
    let last = repository_of(&cur);
    loop {
        let candidate = cur.join(MANIFEST_FILE_NAME);
        if candidate.is_file() {
            let parsed = RawManifest::from_path(&candidate)?;
            if parsed.workspace.is_some() {
                return Ok(Some((cur, parsed)));
            }
        }
        if last.as_ref() == Some(&cur) || !cur.pop() {
            return Ok(None);
        }
    }
}

/// Canonicalizes `path` when possible, falling back to the original path on error.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
