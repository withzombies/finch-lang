//! Target validation and Cranelift ISA / `ObjectModule` configuration.
//!
//! Enforces Finch's three-platform policy (`guide/src/getting-started.md`)
//! upfront before Cranelift ISA selection:
//! 1. macOS arm64 (`aarch64-apple-darwin`, Mach-O)
//! 2. Linux arm64 (`aarch64-unknown-linux-gnu`, ELF)
//! 3. Linux x64 (`x86_64-unknown-linux-gnu`, ELF)

use std::str::FromStr;
use std::sync::Arc;

use cranelift_codegen::isa::{self, CallConv, OwnedTargetIsa, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_module::default_libcall_names;
use cranelift_object::{ObjectBuilder, ObjectModule};
use finch_abi::SupportedTarget;
use target_lexicon::Triple;

use crate::error::CodegenError;

/// Optimization level for Cranelift code generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptLevel {
    /// Fast compilation with minimal backend optimization (`opt_level = none`).
    None,
    /// Balanced codegen optimization (`opt_level = speed`, default).
    #[default]
    Speed,
    /// Optimize for both speed and code size (`opt_level = speed_and_size`).
    SpeedAndSize,
}

impl OptLevel {
    /// Returns the Cranelift `opt_level` setting string.
    pub const fn as_cranelift_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Speed => "speed",
            Self::SpeedAndSize => "speed_and_size",
        }
    }
}

/// Validates a target triple string via [`SupportedTarget::parse_triple`] before
/// any Cranelift ISA lookup occurs (historical design archive: `book/plan.md` line 22).
pub fn validate_target_triple(triple: &str) -> Result<SupportedTarget, CodegenError> {
    SupportedTarget::parse_triple(triple).map_err(CodegenError::UnsupportedTarget)
}

/// Validates an OS/architecture pair via [`SupportedTarget::from_os_arch`].
pub fn validate_os_arch(os: &str, arch: &str) -> Result<SupportedTarget, CodegenError> {
    SupportedTarget::from_os_arch(os, arch).map_err(CodegenError::UnsupportedTarget)
}

/// Detects and validates the current host platform.
pub fn host_target() -> Result<SupportedTarget, CodegenError> {
    SupportedTarget::host().map_err(CodegenError::UnsupportedTarget)
}

/// Converts a validated [`SupportedTarget`] into a `target_lexicon::Triple`.
pub fn target_triple(target: SupportedTarget) -> Result<Triple, CodegenError> {
    Triple::from_str(target.canonical_triple()).map_err(|err| {
        CodegenError::IsaConfig(format!(
            "failed to parse canonical triple `{}`: {err}",
            target.canonical_triple()
        ))
    })
}

/// Returns the platform C ABI calling convention for `target`.
pub fn default_call_conv(target: SupportedTarget) -> CallConv {
    match target {
        SupportedTarget::MacOsArm64 => CallConv::AppleAarch64,
        SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => CallConv::SystemV,
    }
}

/// Builds a Cranelift [`TargetIsa`] configured for `target` with PIC enabled
/// for Mach-O / ELF linking compatibility. `keeps_frames` tells that generated
/// code asks for its frame pointer, also after optimization.
pub fn build_isa(
    target: SupportedTarget,
    opt_level: OptLevel,
    keeps_frames: bool,
) -> Result<Arc<dyn TargetIsa>, CodegenError> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", opt_level.as_cranelift_str())
        .map_err(|e| CodegenError::IsaConfig(e.to_string()))?;
    // Position-independent code is required by macOS arm64 Mach-O (`ld`) and
    // modern Linux PIE executables.
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| CodegenError::IsaConfig(e.to_string()))?;
    if keeps_frames || opt_level == OptLevel::None {
        flag_builder
            .set("preserve_frame_pointers", "true")
            .map_err(|e| CodegenError::IsaConfig(e.to_string()))?;
    }
    // Each generated function is verified once before it is compiled. This is
    // for Cranelift's own passes: four or five more times for each function. It
    // finds mistakes in Cranelift, so our tests do it and a user's build does not.
    let verifies_passes = cfg!(debug_assertions);
    flag_builder
        .set("enable_verifier", &verifies_passes.to_string())
        .map_err(|e| CodegenError::IsaConfig(e.to_string()))?;
    let flags = settings::Flags::new(flag_builder);

    // When compiling for the current host, prefer `cranelift_native::builder()`
    // so host CPU features (e.g. Apple Silicon arm64 features) are detected,
    // falling back to canonical triple lookup for cross-target emission.
    let is_host = SupportedTarget::host().ok() == Some(target);
    let isa_builder = if is_host {
        match cranelift_native::builder() {
            Ok(builder) => builder,
            Err(_) => {
                let triple = target_triple(target)?;
                isa::lookup(triple).map_err(|e| CodegenError::IsaConfig(e.to_string()))?
            }
        }
    } else {
        let triple = target_triple(target)?;
        isa::lookup(triple).map_err(|e| CodegenError::IsaConfig(e.to_string()))?
    };

    isa_builder
        .finish(flags)
        .map_err(|e| CodegenError::IsaConfig(e.to_string()))
}

/// Constructs a Cranelift [`ObjectModule`] for `module_name` targeting `target`.
pub fn build_object_module(
    module_name: &str,
    target: SupportedTarget,
    opt_level: OptLevel,
    keeps_frames: bool,
) -> Result<ObjectModule, CodegenError> {
    object_module(module_name, build_isa(target, opt_level, keeps_frames)?)
}

/// An empty object file for `isa`.
pub(crate) fn object_module(
    module_name: &str,
    isa: OwnedTargetIsa,
) -> Result<ObjectModule, CodegenError> {
    let builder = ObjectBuilder::new(isa, module_name, default_libcall_names())
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    Ok(ObjectModule::new(builder))
}
