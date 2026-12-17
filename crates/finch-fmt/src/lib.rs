//! Lossless, comment- and `#if`-preserving, token-verified Finch source code formatter.

pub mod diff;
#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;
pub mod rules;
pub mod scanner;

use std::fmt;
use std::path::{Path, PathBuf};

use finch_diagnostics::{DiagnosticBag, SourceMap, render_bag_plain};
use finch_syntax::lexer::token::{Keyword, Token, TokenKind};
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

    if has_cond_directives(&raw_tokens) {
        let active_tokens = finch_syntax::cond_compile::preprocess(
            raw_tokens.clone(),
            TargetEnv::host(),
            &mut diagnostics,
        );
        if diagnostics.has_errors() {
            return Err(FormatError::Syntax {
                source_map,
                diagnostics,
            });
        }
        let mut parser = Parser::new(file_id, source, active_tokens);
        let _ = parser.parse_source_file(&mut diagnostics);
    } else {
        let mut parser = Parser::new(file_id, source, raw_tokens.clone());
        let _ = parser.parse_source_file(&mut diagnostics);
    }

    if diagnostics.has_errors() {
        return Err(FormatError::Syntax {
            source_map,
            diagnostics,
        });
    }

    let items = scanner::scan(source);
    let formatted = rules::format_items(&items, config);

    verify_token_equivalence(file_name, &raw_tokens, &formatted)?;
    verify_idempotency(file_name, &formatted, config)?;

    let changed = formatted != source;
    let unified_diff = if changed {
        diff::unified_diff(file_name, source, &formatted)
    } else {
        None
    };

    Ok(FormatOutcome {
        formatted,
        changed,
        unified_diff,
    })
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

fn has_cond_directives(tokens: &[Token]) -> bool {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != TokenKind::Hash {
            continue;
        }
        let Some(next) = tokens.get(idx.saturating_add(1)) else {
            continue;
        };
        if next.has_leading_whitespace || next.has_leading_newline {
            continue;
        }
        let is_dir = matches!(&next.kind, TokenKind::Kw(Keyword::If | Keyword::Else))
            || matches!(
                &next.kind,
                TokenKind::Ident(s) if s == "elseif" || s == "endif"
            );
        if is_dir {
            return true;
        }
    }
    false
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
