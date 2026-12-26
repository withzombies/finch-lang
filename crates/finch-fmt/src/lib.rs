//! Lossless, comment- and `#if`-preserving, token-verified Finch source code formatter.

pub use finch_diagnostics::diff;
#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;
pub mod rules;
pub mod scanner;

use std::fmt;
use std::path::{Path, PathBuf};

use finch_diagnostics::{BytePos, DiagnosticBag, SourceMap, render_bag_plain};
use finch_syntax::cond_compile::{has_directives, preprocess};
use finch_syntax::lexer::token::{Token, TokenKind};
use finch_syntax::{Parser, TargetEnv};

/// Configuration options controlling Finch source formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatConfig {
    pub indent_width: usize,
    pub max_width: usize,
}

impl Default for FormatConfig {
    fn default() -> Self {
        Self {
            indent_width: 4,
            max_width: 100,
        }
    }
}

/// Result of formatting a Finch source string or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOutcome {
    pub formatted: String,
    pub changed: bool,
    pub unified_diff: Option<String>,
}

/// Error returned when a Finch source file cannot be formatted safely.
#[derive(Debug)]
pub enum FormatError {
    Syntax {
        source_map: finch_diagnostics::SourceMap,
        diagnostics: finch_diagnostics::DiagnosticBag,
    },
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    TokenMismatch {
        file_name: String,
        detail: String,
    },
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax {
                source_map,
                diagnostics,
            } => {
                let rendered = render_bag_plain(source_map, diagnostics);
                if rendered.is_empty() {
                    write!(f, "cannot format file due to syntax errors")
                } else {
                    write!(f, "{rendered}")
                }
            }
            Self::Io { path, source } => {
                write!(f, "I/O error on `{}`: {source}", path.display())
            }
            Self::TokenMismatch { file_name, detail } => {
                write!(
                    f,
                    "formatter verification failed for `{file_name}`: {detail}"
                )
            }
        }
    }
}

impl std::error::Error for FormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Syntax { .. } | Self::TokenMismatch { .. } => None,
        }
    }
}

/// Formats a Finch source string losslessly, rejecting syntactically invalid input
/// and verifying both semantic token equivalence and idempotency before returning.
pub fn format_source(
    file_name: &str,
    source: &str,
    config: &FormatConfig,
) -> Result<FormatOutcome, FormatError> {
    let mut source_map = SourceMap::new();
    let file_id = source_map.add_file(file_name.to_string(), source.to_string());
    let mut diagnostics = DiagnosticBag::new();

    let raw_tokens = finch_syntax::lexer::lex(file_id, source, &mut diagnostics);
    if diagnostics.has_errors() {
        return Err(FormatError::Syntax {
            source_map,
            diagnostics,
        });
    }

    // Keep all branches for token equivalence. Most inputs have no
    // directives and can be parsed directly from the raw stream.
    let active;
    let parse_tokens = if has_directives(&raw_tokens) {
        active = preprocess(raw_tokens.clone(), TargetEnv::host(), &mut diagnostics);
        if diagnostics.has_errors() {
            return Err(FormatError::Syntax {
                source_map,
                diagnostics,
            });
        }
        active.as_slice()
    } else {
        raw_tokens.as_slice()
    };
    let mut parser = Parser::new(file_id, source, parse_tokens);
    parser.parse_source_file(&mut diagnostics);

    if diagnostics.has_errors() {
        return Err(FormatError::Syntax {
            source_map,
            diagnostics,
        });
    }

    // `Box<Box<Int>>= y` has the token `>>=`, which only the parser can split.
    // With a space before the `=` every later step sees two tokens.
    let equals = parser.split_equals();
    if !equals.is_empty() {
        let mut outcome = format_source(file_name, &with_spaces(source, equals), config)?;
        outcome.compare_with(file_name, source);
        return Ok(outcome);
    }

    let items = scanner::scan(source);
    let formatted = rules::format_items(&items, config);

    verify_token_equivalence(file_name, &raw_tokens, &formatted)?;
    verify_idempotency(file_name, &formatted, config)?;

    let mut outcome = FormatOutcome {
        formatted,
        changed: false,
        unified_diff: None,
    };
    outcome.compare_with(file_name, source);
    Ok(outcome)
}

impl FormatOutcome {
    fn compare_with(&mut self, file_name: &str, source: &str) {
        self.changed = self.formatted != source;
        self.unified_diff = diff::unified_diff(file_name, source, &self.formatted);
    }
}

/// `source` with a space at each of these ascending positions.
fn with_spaces(source: &str, positions: &[BytePos]) -> String {
    let mut spaced = String::with_capacity(source.len() + positions.len());
    let mut copied = 0;
    for position in positions {
        let end = position.0 as usize;
        spaced.push_str(source.get(copied..end).unwrap_or_default());
        spaced.push(' ');
        copied = end;
    }
    spaced.push_str(source.get(copied..).unwrap_or_default());
    spaced
}

/// Reads and formats a `.finch` file on disk.
///
/// When `check_only` is `false` and the formatted output differs from the input,
/// writes the formatted content back to `path`.
pub fn format_file(
    path: &Path,
    check_only: bool,
    config: &FormatConfig,
) -> Result<FormatOutcome, FormatError> {
    let source = std::fs::read_to_string(path).map_err(|source| FormatError::Io {
        path: PathBuf::from(path),
        source,
    })?;

    let file_name = path.display().to_string();
    let outcome = format_source(&file_name, &source, config)?;

    if !check_only && outcome.changed {
        std::fs::write(path, &outcome.formatted).map_err(|source| FormatError::Io {
            path: PathBuf::from(path),
            source,
        })?;
    }

    Ok(outcome)
}

fn is_semantic_token(kind: &TokenKind) -> bool {
    !matches!(
        kind,
        TokenKind::Semi | TokenKind::VirtualSemi | TokenKind::Eof
    )
}

fn token_kinds_equivalent(orig: &TokenKind, fmt: &TokenKind) -> bool {
    match (orig, fmt) {
        (TokenKind::DocComment(a), TokenKind::DocComment(b)) => a.trim_end() == b.trim_end(),
        _ => orig == fmt,
    }
}

fn verify_token_equivalence(
    file_name: &str,
    original_tokens: &[Token],
    formatted: &str,
) -> Result<(), FormatError> {
    let mut fmt_map = SourceMap::new();
    let fmt_file = fmt_map.add_file(file_name.to_string(), formatted.to_string());
    let mut fmt_bag = DiagnosticBag::new();
    let fmt_tokens = finch_syntax::lexer::lex(fmt_file, formatted, &mut fmt_bag);

    if fmt_bag.has_errors() {
        return Err(FormatError::TokenMismatch {
            file_name: file_name.to_string(),
            detail: format!(
                "formatted output failed to re-lex: {}",
                render_bag_plain(&fmt_map, &fmt_bag)
            ),
        });
    }

    let orig_sem: Vec<&TokenKind> = original_tokens
        .iter()
        .map(|t| &t.kind)
        .filter(|k| is_semantic_token(k))
        .collect();
    let fmt_sem: Vec<&TokenKind> = fmt_tokens
        .iter()
        .map(|t| &t.kind)
        .filter(|k| is_semantic_token(k))
        .collect();

    if orig_sem.len() != fmt_sem.len() {
        return Err(FormatError::TokenMismatch {
            file_name: file_name.to_string(),
            detail: format!(
                "semantic token count changed from {} to {}",
                orig_sem.len(),
                fmt_sem.len()
            ),
        });
    }

    for (idx, (orig_k, fmt_k)) in orig_sem.iter().zip(fmt_sem.iter()).enumerate() {
        if !token_kinds_equivalent(orig_k, fmt_k) {
            return Err(FormatError::TokenMismatch {
                file_name: file_name.to_string(),
                detail: format!(
                    "semantic token mismatch at index {idx}: expected `{}` ({orig_k:?}), found `{}` ({fmt_k:?})",
                    orig_k.describe(),
                    fmt_k.describe()
                ),
            });
        }
    }

    Ok(())
}

fn verify_idempotency(
    file_name: &str,
    formatted: &str,
    config: &FormatConfig,
) -> Result<(), FormatError> {
    let second_items = scanner::scan(formatted);
    let second_pass = rules::format_items(&second_items, config);
    if second_pass != formatted {
        return Err(FormatError::TokenMismatch {
            file_name: file_name.to_string(),
            detail: "formatter output is not idempotent on second pass".to_string(),
        });
    }
    Ok(())
}
