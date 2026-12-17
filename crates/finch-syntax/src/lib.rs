//! Lexer, conditional compilation, AST, and recursive-descent parser for Finch.

pub mod ast;
pub mod cond_compile;
#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;
pub mod lexer;
pub mod parser;

pub use cond_compile::{TargetEnv, preprocess};
pub use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
pub use lexer::lex;
pub use parser::Parser;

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
    parser.parse_source_file(bag)
}

/// Lexes, preprocesses `#if` directives for the host target, and parses a `.finch` source file.
pub fn parse_source(file_id: FileId, source: &str, bag: &mut DiagnosticBag) -> ast::SourceFile {
    parse_with_target(file_id, source, TargetEnv::host(), bag)
}
