//! Resolve a registry crate through Cargo without compiling or running it.
//! Ask for just the active platform. A dependency graph can contain more
//! than one version of a package, so follow the root's direct dependency ID.

use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;

use crate::shim_gen::dependency_fields;
use crate::{BindgenError, RustPackageConfig, ShimGenOptions, SupportedTarget};

pub(crate) struct ResolvedCrate {
    pub directory: PathBuf,
    pub version: String,
    pub features: Vec<String>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Graph,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    manifest_path: PathBuf,
    version: String,
}

#[derive(Deserialize)]
struct Graph {
    root: String,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<Dependency>,
    features: Vec<String>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    pkg: String,
}

impl Metadata {
    fn selected(self) -> Option<ResolvedCrate> {
        let graph = self.resolve;
        let root = graph.nodes.iter().find(|n| n.id == graph.root)?;
        let id = &root.deps.iter().find(|d| d.name == "finch_target")?.pkg;
        let package = self.packages.into_iter().find(|p| p.id == *id)?;
        let selected = graph.nodes.into_iter().find(|n| n.id == package.id)?;
        Some(ResolvedCrate {
            directory: package.manifest_path.parent()?.to_owned(),
            version: package.version,
            features: selected.features,
        })
    }
}

pub(crate) fn resolve(
    alias: &str,
    config: &RustPackageConfig,
    options: &ShimGenOptions,
    target: SupportedTarget,
) -> Result<ResolvedCrate, BindgenError> {
    let error = |message: String| BindgenError::ManifestValidation {
        package: Some(alias.to_owned()),
        message,
    };
    let dir = tempfile::Builder::new()
        .prefix("finch-inventory-")
        .tempdir()
        .map_err(|e| error(format!("cannot create temporary Cargo project: {e}")))?;
    let manifest = dir.path().join("Cargo.toml");
    let dependency = dependency_fields(alias, config, options)?;
    let contents = format!(
        r#"[package]
name = "finch_inventory"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[lib]
path = "lib.rs"

[dependencies]
finch_target = {{ {dependency} }}
"#
    );
    std::fs::write(&manifest, contents)
        .and_then(|()| std::fs::write(dir.path().join("lib.rs"), ""))
        .map_err(|e| BindgenError::Io {
            path: manifest.clone(),
            message: e.to_string(),
        })?;

    // An editor or repeated check of a cached import needs no network.
    // The fallback still respects Cargo's offline configuration.
    let metadata = |offline: bool| {
        let mut cargo = Command::new("cargo");
        cargo
            .args([
                "metadata",
                "--format-version",
                "1",
                "--filter-platform",
                target.canonical_triple(),
                "--manifest-path",
            ])
            .arg(&manifest);
        if offline {
            cargo.arg("--offline");
        }
        cargo
            .output()
            .map_err(|e| error(format!("cannot run cargo metadata: {e}")))
    };
    let mut result = metadata(true)?;
    if !result.status.success() {
        result = metadata(false)?;
    }
    if !result.status.success() {
        return Err(error(format!(
            "Cargo could not resolve the Rust dependency: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    let graph: Metadata = serde_json::from_slice(&result.stdout)
        .map_err(|e| error(format!("invalid cargo metadata: {e}")))?;
    graph
        .selected()
        .ok_or_else(|| error("Cargo did not report the selected library".into()))
}
