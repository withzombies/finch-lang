//! Fingerprinted Finch binding package summaries and canonical C-ABI symbol /
//! ownership contracts (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::BTreeMap;

use finch_abi::fnv::{FNV1A64_BASIS, fnv1a64};
use finch_abi::{ABI_VERSION, SupportedTarget};

use crate::error::BindgenError;
use crate::inventory::{FinchType, ReceiverKind, ResolvedExports, RustType};
use crate::naming::{MappedFunction, MappedPackage};
use finch_project::ExportPolicy;

pub use finch_sema::module_loader::RustExecution as ExecutionMode;

/// Ownership contract for a method receiver (`self`, `&self`, `&mut self`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiverOwnership {
    /// Shared borrow (`&self`); Finch retains handle across call.
    BorrowedShared,
    /// Exclusive mutable borrow (`&mut self`); Finch prohibits aliasing during call.
    BorrowedMut,
    /// Consuming receiver (`self`); ownership transfers into Rust.
    Consumed,
}

/// Ownership contract for a single foreign parameter crossing into Rust.
/// `Option<T>` has the contract of `T`: the parameter's
/// [`FinchType::Optional`] says that a presence flag precedes the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamOwnership {
    /// Fixed-width scalar passed by value.
    CopyScalar,
    /// Read-only `(ptr, len)` span borrowed for the duration of the call.
    BorrowedSpan,
    /// Read-only `(ptr, len)` span copied into an owned Rust `String`/`Vec<u8>`.
    OwnedCopy,
    /// Borrowed shared opaque handle pointer (`&T`).
    BorrowedHandle,
    /// Borrowed mutable opaque handle pointer (`&mut T`).
    BorrowedHandleMut,
    /// Consumed opaque handle pointer (`T`, transferred into Rust via `Box::from_raw`).
    ConsumedHandle,
}

/// Summary of an exported opaque Rust type in a Finch package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedTypeSummary {
    /// Public Finch type name (e.g. `Regex`, `Error`).
    pub finch_name: String,
    /// Canonical Rust path in the bound crate (e.g. `Regex`).
    pub rust_path: String,
    /// C-ABI final-release destructor shim (`__finch_rust_<pkg>_<Type>_drop`).
    pub drop_symbol: String,
    /// Static `finch_abi::TypeDesc` symbol (`__FINCH_TYPEDESC_<PKG>_<TYPE>`).
    pub type_desc_symbol: String,
    /// Const builder function name in the shim crate.
    pub type_desc_builder_fn: String,
    /// Stable 64-bit type ID stored in `finch_abi::TypeDesc::type_id`.
    pub type_id: u64,
    /// Whether this opaque handle conforms to Finch `Send` (defaults to `false`;
    /// only `true` when declared in `send_types` and statically asserted `Send + Sync`).
    pub is_send: bool,
}

/// Summary of a single parameter on an exported Finch function or method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedParamSummary {
    /// External argument label (`None` means `_` unlabeled).
    pub external_label: Option<String>,
    /// Internal parameter name in Finch signatures.
    pub internal_name: String,
    /// Finch surface type.
    pub finch_type: FinchType,
    /// Ownership contract across the C ABI.
    pub ownership: ParamOwnership,
}

/// Summary of an exported Finch function or inherent method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedFunctionSummary {
    /// Finch base name (e.g. `compile`, `isMatch`, `firstWord`).
    pub finch_name: String,
    /// Owning Finch opaque type name if this is a method or static method.
    pub owner_type: Option<String>,
    /// `true` for associated (`static`) methods on `owner_type` (no `self` receiver).
    pub is_static: bool,
    /// Receiver ownership contract for instance methods (`None` for free/static fns).
    pub receiver_ownership: Option<ReceiverOwnership>,
    /// Original Rust item path (e.g. `Regex::new`).
    pub rust_path: String,
    /// C-ABI shim symbol (`__finch_rust_<pkg>_<item>`).
    pub c_symbol: String,
    /// Ordered non-receiver parameters with external labels and ownership.
    pub params: Vec<ExportedParamSummary>,
    /// Finch return type.
    pub return_type: FinchType,
    /// Native stack, joined pool, or green task polling a future.
    pub execution_mode: ExecutionMode,
    /// The slots of the wrapper's C signature, taken from the parameter list
    /// that the wrapper is written from. The package's free shim is added
    /// when the module is handed to the compiler.
    pub call: finch_sema::module_loader::RustFunctionAbi,
}

/// Hint for a public Rust item that was NOT included in `[rust.<pkg>].exports`,
/// enabling `finch-sema` to emit actionable suggestions before linking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnselectedItemHint {
    /// Expected Finch function/method name.
    pub finch_name: String,
    /// Expected Finch owner type name, if this is a method on an opaque type.
    pub owner_type: Option<String>,
    /// Canonical Rust path to add to `exports`.
    pub rust_path: String,
    /// Ready-to-display suggestion string, e.g.
    /// `"add 'Type::other' to [rust.<pkg>].exports in finch.toml"`.
    pub suggestion: String,
}

/// Versioned, fingerprinted summary for an imported `[rust.<pkg>]` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingPackageSummary {
    /// Finch compiler/runtime ABI version (`finch_abi::ABI_VERSION`).
    pub abi_version: u32,
    /// Finch package name (`import <package_name>`).
    pub package_name: String,
    /// Underlying Rust crate name.
    pub crate_name: String,
    /// Optional Rust crate version.
    pub crate_version: Option<String>,
    /// Target triple (`SupportedTarget::canonical_triple()`).
    pub target: String,
    /// Export policy used to generate this summary (`"*"` or selected list).
    pub export_policy: ExportPolicy,
    /// Deterministic 64-bit fingerprint over ABI version, target, types,
    /// functions, labels, C symbols, ownership, execution modes, and `is_send`.
    pub fingerprint: u64,
    /// C symbol exporting `ABI_VERSION` in the generated staticlib.
    pub abi_version_symbol: String,
    /// C symbol exporting `fingerprint` in the generated staticlib.
    pub fingerprint_symbol: String,
    /// Optional C free shim symbol for owned `String`/`Vec<u8>` return buffers.
    pub free_buf_symbol: Option<String>,
    /// Exported opaque Rust types.
    pub types: Vec<ExportedTypeSummary>,
    /// Exported functions and methods.
    pub functions: Vec<ExportedFunctionSummary>,
    /// Unselected public items in the Rust crate, retained as lookup hints for
    /// `finch-sema` (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
    pub unselected_hints: Vec<UnselectedItemHint>,
}

impl BindingPackageSummary {
    /// Builds a complete, fingerprinted [`BindingPackageSummary`] from resolved
    /// exports and name-mapped items.
    pub fn build(
        resolved: &ResolvedExports,
        mapped: &MappedPackage,
        target: SupportedTarget,
    ) -> Result<Self, BindgenError> {
        let pkg = &resolved.package_name;
        let free_sym = free_buf_symbol_name(pkg);
        let mut uses_owned_buf = false;

        // Build exported type summaries and index `is_send` by Rust type path.
        let mut send_by_rust_type: BTreeMap<String, bool> = BTreeMap::new();
        let mut types = Vec::with_capacity(mapped.types.len());

        for ty in &mapped.types {
            let drop_symbol = drop_shim_symbol_name(pkg, &ty.rust.rust_path);
            let type_desc_symbol = type_desc_static_symbol_name(pkg, &ty.rust.rust_path);
            let type_desc_builder_fn = type_desc_builder_fn_name(pkg, &ty.rust.rust_path);
            let type_id = compute_type_id(pkg, &ty.rust.rust_path, &ty.finch_name);

            send_by_rust_type.insert(ty.rust.rust_path.clone(), ty.is_send);

            types.push(ExportedTypeSummary {
                finch_name: ty.finch_name.clone(),
                rust_path: ty.rust.rust_path.clone(),
                drop_symbol,
                type_desc_symbol,
                type_desc_builder_fn,
                type_id,
                is_send: ty.is_send,
            });
        }

        // Build exported function summaries.
        let mut functions = Vec::with_capacity(mapped.functions.len());
        for func in &mapped.functions {
            let c_symbol = fn_shim_symbol_name(pkg, &func.rust.rust_path);
            let is_static =
                func.owner_finch_type.is_some() && func.rust.receiver == ReceiverKind::None;
            let receiver_ownership = match func.rust.receiver {
                ReceiverKind::None => None,
                ReceiverKind::SharedRef => Some(ReceiverOwnership::BorrowedShared),
                ReceiverKind::MutRef => Some(ReceiverOwnership::BorrowedMut),
                ReceiverKind::ByValue => Some(ReceiverOwnership::Consumed),
            };

            let mut params = Vec::with_capacity(func.rust.params.len());
            for (rust_p, mapped_p) in func.rust.params.iter().zip(func.params.iter()) {
                let finch_type =
                    rust_p
                        .ty
                        .to_finch_type(&mapped.type_renames)
                        .map_err(|message| BindgenError::InvalidContract {
                            package: pkg.clone(),
                            message,
                        })?;
                let ownership = classify_param_ownership(&rust_p.ty);
                params.push(ExportedParamSummary {
                    external_label: mapped_p.external_label.clone(),
                    internal_name: mapped_p.internal_name.clone(),
                    finch_type,
                    ownership,
                });
            }

            let return_type = func
                .rust
                .return_type
                .to_finch_type(&mapped.type_renames)
                .map_err(|message| BindgenError::InvalidContract {
                    package: pkg.clone(),
                    message,
                })?;
            uses_owned_buf |= returns_owned_buffer(&func.rust.return_type);

            let execution_mode = func.execution;

            // Both arguments and results cross threads for a pool call.
            if execution_mode == ExecutionMode::Blocking
                && let Some(ty) = task_local_type(func, &send_by_rust_type)
            {
                return Err(BindgenError::InvalidContract {
                    package: pkg.clone(),
                    message: format!(
                        "blocking function `{}` uses task-local Rust handle `{ty}` in an argument or result. Add `{ty}` to `[rust.{pkg}].send_types` if it implements `Send + Sync` or remove the function from `blocking`",
                        func.rust.rust_path
                    ),
                });
            }

            let call = crate::shim_gen::Wrapper::of(pkg, &func.rust)?.signature(
                execution_mode,
                receiver_ownership,
                &params,
            );
            functions.push(ExportedFunctionSummary {
                finch_name: func.finch_name.clone(),
                owner_type: func.owner_finch_type.clone(),
                is_static,
                receiver_ownership,
                rust_path: func.rust.rust_path.clone(),
                c_symbol,
                params,
                return_type,
                execution_mode,
                call,
            });
        }

        // Build unselected-item lookup hints for `finch-sema`.
        let unselected_hints = mapped
            .unselected
            .iter()
            .map(|u| UnselectedItemHint {
                finch_name: u.finch_name.clone(),
                owner_type: u.owner_finch_type.clone(),
                rust_path: u.rust_path.clone(),
                suggestion: format!(
                    "add '{}' to [rust.{pkg}].exports in finch.toml",
                    u.rust_path
                ),
            })
            .collect();

        let mut summary = Self {
            abi_version: ABI_VERSION,
            package_name: pkg.clone(),
            crate_name: resolved.crate_name.clone(),
            crate_version: resolved.crate_version.clone(),
            target: target.canonical_triple().to_string(),
            export_policy: resolved.policy.clone(),
            fingerprint: 0,
            abi_version_symbol: abi_version_symbol_name(pkg),
            fingerprint_symbol: fingerprint_symbol_name(pkg),
            free_buf_symbol: uses_owned_buf.then_some(free_sym),
            types,
            functions,
            unselected_hints,
        };
        summary.fingerprint = summary.recompute_fingerprint();
        Ok(summary)
    }

    /// Recomputes the deterministic 64-bit FNV-1a fingerprint of this summary.
    pub fn recompute_fingerprint(&self) -> u64 {
        let mut h = Fnv1a64::new();
        // Invalidate callers compiled before generated bindings dispatched
        // through the runtime's native stack and joined worker entry points.
        h.write_str("finch-rust-call-v2");
        h.write_u32(self.abi_version);
        h.write_str(&self.package_name);
        h.write_str(&self.crate_name);
        if let Some(v) = &self.crate_version {
            h.write_u8(1);
            h.write_str(v);
        } else {
            h.write_u8(0);
        }
        h.write_str(&self.target);
        match &self.export_policy {
            ExportPolicy::All => h.write_str("*"),
            ExportPolicy::Selected(items) => {
                h.write_str("selected");
                for item in items {
                    h.write_str(item);
                }
            }
        }
        if let Some(free) = &self.free_buf_symbol {
            h.write_u8(1);
            h.write_str(free);
        } else {
            h.write_u8(0);
        }
        for ty in &self.types {
            h.write_str(&ty.finch_name);
            h.write_str(&ty.rust_path);
            h.write_str(&ty.drop_symbol);
            h.write_str(&ty.type_desc_symbol);
            h.write_u64(ty.type_id);
            h.write_u8(u8::from(ty.is_send));
        }
        for func in &self.functions {
            h.write_str(&func.finch_name);
            if let Some(o) = &func.owner_type {
                h.write_u8(1);
                h.write_str(o);
            } else {
                h.write_u8(0);
            }
            h.write_u8(u8::from(func.is_static));
            h.write_u8(match func.receiver_ownership {
                None => 0,
                Some(ReceiverOwnership::BorrowedShared) => 1,
                Some(ReceiverOwnership::BorrowedMut) => 2,
                Some(ReceiverOwnership::Consumed) => 3,
            });
            h.write_str(&func.rust_path);
            h.write_str(&func.c_symbol);
            for p in &func.params {
                if let Some(lbl) = &p.external_label {
                    h.write_u8(1);
                    h.write_str(lbl);
                } else {
                    h.write_u8(0);
                }
                h.write_str(&p.finch_type.to_string());
                h.write_str(&format!("{:?}", p.ownership));
            }
            h.write_str(&func.return_type.to_string());
            h.write_u8(match func.execution_mode {
                ExecutionMode::Direct => 0,
                ExecutionMode::Blocking => 1,
                ExecutionMode::Async => 2,
                ExecutionMode::Tokio => 3,
            });
        }
        h.finish()
    }
}

// ============================================================================
// Canonical C-ABI Symbol Naming & Deterministic Hashing
// ============================================================================

/// Sanitizes a Rust path (`Regex::is_match` -> `Regex_is_match`) for C symbol names.
pub(crate) fn sanitize_symbol_segment(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut prev_sep = false;
    for ch in path.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Canonical C-ABI function shim symbol: `__finch_rust_<pkg>_<item>`.
pub fn fn_shim_symbol_name(pkg: &str, rust_path: &str) -> String {
    format!(
        "__finch_rust_{}_{}",
        sanitize_symbol_segment(pkg),
        sanitize_symbol_segment(rust_path)
    )
}

/// Canonical C-ABI opaque handle final-release destructor shim:
/// `__finch_rust_<pkg>_<Type>_drop`.
pub fn drop_shim_symbol_name(pkg: &str, rust_type_path: &str) -> String {
    format!(
        "__finch_rust_{}_{}_drop",
        sanitize_symbol_segment(pkg),
        sanitize_symbol_segment(rust_type_path)
    )
}

/// Canonical static `finch_abi::TypeDesc` symbol for an opaque Rust type.
pub fn type_desc_static_symbol_name(pkg: &str, rust_type_path: &str) -> String {
    format!(
        "__FINCH_TYPEDESC_{}_{}",
        sanitize_symbol_segment(pkg).to_ascii_uppercase(),
        sanitize_symbol_segment(rust_type_path).to_ascii_uppercase()
    )
}

/// Canonical `const fn` builder name returning `finch_abi::TypeDesc`.
pub fn type_desc_builder_fn_name(pkg: &str, rust_type_path: &str) -> String {
    format!(
        "__finch_rust_{}_{}_type_desc",
        sanitize_symbol_segment(pkg),
        sanitize_symbol_segment(rust_type_path)
    )
}

/// Canonical C-ABI owned buffer free shim symbol: `__finch_rust_<pkg>_free_buf`.
pub fn free_buf_symbol_name(pkg: &str) -> String {
    format!("__finch_rust_{}_free_buf", sanitize_symbol_segment(pkg))
}

/// Canonical ABI version static symbol exported by the shim crate.
pub fn abi_version_symbol_name(pkg: &str) -> String {
    format!(
        "__FINCH_RUST_{}_ABI_VERSION",
        sanitize_symbol_segment(pkg).to_ascii_uppercase()
    )
}

/// Canonical fingerprint static symbol exported by the shim crate.
pub fn fingerprint_symbol_name(pkg: &str) -> String {
    format!(
        "__FINCH_RUST_{}_FINGERPRINT",
        sanitize_symbol_segment(pkg).to_ascii_uppercase()
    )
}

fn compute_type_id(pkg: &str, rust_path: &str, finch_name: &str) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_str("finch-rust-opaque");
    h.write_str(pkg);
    h.write_str(rust_path);
    h.write_str(finch_name);
    h.finish()
}

fn classify_param_ownership(ty: &RustType) -> ParamOwnership {
    let leaf = match ty {
        RustType::Option(inner) => inner.as_ref(),
        value => value,
    };
    match leaf {
        RustType::StrRef | RustType::ByteSliceRef => ParamOwnership::BorrowedSpan,
        RustType::StringOwned | RustType::VecU8 => ParamOwnership::OwnedCopy,
        RustType::OpaqueRef(_) | RustType::SelfRef => ParamOwnership::BorrowedHandle,
        RustType::OpaqueMutRef(_) | RustType::SelfMutRef => ParamOwnership::BorrowedHandleMut,
        RustType::Opaque(_) | RustType::SelfVal => ParamOwnership::ConsumedHandle,
        _ => ParamOwnership::CopyScalar,
    }
}

/// A returned string or byte buffer is a Rust allocation, which Finch gives
/// back through the package's free shim.
fn returns_owned_buffer(ty: &RustType) -> bool {
    match ty {
        RustType::StrRef | RustType::ByteSliceRef | RustType::StringOwned | RustType::VecU8 => true,
        RustType::Option(inner) => returns_owned_buffer(inner),
        RustType::Result { ok, err } => returns_owned_buffer(ok) || returns_owned_buffer(err),
        _ => false,
    }
}

fn task_local_type(
    func: &MappedFunction,
    send_by_rust_type: &BTreeMap<String, bool>,
) -> Option<String> {
    // A constructor creates a handle on the worker. Its result needs the
    // same proof as an argument, even inside Result or Option.
    let mut refs = std::collections::BTreeSet::new();
    if func.rust.receiver != ReceiverKind::None
        && let Some(owner) = &func.rust.owner_type
    {
        refs.insert(owner.clone());
    }
    func.rust.return_type.collect_opaque_types(&mut refs);
    for p in &func.rust.params {
        p.ty.collect_opaque_types(&mut refs);
    }
    refs.into_iter()
        .find(|name| !send_by_rust_type.get(name).copied().unwrap_or(false))
}

/// Deterministic 64-bit FNV-1a hasher (independent of `std::hash::RandomState`).
struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(FNV1A64_BASIS)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        self.0 = fnv1a64(self.0, bytes);
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{ExtractContext, parse_rust_source, resolve_exports};
    use crate::naming::map_package_names;
    use finch_project::FinchManifest;

    #[test]
    fn builds_fingerprinted_summary_with_unselected_hints() {
        let rust_src = r#"
pub struct Regex;
pub enum Error { Bad }
impl Regex {
    pub fn new(pattern: &str) -> Result<Self, Error> { let _ = pattern; Ok(Regex) }
    pub fn is_match(&self, text: &str) -> bool { let _ = text; true }
    pub fn other(&self) -> i64 { 0 }
}
pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}
pub fn pick(re: Option<&mut Regex>, name: Option<&str>, limit: Option<i64>, spare: Regex) -> i64 {
    let _ = (re, name, spare);
    limit.unwrap_or(0)
}
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.regex]
path = "../regex"
exports = ["Regex::new", "Regex::is_match", "first_word", "pick"]
renames = { "Regex::new" = "compile" }
send_types = ["Regex"]
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("regex", rust_src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("regex", &m.rust["regex"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["regex"]).unwrap();
        let summary = BindingPackageSummary::build(&resolved, &mapped, target).unwrap();

        assert_eq!(summary.abi_version, ABI_VERSION);
        assert_eq!(summary.target, "aarch64-apple-darwin");
        assert_eq!(
            summary.free_buf_symbol.as_deref(),
            Some("__finch_rust_regex_free_buf")
        );

        // `Regex` was declared in `send_types`, `Error` was not (defaults to `is_send = false`).
        let regex_ty = summary
            .types
            .iter()
            .find(|t| t.finch_name == "Regex")
            .unwrap();
        assert!(regex_ty.is_send);
        assert_eq!(regex_ty.drop_symbol, "__finch_rust_regex_Regex_drop");
        let err_ty = summary
            .types
            .iter()
            .find(|t| t.finch_name == "Error")
            .unwrap();
        assert!(!err_ty.is_send);

        let function = |owner: Option<&str>, name: &str| {
            summary
                .functions
                .iter()
                .find(|f| f.owner_type.as_deref() == owner && f.finch_name == name)
        };
        let fw = function(None, "firstWord").expect("firstWord(_:) should be exported");
        assert_eq!(fw.params.len(), 1);
        assert_eq!(fw.params[0].external_label, None);
        assert_eq!(fw.params[0].finch_type, FinchType::String);
        assert_eq!(fw.params[0].ownership, ParamOwnership::BorrowedSpan);
        assert_eq!(
            fw.return_type,
            FinchType::Optional(Box::new(FinchType::String))
        );

        let compile = function(Some("Regex"), "compile").expect("Regex.compile(_:) is exported");
        assert!(compile.is_static);
        assert_eq!(compile.c_symbol, "__finch_rust_regex_Regex_new");
        assert_eq!(compile.return_type.to_string(), "Result<Regex, Error>");

        // An optional parameter has the contract of its value. Its type alone
        // says that it is optional.
        let pick = function(None, "pick").expect("pick is exported");
        let contracts: Vec<_> = pick
            .params
            .iter()
            .map(|p| (p.finch_type.to_string(), p.ownership))
            .collect();
        assert_eq!(
            contracts,
            [
                ("Regex?".to_string(), ParamOwnership::BorrowedHandleMut),
                ("String?".to_string(), ParamOwnership::BorrowedSpan),
                ("Int?".to_string(), ParamOwnership::CopyScalar),
                ("Regex".to_string(), ParamOwnership::ConsumedHandle),
            ]
        );

        // `Regex::other` is not exported, and the summary says how to export it.
        assert!(function(Some("Regex"), "other").is_none());
        let hint = summary
            .unselected_hints
            .iter()
            .find(|h| h.owner_type.as_deref() == Some("Regex") && h.finch_name == "other")
            .expect("unselected hint should exist for Regex.other");
        assert_eq!(hint.rust_path, "Regex::other");
        assert_eq!(
            hint.suggestion,
            "add 'Regex::other' to [rust.regex].exports in finch.toml"
        );

        // The fingerprint covers the target and is the same on every run.
        assert_eq!(summary.fingerprint, summary.recompute_fingerprint());
        let linux =
            BindingPackageSummary::build(&resolved, &mapped, SupportedTarget::LinuxArm64).unwrap();
        assert_ne!(summary.fingerprint, linux.fingerprint);
        // The numbers are stored in generated code and compared across
        // builds. These were recorded with version 4 of the ABI, before the
        // hash moved to `finch_abi::fnv`. A change of the hash or its framing
        // fails here, and a new version of the ABI does not.
        let recorded = |summary: &BindingPackageSummary| {
            let mut summary = summary.clone();
            summary.abi_version = 4;
            summary.recompute_fingerprint()
        };
        assert_eq!(recorded(&summary), 12_685_233_638_331_248_992);
        assert_eq!(recorded(&linux), 13_343_367_581_703_495_463);
        assert_ne!(recorded(&summary), summary.fingerprint);
        assert_eq!(summary.types[0].type_id, 2_141_855_039_560_860_957);
    }

    #[test]
    fn blocking_function_with_non_send_handle_is_rejected() {
        let rust_src = r#"
pub struct DbConn;
impl DbConn {
    pub fn slow_query(&self, sql: &str) -> i64 { let _ = sql; 1 }
}
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.db]
path = "../db"
exports = ["DbConn::slow_query"]
blocking = ["DbConn::slow_query"]
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("db", rust_src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("db", &m.rust["db"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["db"]).unwrap();

        let err = BindingPackageSummary::build(&resolved, &mapped, target)
            .expect_err("blocking call on non-Send handle must be rejected");
        assert!(matches!(err, BindgenError::InvalidContract { .. }));
    }
}
