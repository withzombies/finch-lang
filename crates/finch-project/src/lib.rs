//! The project model that the compiler, the build tool, the editor and the
//! binding generator share: the schema of `finch.toml` with its `[rust.*]`
//! sections, `[sources]` and `finch.lock`, the folders of `[files]` and the
//! versions of packages.
//!
//! ```
//! use finch_project::FinchManifest;
//!
//! let text = "[package]\nname = \"wren\"\nversion = \"0.1.0\"\n";
//! let (manifest, _target) = FinchManifest::parse_str(text, Some("aarch64-apple-darwin"))?;
//! assert_eq!(manifest.package.name, "wren");
//! # Ok::<(), finch_project::Error>(())
//! ```

pub mod error;
pub mod files;
pub mod manifest;
pub mod sources;
pub mod version;

pub use error::Error;
pub use manifest::{
    AsyncRuntime, CACHE_DIR_NAME, DependencySpec, DetailedDependency, ExportPolicy, FinchManifest,
    MANIFEST_FILE_NAME, Manifest, ManifestFault, PackageSection, RustPackageConfig,
    WorkspaceSection, is_valid_finch_ident, is_valid_package_name, is_workspace_only_manifest,
    read_workspace_section_from_path, validate_rust_package_config, validate_target,
};
