//! Source maps, byte spans, structured compiler diagnostics, and deterministic
//! plain-text / ANSI renderers for Finch.

pub mod diagnostic;
pub mod diff;
pub mod emitter;
#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;
pub mod source_map;
pub mod span;

pub use diagnostic::{
    Diagnostic, DiagnosticBag, DiagnosticCode, Label, LabelStyle, Severity, Suggestion, TextEdit,
};
pub use emitter::{
    ColorMode, DiagnosticEmitter, render_ansi, render_bag_ansi, render_bag_plain, render_plain,
    simple_error,
};
pub use source_map::{LineCol, SourceFile, SourceMap};
pub use span::{BytePos, FileId, Span};
