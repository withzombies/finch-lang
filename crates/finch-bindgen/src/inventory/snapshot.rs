//! Serializable API snapshots and upgrade diffs for resolved Rust exports.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::BindgenError;

use super::resolve::ResolvedExports;

/// Serializable API surface snapshot for tracking crate upgrades (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiSnapshot {
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version.
    #[serde(default)]
    pub crate_version: Option<String>,
    /// Exported public type paths in sorted order.
    #[serde(default)]
    pub types: Vec<String>,
    /// Exported public functions mapped from canonical Rust path to signature string.
    #[serde(default)]
    pub functions: BTreeMap<String, String>,
}

/// Difference between two [`ApiSnapshot`]s across crate upgrades.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApiDiff {
    /// Types newly added in the newer snapshot.
    pub added_types: Vec<String>,
    /// Types removed from the older snapshot.
    pub removed_types: Vec<String>,
    /// Functions newly added in the newer snapshot `(path, signature)`.
    pub added_functions: Vec<(String, String)>,
    /// Functions removed from the older snapshot `(path, old_signature)`.
    pub removed_functions: Vec<(String, String)>,
    /// Functions whose signature changed `(path, old_signature, new_signature)`.
    pub changed_functions: Vec<(String, String, String)>,
}

impl ApiDiff {
    /// Returns `true` when there are no additions, removals, or signature changes.
    pub fn is_empty(&self) -> bool {
        self.added_types.is_empty()
            && self.removed_types.is_empty()
            && self.added_functions.is_empty()
            && self.removed_functions.is_empty()
            && self.changed_functions.is_empty()
    }
}

impl ApiSnapshot {
    /// Builds a snapshot from resolved exports.
    pub fn from_resolved(resolved: &ResolvedExports) -> Self {
        let mut types: Vec<String> = resolved
            .exported_types
            .iter()
            .map(|t| t.rust_path.clone())
            .collect();
        types.sort();
        types.dedup();

        let mut functions = BTreeMap::new();
        for f in &resolved.exported_functions {
            functions.insert(f.rust_path.clone(), f.canonical_signature());
        }

        Self {
            crate_name: resolved.crate_name.clone(),
            crate_version: resolved.crate_version.clone(),
            types,
            functions,
        }
    }

    /// Serializes this snapshot to deterministic TOML text.
    pub fn to_toml_string(&self) -> Result<String, BindgenError> {
        toml::to_string_pretty(self).map_err(|err| BindgenError::Serialization {
            message: err.to_string(),
        })
    }

    /// Parses an [`ApiSnapshot`] from TOML text.
    pub fn from_toml_str(src: &str) -> Result<Self, BindgenError> {
        toml::from_str(src).map_err(|err| BindgenError::Serialization {
            message: err.to_string(),
        })
    }

    /// Computes additions, removals, and signature changes from `self` (old) to `newer`.
    pub fn diff(&self, newer: &Self) -> ApiDiff {
        let old_types: BTreeSet<&String> = self.types.iter().collect();
        let new_types: BTreeSet<&String> = newer.types.iter().collect();

        let added_types = new_types
            .difference(&old_types)
            .map(|s| (*s).clone())
            .collect();
        let removed_types = old_types
            .difference(&new_types)
            .map(|s| (*s).clone())
            .collect();

        let mut added_functions = Vec::new();
        let mut removed_functions = Vec::new();
        let mut changed_functions = Vec::new();

        for (path, new_sig) in &newer.functions {
            match self.functions.get(path) {
                None => added_functions.push((path.clone(), new_sig.clone())),
                Some(old_sig) if old_sig != new_sig => {
                    changed_functions.push((path.clone(), old_sig.clone(), new_sig.clone()));
                }
                Some(_) => {}
            }
        }
        for (path, old_sig) in &self.functions {
            if !newer.functions.contains_key(path) {
                removed_functions.push((path.clone(), old_sig.clone()));
            }
        }

        ApiDiff {
            added_types,
            removed_types,
            added_functions,
            removed_functions,
            changed_functions,
        }
    }
}
