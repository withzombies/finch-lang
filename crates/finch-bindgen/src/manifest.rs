//! `finch.toml` package manifest parser and upfront target validation.
//!
//! Parses `[package]`, `[dependencies]`, and `[rust.<pkg_name>]` sections per
//! `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml` and validates [`SupportedTarget`] before loading or
//! generating any Rust wrapper (historical design archive: `book/plan.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::BindgenError;
use crate::files::{FileTable, validate_files};
use crate::sources::{SourceTable, validate_sources};

/// Top-level representation of a `finch.toml` package manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinchManifest {
    /// Optional Cargo-style `[workspace]` section (for hybrid root package + workspace manifests).
    #[serde(default)]
    pub workspace: Option<WorkspaceSection>,
    /// Required `[package]` metadata section.
    pub package: PackageSection,
    /// Optional Finch package dependencies (`[dependencies]`).
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencySpec>,
    /// Optional test-only Finch package dependencies (`[dev-dependencies]`).
    #[serde(rename = "dev-dependencies", default)]
    pub dev_dependencies: BTreeMap<String, DependencySpec>,
    /// Git repositories that `from` refers to (`[sources.<name>]`).
    #[serde(default)]
    pub sources: SourceTable,
    /// Folders that a program of this package carries (`[files]`).
    #[serde(default)]
    pub files: FileTable,
    /// Optional Rust crate imports (`[rust.<pkg_name>]`).
    #[serde(default)]
    pub rust: BTreeMap<String, RustPackageConfig>,
    /// What the newest release says about earlier ones (`[release]`).
    #[serde(default)]
    pub release: Option<ReleaseSection>,
}

/// `[release]` in the `finch.toml` at the root of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSection {
    /// Releases that `finch add` and `finch update` should not choose again.
    #[serde(default)]
    pub withdrawn: Vec<String>,
}

impl ReleaseSection {
    /// Checks that every entry is a version.
    pub fn validate(&self) -> Result<(), String> {
        for version in &self.withdrawn {
            crate::version::Version::parse(version)
                .map_err(|reason| format!("`withdrawn` in `[release]`: {reason}"))?;
        }
        Ok(())
    }
}

/// `[workspace]` section of a `finch.toml` workspace root manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSection {
    /// Relative paths to member package directories.
    #[serde(default)]
    pub members: Vec<String>,
    /// Shared workspace dependencies inherited via `{ workspace = true }`.
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencySpec>,
    /// The version of every package in the workspace.
    #[serde(default)]
    pub version: Option<String>,
}

/// `[package]` section of `finch.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSection {
    /// Finch package name.
    pub name: String,
    /// The version, such as `0.3.1`. A member of a workspace may leave it
    /// out. It then has the version of the workspace, and this is empty.
    #[serde(default)]
    pub version: String,
    /// Optional explicit target triple override (validated against [`SupportedTarget`]).
    #[serde(default)]
    pub target: Option<String>,
}

/// Finch dependency entry under `[dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencySpec {
    /// Shorthand version requirement (e.g. `json = "0.1"`).
    Version(String),
    /// Detailed dependency table (`version`, `path`, `features`).
    Detailed(DetailedDependency),
}

/// Detailed table form of a Finch dependency in `[dependencies]` or `[dev-dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailedDependency {
    /// Optional version requirement.
    #[serde(default)]
    pub version: Option<String>,
    /// Optional local path to the dependency directory.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Name of an entry in `[sources]` whose repository has the package.
    #[serde(default)]
    pub from: Option<String>,
    /// Whether to inherit this dependency from the enclosing `[workspace.dependencies]`.
    #[serde(default)]
    pub workspace: Option<bool>,
    /// Optional feature flags enabled on the dependency.
    #[serde(default)]
    pub features: Vec<String>,
}

/// Export policy declared in `[rust.<pkg_name>].exports`
/// (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportPolicy {
    /// Whole-crate export (`exports = "*"`): binds every public item or fails
    /// naming every unsupported public item.
    All,
    /// Selected exports (`exports = ["Regex::new", "Regex::is_match"]`): binds
    /// only the listed public paths and types needed for their signatures.
    Selected(Vec<String>),
}

impl Serialize for ExportPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("*"),
            Self::Selected(items) => items.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ExportPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawExports {
            Wildcard(String),
            List(Vec<String>),
        }

        match RawExports::deserialize(deserializer)? {
            RawExports::Wildcard(s) if s == "*" => Ok(Self::All),
            RawExports::Wildcard(other) => Err(serde::de::Error::custom(format!(
                "invalid `exports` string `{other}`: expected `\"*\"` or an array of Rust paths"
            ))),
            RawExports::List(items) => Ok(Self::Selected(items)),
        }
    }
}

/// Optional runtime context for selected `async fn` imports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AsyncRuntime {
    #[default]
    Finch,
    Tokio,
}

/// Configuration for a single `[rust.<pkg_name>]` entry in `finch.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustPackageConfig {
    /// Rust crate name (defaults to the Finch package key when omitted with `path`).
    #[serde(rename = "crate", default)]
    pub crate_name: Option<String>,
    /// Cargo version requirement (e.g. `"1"` or `"1.10"`).
    #[serde(default)]
    pub version: Option<String>,
    /// Local path to the Rust crate directory.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Cargo feature flags to enable on the Rust crate.
    #[serde(default)]
    pub features: Vec<String>,
    /// Whether Cargo default features are enabled (defaults to `true`).
    #[serde(rename = "default-features", alias = "default_features", default)]
    pub default_features: Option<bool>,
    /// Export policy (`"*"` or `["Type::method", "func_name"]`).
    pub exports: ExportPolicy,
    /// Optional companion Rust adapter crate path for signatures needing conversion.
    #[serde(default)]
    pub adapter: Option<PathBuf>,
    /// Explicit Rust-path-to-Finch-name renames (e.g. `{ "Regex::new" = "compile" }`).
    #[serde(default)]
    pub renames: BTreeMap<String, String>,
    /// Rust item paths declared as blocking (dispatched on the bounded blocking pool).
    #[serde(default)]
    pub blocking: BTreeSet<String>,
    /// Only async functions in this import use the chosen context.
    #[serde(default)]
    pub runtime: AsyncRuntime,
    /// Opaque Rust types explicitly declared Finch `Send` (generates Rust `Send + Sync`
    /// compile-time assertions; defaults to task-local `is_send = false`).
    #[serde(default)]
    pub send_types: BTreeSet<String>,
    /// Optional external Finch argument label overrides per Rust item path
    /// (use `"_"` for unlabeled positions; defaults to all unlabeled `_`).
    #[serde(default)]
    pub labels: BTreeMap<String, Vec<String>>,
}

impl RustPackageConfig {
    /// Returns the effective Rust crate name, falling back to `finch_pkg_name`
    /// if `crate` was omitted.
    pub fn effective_crate_name<'a>(&'a self, finch_pkg_name: &'a str) -> &'a str {
        self.crate_name.as_deref().unwrap_or(finch_pkg_name)
    }

    /// Returns whether default Cargo features are enabled (defaults to `true`).
    pub fn default_features_enabled(&self) -> bool {
        self.default_features.unwrap_or(true)
    }
}

/// Validates a target triple upfront (or detects the current host target when
/// `target_triple` is `None`), rejecting unsupported OS/arch pairs before
/// selecting an ISA or loading any Rust wrapper (historical design archive: `book/plan.md`).
pub fn validate_target(target_triple: Option<&str>) -> Result<SupportedTarget, BindgenError> {
    match target_triple {
        Some(triple) => SupportedTarget::parse_triple(triple).map_err(BindgenError::from),
        None => SupportedTarget::host().map_err(BindgenError::from),
    }
}

impl FinchManifest {
    /// Parses and validates a `finch.toml` string against an explicit target
    /// triple (or the host target when `explicit_target` is `None`).
    ///
    /// Target validation runs upfront before any Rust crate inspection or shim
    /// generation.
    pub fn parse_str(
        toml_src: &str,
        explicit_target: Option<&str>,
    ) -> Result<(Self, SupportedTarget), BindgenError> {
        // If caller provided an explicit target triple, reject unsupported targets immediately.
        let prevalidated_target = match explicit_target {
            Some(triple) => Some(validate_target(Some(triple))?),
            None => None,
        };

        let manifest: Self =
            toml::from_str(toml_src).map_err(|err| BindgenError::ManifestParse {
                message: err.to_string(),
            })?;

        let target = match prevalidated_target {
            Some(t) => t,
            None => validate_target(manifest.package.target.as_deref())?,
        };

        manifest.validate()?;
        Ok((manifest, target))
    }

    /// Reads, parses, and validates a `finch.toml` file from disk.
    pub fn from_path(
        path: &Path,
        explicit_target: Option<&str>,
    ) -> Result<(Self, SupportedTarget), BindgenError> {
        // Validate explicit target upfront before touching the filesystem for Rust crates.
        if let Some(triple) = explicit_target {
            let _ = validate_target(Some(triple))?;
        }
        let content = fs::read_to_string(path).map_err(|err| BindgenError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        Self::parse_str(&content, explicit_target)
    }

    /// Validates semantic invariants across `[package]` and `[rust.*]` sections.
    pub fn validate(&self) -> Result<(), BindgenError> {
        if self.package.name.trim().is_empty() {
            return Err(BindgenError::ManifestValidation {
                package: None,
                message: "`[package].name` must not be empty".to_string(),
            });
        }
        if !is_valid_package_name(&self.package.name) {
            return Err(BindgenError::ManifestValidation {
                package: None,
                message: format!(
                    "`[package].name` (`{}`) must be a valid identifier (ASCII letters, digits, `_`, or `-`)",
                    self.package.name
                ),
            });
        }
        let versions = [
            Some(&self.package.version),
            self.workspace.as_ref().and_then(|w| w.version.as_ref()),
        ];
        for version in versions.into_iter().flatten().filter(|v| !v.is_empty()) {
            crate::version::Version::parse(version).map_err(|message| {
                BindgenError::ManifestValidation {
                    package: None,
                    message,
                }
            })?;
        }
        if let Some(target) = &self.package.target {
            let _ = SupportedTarget::parse_triple(target)?;
        }

        for (pkg_name, cfg) in &self.rust {
            validate_rust_package_config(pkg_name, cfg)?;
        }

        validate_sources(&self.sources)
            .and_then(|()| validate_files(&self.files))
            .map_err(|message| BindgenError::ManifestValidation {
                package: None,
                message,
            })?;

        let shared = self.workspace.iter().flat_map(|ws| &ws.dependencies);
        for (name, spec) in self
            .dependencies
            .iter()
            .chain(&self.dev_dependencies)
            .chain(shared)
        {
            // An entry without a folder gets its own message later.
            if let DependencySpec::Detailed(dep) = spec
                && (dep.path.is_some() || dep.from.is_some() || dep.workspace == Some(true))
            {
                refuse_unused_dependency_keys(dep.version.as_deref(), &dep.features).map_err(
                    |reason| BindgenError::ManifestValidation {
                        package: None,
                        message: format!("invalid dependency `{name}`: {reason}"),
                    },
                )?;
            }
        }

        Ok(())
    }
}

/// Refuses `version` and `features` in a dependency on a Finch package. Packages
/// come as they are and have no features, so these keys would do nothing.
pub fn refuse_unused_dependency_keys(
    version: Option<&str>,
    features: &[String],
) -> Result<(), String> {
    if let Some(version) = version {
        return Err(format!(
            "`version = \"{version}\"` has no effect, because Finch uses the package as it is. Remove the key"
        ));
    }
    if !features.is_empty() {
        return Err("Finch packages have no features. Remove the key `features`".to_owned());
    }
    Ok(())
}

/// Returns `true` if `path` is a valid TOML `finch.toml` containing `[workspace]`
/// without a `[package]` section (a virtual workspace root manifest).
pub fn is_workspace_only_manifest(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = toml::from_str::<toml::Value>(&content) else {
        return false;
    };
    val.get("workspace").is_some() && val.get("package").is_none()
}

/// Reads and parses the `[workspace]` section from a `finch.toml` manifest
/// (supporting both virtual `[workspace]`-only and hybrid `[workspace]` + `[package]` manifests).
pub fn read_workspace_section_from_path(path: &Path) -> Option<WorkspaceSection> {
    #[derive(Deserialize)]
    struct RawWorkspaceOnly {
        #[serde(default)]
        workspace: Option<WorkspaceSection>,
    }

    let content = fs::read_to_string(path).ok()?;
    let raw: RawWorkspaceOnly = toml::from_str(&content).ok()?;
    raw.workspace
}

/// Validates a single `[rust.<pkg_name>]` declaration.
pub fn validate_rust_package_config(
    pkg_name: &str,
    cfg: &RustPackageConfig,
) -> Result<(), BindgenError> {
    let invalid = |message: String| {
        Err(BindgenError::ManifestValidation {
            package: Some(pkg_name.to_string()),
            message,
        })
    };
    if !is_valid_finch_ident(pkg_name) {
        return invalid(format!(
            "Finch package name `{pkg_name}` must be a valid Finch identifier (start with ASCII letter or `_`, followed by ASCII alphanumerics or `_`)"
        ));
    }

    if let Some(crate_name) = &cfg.crate_name
        && (crate_name.trim().is_empty() || !is_valid_package_name(crate_name))
    {
        return invalid(format!("invalid Rust crate name `{crate_name}`"));
    }

    let has_path = cfg.path.is_some();
    let has_version = cfg.version.as_deref().is_some_and(|v| !v.trim().is_empty());
    let has_crate = cfg.crate_name.is_some();

    if !has_path && !has_version {
        return invalid("must specify either `path` or `version` (with `crate`)".to_string());
    }
    if has_version && !has_crate && !has_path {
        return invalid("registry dependency with `version` must also specify `crate`".to_string());
    }

    if let ExportPolicy::Selected(items) = &cfg.exports {
        if items.is_empty() {
            return invalid("`exports` list cannot be empty; list at least one public Rust path or use `exports = \"*\"`".to_string());
        }
        let mut seen = BTreeSet::new();
        for item in items {
            let trimmed = item.trim();
            if trimmed.is_empty() || trimmed != item || !is_valid_rust_path(trimmed) {
                return invalid(format!("invalid Rust export path `{item}` in `exports`"));
            }
            if !seen.insert(trimmed) {
                return invalid(format!("duplicate export path `{item}` in `exports`"));
            }
        }
    }

    for (rust_path, finch_name) in &cfg.renames {
        if !is_valid_rust_path(rust_path) {
            return invalid(format!("invalid Rust path `{rust_path}` in `renames`"));
        }
        if !is_valid_finch_ident(finch_name) {
            return Err(BindgenError::InvalidRename {
                package: pkg_name.to_string(),
                rust_path: rust_path.clone(),
                target_name: finch_name.clone(),
                reason: "target name must be a valid Finch identifier".to_string(),
            });
        }
    }

    for blocking_path in &cfg.blocking {
        if !is_valid_rust_path(blocking_path) {
            return invalid(format!("invalid Rust path `{blocking_path}` in `blocking`"));
        }
    }

    for send_ty in &cfg.send_types {
        if !is_valid_rust_path(send_ty) {
            return invalid(format!(
                "invalid Rust type path `{send_ty}` in `send_types`"
            ));
        }
    }

    for (rust_path, labels) in &cfg.labels {
        if !is_valid_rust_path(rust_path) {
            return invalid(format!("invalid Rust path `{rust_path}` in `labels`"));
        }
        for label in labels {
            if label != "_" && !is_valid_finch_ident(label) {
                return invalid(format!(
                    "invalid external label `{label}` for `{rust_path}` in `labels`"
                ));
            }
        }
    }

    Ok(())
}

/// Checks whether `name` starts like an ASCII identifier and continues with
/// letters, digits, `_` or a character that `also` accepts.
fn is_ascii_ident(name: &str, also: impl Fn(char) -> bool) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || also(c))
}

/// Checks whether `name` is a valid package/crate name (allows `-` as in Cargo).
pub fn is_valid_package_name(name: &str) -> bool {
    is_ascii_ident(name, |c| c == '-')
}

/// Checks whether `name` is a valid Finch identifier.
pub(crate) fn is_valid_finch_ident(name: &str) -> bool {
    name != "_" && is_ascii_ident(name, |_| false)
}

/// Checks whether `path` is a non-empty `::`-separated Rust path of valid identifiers.
pub(crate) fn is_valid_rust_path(path: &str) -> bool {
    path.split("::")
        .all(|segment| is_ascii_ident(segment, |_| false))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MANIFEST: &str = r#"
[package]
name = "demo_app"
version = "0.1.0"

[dependencies]
http = "0.2"
utils = { path = "../utils" }

[rust.regex]
crate = "regex"
version = "1"
features = ["unicode"]
exports = ["Regex::new", "Regex::is_match"]
renames = { "Regex::new" = "compile" }
send_types = ["Regex"]

[rust.stats]
path = "../stats"
exports = "*"
adapter = "../stats-adapter"
blocking = ["slow_query"]
"#;

    #[test]
    fn parses_valid_manifest_with_selected_and_whole_crate_exports() {
        let (manifest, target) =
            FinchManifest::parse_str(SAMPLE_MANIFEST, Some("aarch64-apple-darwin"))
                .expect("manifest should parse cleanly");

        assert_eq!(target, SupportedTarget::MacOsArm64);
        assert_eq!(manifest.package.name, "demo_app");
        assert_eq!(manifest.package.version, "0.1.0");
        assert_eq!(manifest.dependencies.len(), 2);
        assert_eq!(manifest.rust.len(), 2);

        let regex_cfg = &manifest.rust["regex"];
        assert_eq!(regex_cfg.effective_crate_name("regex"), "regex");
        assert_eq!(regex_cfg.version.as_deref(), Some("1"));
        assert_eq!(regex_cfg.features, vec!["unicode"]);
        assert_eq!(
            regex_cfg.exports,
            ExportPolicy::Selected(vec![
                "Regex::new".to_string(),
                "Regex::is_match".to_string()
            ])
        );
        assert_eq!(
            regex_cfg.renames.get("Regex::new").map(String::as_str),
            Some("compile")
        );
        assert!(regex_cfg.send_types.contains("Regex"));
        assert!(regex_cfg.blocking.is_empty());

        let stats_cfg = &manifest.rust["stats"];
        assert_eq!(stats_cfg.effective_crate_name("stats"), "stats");
        assert_eq!(stats_cfg.path, Some(PathBuf::from("../stats")));
        assert_eq!(stats_cfg.adapter, Some(PathBuf::from("../stats-adapter")));
        assert_eq!(stats_cfg.exports, ExportPolicy::All);
        assert!(stats_cfg.blocking.contains("slow_query"));
        assert!(stats_cfg.send_types.is_empty());
    }

    #[test]
    fn rejects_unsupported_target_upfront() {
        let err = FinchManifest::parse_str(SAMPLE_MANIFEST, Some("x86_64-pc-windows-msvc"))
            .expect_err("Windows target must be rejected upfront");
        assert!(matches!(err, BindgenError::UnsupportedTarget(_)));

        let intel_mac = FinchManifest::parse_str(SAMPLE_MANIFEST, Some("x86_64-apple-darwin"))
            .expect_err("macOS x64 must be rejected upfront");
        assert!(matches!(intel_mac, BindgenError::UnsupportedTarget(_)));
    }

    #[test]
    fn validates_package_level_target_field() {
        let bad_target_toml = r#"
[package]
name = "app"
version = "0.1.0"
target = "wasm32-unknown-unknown"
"#;
        let err = FinchManifest::parse_str(bad_target_toml, None)
            .expect_err("unsupported manifest target must fail");
        assert!(matches!(err, BindgenError::UnsupportedTarget(_)));

        let good_linux_toml = r#"
[package]
name = "app"
version = "0.1.0"
target = "aarch64-unknown-linux-gnu"
"#;
        let (_, target) = FinchManifest::parse_str(good_linux_toml, None)
            .expect("supported Linux arm64 target should succeed");
        assert_eq!(target, SupportedTarget::LinuxArm64);
    }

    #[test]
    fn rejects_invalid_exports_and_missing_sources() {
        let bad_exports = r#"
[package]
name = "app"
version = "0.1.0"

[rust.foo]
path = "../foo"
exports = "all"
"#;
        assert!(matches!(
            FinchManifest::parse_str(bad_exports, Some("aarch64-apple-darwin")),
            Err(BindgenError::ManifestParse { .. })
        ));

        let empty_exports = r#"
[package]
name = "app"
version = "0.1.0"

[rust.foo]
path = "../foo"
exports = []
"#;
        assert!(matches!(
            FinchManifest::parse_str(empty_exports, Some("aarch64-apple-darwin")),
            Err(BindgenError::ManifestValidation { .. })
        ));

        let duplicate_exports = r#"
[package]
name = "app"
version = "0.1.0"

[rust.foo]
path = "../foo"
exports = ["add", "add"]
"#;
        assert!(matches!(
            FinchManifest::parse_str(duplicate_exports, Some("aarch64-apple-darwin")),
            Err(BindgenError::ManifestValidation { .. })
        ));

        let missing_source = r#"
[package]
name = "app"
version = "0.1.0"

[rust.foo]
exports = "*"
"#;
        assert!(matches!(
            FinchManifest::parse_str(missing_source, Some("aarch64-apple-darwin")),
            Err(BindgenError::ManifestValidation { .. })
        ));
    }

    #[test]
    fn parses_workspace_dev_dependencies_and_workspace_true_inheritance() {
        let member_toml = r#"
[package]
name = "pulse_hub"
version = "0.1.0"

[dependencies]
finch_metrics = { workspace = true }
local_lib = { path = "../local_lib" }

[dev-dependencies]
test_helpers = { path = "../test_helpers" }

[rust.stats]
path = "../rust_stats"
exports = ["weighted_sum"]
"#;
        let (m, _) = FinchManifest::parse_str(member_toml, Some("aarch64-apple-darwin")).unwrap();
        assert_eq!(m.package.name, "pulse_hub");
        assert!(matches!(
            m.dependencies.get("finch_metrics"),
            Some(DependencySpec::Detailed(d)) if d.workspace == Some(true)
        ));
        assert!(m.dev_dependencies.contains_key("test_helpers"));
        assert!(m.rust.contains_key("stats"));

        let hybrid_toml = r#"
[workspace]
members = ["apps/pulse_hub"]

[workspace.dependencies]
finch_metrics = { path = "crates/finch_metrics" }

[package]
name = "root_pkg"
version = "0.1.0"
"#;
        let (hybrid, _) =
            FinchManifest::parse_str(hybrid_toml, Some("aarch64-apple-darwin")).unwrap();
        let ws = hybrid.workspace.expect("workspace section present");
        assert_eq!(ws.members, vec!["apps/pulse_hub".to_string()]);
        assert!(ws.dependencies.contains_key("finch_metrics"));
    }
}
