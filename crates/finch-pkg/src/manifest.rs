//! Cargo-style `finch.toml` manifest parsing and ancestor discovery for both
//! `[workspace]` roots and individual `[package]` manifests.

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;
use finch_bindgen::sources::repository_of;
use finch_bindgen::{BindgenError, ManifestFault, PackageSection, validate_target};
pub use finchc::scaffold::is_valid_package_name;

/// Canonical manifest filename recognized by `finch`.
pub const MANIFEST_FILE_NAME: &str = "finch.toml";

/// A parsed `finch.toml`, which may define `[workspace]`, `[package]`, or both.
/// The schema and its rules are those of `finch-bindgen`.
pub type RawManifest = finch_bindgen::Manifest<Option<PackageSection>>;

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

/// Reads and validates a `finch.toml` manifest from disk.
pub fn read_manifest(path: &Path) -> Result<RawManifest, ManifestError> {
    read_manifest_with_source(path).map(|(manifest, _)| manifest)
}

/// Keep the exact bytes used for dependency resolution available to the build cache.
pub(crate) fn read_manifest_with_source(
    path: &Path,
) -> Result<(RawManifest, String), ManifestError> {
    let src = fs::read_to_string(path).map_err(|source| ManifestError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok((parse_manifest(path, &src)?, src))
}

/// Parses and validates a `finch.toml` manifest from string contents.
pub fn parse_manifest(path: &Path, src: &str) -> Result<RawManifest, ManifestError> {
    let manifest: RawManifest = toml::from_str(src).map_err(|err| ManifestError::Parse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    let package = manifest.package.as_ref().map(|p| p.name.as_str());
    match manifest.check(true) {
        Ok(()) => Ok(manifest),
        Err(fault) => Err(ManifestError::of(path, package, fault)),
    }
}

/// Validates and resolves the target platform of a manifest given an optional CLI override.
pub fn resolve_target(
    manifest: &RawManifest,
    explicit_target: Option<&str>,
) -> Result<SupportedTarget, ManifestError> {
    let pkg_target = manifest.package.as_ref().and_then(|p| p.target.as_deref());
    validate_target(explicit_target.or(pkg_target)).map_err(ManifestError::from)
}

impl ManifestError {
    /// Says where a broken rule of the schema is: the file and, for a
    /// dependency, the package or table that declares it.
    fn of(path: &Path, package: Option<&str>, fault: ManifestFault) -> Self {
        let path = path.to_path_buf();
        let table = |shared: bool| match shared {
            true => "[workspace.dependencies]".to_owned(),
            false => package.unwrap_or("<workspace>").to_owned(),
        };
        match fault {
            ManifestFault::NoPackageOrWorkspace => Self::MissingPackageOrWorkspace { path },
            ManifestFault::PackageName(name) => Self::InvalidPackageName { path, name },
            ManifestFault::Target(error) => Self::Target(error),
            ManifestFault::Version(reason) => Self::InvalidVersion { path, reason },
            ManifestFault::Source(reason) => Self::InvalidSource { path, reason },
            ManifestFault::Files(reason) => Self::InvalidFiles { path, reason },
            ManifestFault::Registry {
                shared,
                dependency,
                version,
            } => Self::UnsupportedRegistryDependency {
                manifest_path: path,
                package: table(shared),
                dependency,
                version,
            },
            ManifestFault::Dependency {
                shared,
                dependency,
                reason,
            } => Self::InvalidDependencySpec {
                manifest_path: path,
                package: table(shared),
                dependency,
                reason,
            },
        }
    }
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
            let parsed = read_manifest(&candidate)?;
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
