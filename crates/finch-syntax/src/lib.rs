//! Lexer, conditional compilation, AST, and recursive-descent parser for Finch.

pub mod allow_comments;
pub mod ast;
pub mod cond_compile;
#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;
pub mod lexer;
pub mod parser;
pub mod places;
mod size_limits;

pub use cond_compile::{TargetEnv, preprocess};
use finch_diagnostics::codes;
pub use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
pub use lexer::lex;
pub use parser::{DeclHead, Parser, starts_declaration};

/// Lexes, preprocesses `#if` directives for `env`, and parses a single `.finch` source file.
pub fn parse_with_target(
    file_id: FileId,
    source: &str,
    env: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> ast::SourceFile {
    let tokens = lexer::lex(file_id, source, bag);
    let tokens = cond_compile::preprocess(tokens, env, bag);
    let mut parser = Parser::new(file_id, source, tokens);
    let file = parser.parse_source_file(bag);
    size_limits::check_file(file_id, source, bag);
    size_limits::check_functions(&file, bag);
    file
}

/// Lexes, preprocesses `#if` directives for the host target, and parses a `.finch` source file.
pub fn parse_source(file_id: FileId, source: &str, bag: &mut DiagnosticBag) -> ast::SourceFile {
    parse_with_target(file_id, source, TargetEnv::host(), bag)
}

// Keep recursive work bounded even in an unoptimized compiler. The parser
// also limits trees assembled iteratively, such as a long chain of calls.
const MAX_NESTING: usize = 64;
const MAX_TREE_HEIGHT: usize = 320;

fn too_deep(span: Span) -> Diagnostic {
    Diagnostic::error("source construct is nested too deeply")
        .with_code(codes::E0126)
        .with_primary_label(span, "the compiler reached its nesting limit here")
        .with_help("split the expression into local bindings or extract a helper")
}
