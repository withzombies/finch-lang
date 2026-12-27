//! What another package or a Rust binding tells the checker about itself: the
//! serialized summaries and the Rust call ABI
//! (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::hir::{ExitEffectSummary, ParamSummary, TypeFacts};
use crate::ids::{CallableKey, DefId};
use crate::ty::Ty;

/// Hint for an unselected public Rust item so `finch-sema` can diagnose it
/// before linking (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalUnselectedHint {
    pub finch_name: String,
    pub owner_type: Option<String>,
    pub rust_path: String,
    pub suggestion: String,
}

/// Summary of a type exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTypeSummary {
    pub name: String,
    pub is_class: bool,
    pub is_opaque: bool,
    pub generic_params: Vec<String>,
    pub facts: TypeFacts,
    /// Optional source `DefId` used inside `ExternalFuncSummary` signatures so
    /// `finch-sema::seed_external_module` remaps `Ty::Opaque` / nominal `DefId`s
    /// cleanly to the newly allocated module `DefId`.
    #[serde(default)]
    pub source_def_id: Option<DefId>,
}

/// Parameter of an external function or method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalParamSummary {
    pub external_label: Option<String>,
    pub internal_name: String,
    pub ty: Ty,
    #[serde(default)]
    pub is_sending: bool,
    #[serde(default)]
    pub has_default: bool,
}

/// Function or method exported by an external Finch `.meta` or Rust binding module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFuncSummary {
    pub name: String,
    pub owner_type: Option<String>,
    pub is_static: bool,
    pub params: Vec<ExternalParamSummary>,
    pub ret_ty: Ty,
    #[serde(default)]
    pub ret_sending: bool,
    #[serde(default)]
    pub c_symbol: Option<String>,
    #[serde(default)]
    pub is_blocking: bool,
    #[serde(default)]
    pub is_audited_exit_safe: bool,
    #[serde(default)]
    pub callback_summaries: Vec<ParamSummary>,
    /// Cross-module aliasing, retention and task-transfer effects. Absent
    /// for foreign declarations with no Finch body.
    #[serde(default)]
    pub ownership_summary: Option<crate::OwnershipSummary>,
    #[serde(default)]
    pub exit_summary: Option<ExitEffectSummary>,
}

impl ExternalFuncSummary {
    /// Returns the canonical ordered-label [`CallableKey`] for this function.
    pub fn callable_key(&self) -> CallableKey {
        CallableKey::new(
            self.name.clone(),
            self.params
                .iter()
                .map(|p| p.external_label.clone())
                .collect(),
        )
    }
}

/// Trait exported by an external module summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTraitSummary {
    pub name: String,
    pub assoc_types: Vec<String>,
    pub methods: Vec<ExternalFuncSummary>,
}

/// Linkage supplied by bindgen. Keep the original symbols because a Finch
/// import or type name need not match its Rust crate or item path.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RustModuleAbi {
    /// Package names whose own manifests declare this import. Empty for
    /// standalone summaries passed directly to the checker by a host.
    #[serde(default)]
    pub importers: std::collections::BTreeSet<String>,
    pub descriptors: BTreeMap<String, String>,
    pub functions: BTreeMap<String, RustFunctionAbi>,
    /// Full `.meta` summary when this external module came from a precompiled
    /// Finch `.meta` file (`is_rust_binding == false`).
    #[serde(default)]
    pub finch_meta: Option<Box<crate::meta::ModuleSummary>>,
}

/// One machine argument or return register in a generated Rust wrapper.
/// Finch targets only 64-bit platforms. Keep signedness for the calling
/// convention, even when the IR stores both values in the same width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RustSlot {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F64,
    Bool,
    Pointer,
}

/// Scheduling is a property of the selected Rust export, never of a
/// Finch function's source type. Tokio only supplies a driver context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RustExecution {
    #[default]
    Direct,
    Blocking,
    Async,
    Tokio,
}

impl RustExecution {
    pub const fn is_async(self) -> bool {
        matches!(self, Self::Async | Self::Tokio)
    }
}

impl core::fmt::Display for RustExecution {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Direct => "direct",
            Self::Blocking => "blocking",
            Self::Async => "async",
            Self::Tokio => "tokio",
        })
    }
}

/// Additional information that cannot be inferred from Finch value types.
/// Argument positions include the receiver for instance methods.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RustFunctionAbi {
    /// How to execute the wrapper while the caller owns the input borrows.
    #[serde(default)]
    pub execution: RustExecution,
    pub params: Vec<RustSlot>,
    pub result: Option<RustSlot>,
    pub free_buffer: Option<String>,
    pub consumed: Vec<usize>,
    pub exclusive: Vec<usize>,
}

/// Summary of an externally compiled Finch module or Rust FFI crate importable
/// via `import <module_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalModuleSummary {
    pub package_name: String,
    pub module_name: String,
    pub is_rust_binding: bool,
    #[serde(default)]
    pub rust_abi: Option<Box<RustModuleAbi>>,
    pub types: Vec<ExternalTypeSummary>,
    pub traits: Vec<ExternalTraitSummary>,
    pub functions: Vec<ExternalFuncSummary>,
    pub unselected_hints: Vec<ExternalUnselectedHint>,
}

impl ExternalModuleSummary {
    /// Record a direct Rust import independently of the transitive link.
    pub fn declare_rust_import(&mut self, package: &str) {
        if self.is_rust_binding
            && let Some(abi) = &mut self.rust_abi
        {
            abi.importers.insert(package.to_owned());
        }
    }

    /// Returns the full Finch `.meta` summary if this external module came from
    /// [`ModuleSummary::to_external_module_summary`](crate::meta::ModuleSummary::to_external_module_summary).
    pub fn finch_meta(&self) -> Option<&crate::meta::ModuleSummary> {
        if self.is_rust_binding {
            return None;
        }
        self.rust_abi
            .as_deref()
            .and_then(|abi| abi.finch_meta.as_deref())
    }
}
