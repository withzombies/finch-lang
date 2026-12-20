//! Compile-time conditional compilation (`#if`, `#elseif`, `#else`, `#endif`).
//!
//! Evaluates target conditions over [`TargetEnv`] supporting `os(macOS)`,
//! `os(Linux)`, `arch(arm64)`, `arch(x64)`, boolean `!`, `&&`, `||`, and
//! parenthesized grouping, emitting diagnostics on unknown predicates, unknown
//! target values, malformed conditions, or unclosed `#if` blocks.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::lexer::token::{Keyword, Token, TokenKind};

/// Target operating system and CPU architecture used to evaluate `#if` directives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetEnv<'a> {
    pub os: &'a str,
    pub arch: &'a str,
}

impl<'a> TargetEnv<'a> {
    /// Creates a new target environment.
    pub const fn new(os: &'a str, arch: &'a str) -> Self {
        Self { os, arch }
    }

    /// Returns the host target environment using Finch's canonical OS and architecture names.
    pub const fn host() -> Self {
        let os = if cfg!(target_os = "macos") {
            "macOS"
        } else if cfg!(target_os = "linux") {
            "Linux"
        } else {
            "unknown"
        };
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "x86_64") {
            "x64"
        } else {
            "unknown"
        };
        Self { os, arch }
    }
}

#[derive(Debug, Clone)]
struct CondFrame {
    if_span: Span,
    parent_active: bool,
    branch_taken: bool,
    currently_active: bool,
    seen_else: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    If,
    ElseIf,
    Else,
    EndIf,
}

/// Whether parsing needs a separate active token stream when the caller
/// also needs the original tokens (e.g. to verify formatting).
pub fn has_directives(tokens: &[Token]) -> bool {
    tokens
        .windows(2)
        .any(|pair| match_directive(pair, 0).is_some())
}

/// Evaluates `#if` / `#elseif` / `#else` / `#endif` directives on a lexed token stream,
/// stripping inactive branches while preserving `Eof` and diagnostic spans.
pub fn preprocess(
    mut tokens: Vec<Token>,
    env: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> Vec<Token> {
    // Compact into the same vector. Positions before `kept` contain active
    // tokens. Everything from `i` onward is still the original input.
    let mut kept = 0;
    let mut stack: Vec<CondFrame> = Vec::new();
    let mut i = 0;
    let mut force_leading_newline = false;

    while i < tokens.len() {
        if matches!(tokens[i].kind, TokenKind::Eof) {
            tokens.swap(kept, i);
            kept += 1;
            break;
        }

        if let Some(dir) = match_directive(&tokens, i) {
            let dir_span = tokens[i].span.merge_or_self(tokens[i + 1].span);
            let dir_had_nl = tokens[i].has_leading_newline;
            i += 2; // consume `#` and directive name

            // Collect tokens belonging to this directive's condition line (same line until newline or EOF)
            let line_start = i;
            while i < tokens.len()
                && !matches!(tokens[i].kind, TokenKind::Eof)
                && !tokens[i].has_leading_newline
            {
                i += 1;
            }
            let cond_slice = &tokens[line_start..i];

            match dir {
                Directive::If => {
                    let parent_active = stack.last().is_none_or(|f| f.currently_active);
                    let cond_val = eval_condition_line(cond_slice, dir_span, env, bag);
                    let active = parent_active && cond_val;
                    stack.push(CondFrame {
                        if_span: dir_span,
                        parent_active,
                        branch_taken: active,
                        currently_active: active,
                        seen_else: false,
                    });
                }
                Directive::ElseIf => {
                    let cond_val = eval_condition_line(cond_slice, dir_span, env, bag);
                    match stack.last_mut() {
                        None => {
                            bag.emit(
                                Diagnostic::error("`#elseif` without matching `#if`")
                                    .with_code("E0010")
                                    .with_primary_label(dir_span, "unexpected `#elseif`"),
                            );
                        }
                        Some(frame) => {
                            if frame.seen_else {
                                bag.emit(
                                    Diagnostic::error("`#elseif` cannot appear after `#else`")
                                        .with_code("E0010")
                                        .with_primary_label(dir_span, "`#elseif` after `#else`"),
                                );
                                frame.currently_active = false;
                            } else if frame.parent_active && !frame.branch_taken && cond_val {
                                frame.branch_taken = true;
                                frame.currently_active = true;
                            } else {
                                frame.currently_active = false;
                            }
                        }
                    }
                }
                Directive::Else => {
                    if let (Some(first), Some(last)) = (cond_slice.first(), cond_slice.last()) {
                        let extra_span = first.span.merge_or_self(last.span);
                        bag.emit(
                            Diagnostic::error("unexpected tokens after `#else`")
                                .with_code("E0011")
                                .with_primary_label(
                                    extra_span,
                                    "`#else` does not accept a condition; use `#elseif`",
                                ),
                        );
                    }
                    match stack.last_mut() {
                        None => {
                            bag.emit(
                                Diagnostic::error("`#else` without matching `#if`")
                                    .with_code("E0010")
                                    .with_primary_label(dir_span, "unexpected `#else`"),
                            );
                        }
                        Some(frame) => {
                            if frame.seen_else {
                                bag.emit(
                                    Diagnostic::error("duplicate `#else` in `#if` block")
                                        .with_code("E0010")
                                        .with_primary_label(dir_span, "duplicate `#else`"),
                                );
                                frame.currently_active = false;
                            } else {
                                frame.seen_else = true;
                                frame.currently_active = frame.parent_active && !frame.branch_taken;
                                if frame.currently_active {
                                    frame.branch_taken = true;
                                }
                            }
                        }
                    }
                }
                Directive::EndIf => {
                    if let (Some(first), Some(last)) = (cond_slice.first(), cond_slice.last()) {
                        let extra_span = first.span.merge_or_self(last.span);
                        bag.emit(
                            Diagnostic::error("unexpected tokens after `#endif`")
                                .with_code("E0011")
                                .with_primary_label(extra_span, "unexpected tokens after `#endif`"),
                        );
                    }
                    if stack.pop().is_none() {
                        bag.emit(
                            Diagnostic::error("`#endif` without matching `#if`")
                                .with_code("E0010")
                                .with_primary_label(dir_span, "unexpected `#endif`"),
                        );
                    }
                }
            }

            if dir_had_nl {
                force_leading_newline = true;
            }
            continue;
        }

        let is_active = stack.last().is_none_or(|f| f.currently_active);
        if is_active {
            if force_leading_newline {
                tokens[i].has_leading_newline = true;
                tokens[i].has_leading_whitespace = true;
                force_leading_newline = false;
            }
            if kept != i {
                tokens.swap(kept, i);
            }
            kept += 1;
        }
        i += 1;
    }

    for frame in stack {
        bag.emit(
            Diagnostic::error("unterminated `#if` conditional compilation block")
                .with_code("E0012")
                .with_primary_label(frame.if_span, "missing matching `#endif`"),
        );
    }

    tokens.truncate(kept);
    tokens
}

fn match_directive(tokens: &[Token], idx: usize) -> Option<Directive> {
    if tokens.get(idx)?.kind != TokenKind::Hash {
        return None;
    }
    let next = tokens.get(idx + 1)?;
    if next.has_leading_whitespace || next.has_leading_newline {
        return None;
    }
    match &next.kind {
        TokenKind::Kw(Keyword::If) => Some(Directive::If),
        TokenKind::Kw(Keyword::Else) => Some(Directive::Else),
        TokenKind::Ident(s) if s == "elseif" => Some(Directive::ElseIf),
        TokenKind::Ident(s) if s == "endif" => Some(Directive::EndIf),
        _ => None,
    }
}

struct CondParser<'a> {
    depth: usize,
    tokens: &'a [Token],
    pos: usize,
    dir_span: Span,
    env: TargetEnv<'a>,
}

fn eval_condition_line(
    tokens: &[Token],
    dir_span: Span,
    env: TargetEnv<'_>,
    bag: &mut DiagnosticBag,
) -> bool {
    if tokens.is_empty() {
        bag.emit(
            Diagnostic::error("expected condition after `#if` / `#elseif`")
                .with_code("E0011")
                .with_primary_label(dir_span, "missing compilation condition"),
        );
        return false;
    }

    let mut parser = CondParser {
        depth: 0,
        tokens,
        pos: 0,
        dir_span,
        env,
    };
    let result = parser.parse_or(bag);

    if let (Some(first), Some(last)) = (parser.tokens.get(parser.pos), parser.tokens.last()) {
        let extra = first.span.merge_or_self(last.span);
        bag.emit(
            Diagnostic::error("unexpected tokens in conditional compilation expression")
                .with_code("E0011")
                .with_primary_label(extra, "unexpected trailing tokens"),
        );
    }

    result
}

impl<'a> CondParser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn parse_or(&mut self, bag: &mut DiagnosticBag) -> bool {
        let mut lhs = self.parse_and(bag);
        while self.peek().is_some_and(|t| t.kind == TokenKind::PipePipe) {
            self.bump();
            let rhs = self.parse_and(bag);
            lhs = lhs || rhs;
        }
        lhs
    }

    fn parse_and(&mut self, bag: &mut DiagnosticBag) -> bool {
        let mut lhs = self.parse_unary(bag);
        while self.peek().is_some_and(|t| t.kind == TokenKind::AmpAmp) {
            self.bump();
            let rhs = self.parse_unary(bag);
            lhs = lhs && rhs;
        }
        lhs
    }

    fn parse_unary(&mut self, bag: &mut DiagnosticBag) -> bool {
        if self.depth >= crate::MAX_NESTING {
            bag.emit(crate::too_deep(
                self.peek().map_or(self.dir_span, |t| t.span),
            ));
            self.pos = self.tokens.len();
            return false;
        }
        self.depth += 1;
        let value = self.parse_unary_inner(bag);
        self.depth -= 1;
        value
    }

    fn parse_unary_inner(&mut self, bag: &mut DiagnosticBag) -> bool {
        if self.peek().is_some_and(|t| t.kind == TokenKind::Bang) {
            self.bump();
            return !self.parse_unary(bag);
        }
        self.parse_primary(bag)
    }

    fn parse_primary(&mut self, bag: &mut DiagnosticBag) -> bool {
        let Some(tok) = self.bump() else {
            bag.emit(
                Diagnostic::error("expected compilation condition")
                    .with_code("E0011")
                    .with_primary_label(self.dir_span, "incomplete condition"),
            );
            return false;
        };

        match &tok.kind {
            TokenKind::LParen => {
                let val = self.parse_or(bag);
                if self.peek().is_some_and(|t| t.kind == TokenKind::RParen) {
                    self.bump();
                } else {
                    bag.emit(
                        Diagnostic::error("expected `)` to close grouped `#if` condition")
                            .with_code("E0011")
                            .with_primary_label(tok.span, "unclosed `(`"),
                    );
                }
                val
            }
            TokenKind::Ident(name) => self.parse_predicate(name, tok.span, bag),
            other => {
                bag.emit(
                    Diagnostic::error(format!(
                        "unexpected {} in `#if` condition",
                        other.describe()
                    ))
                    .with_code("E0011")
                    .with_primary_label(tok.span, "expected `os(...)`, `arch(...)`, `!`, or `(`"),
                );
                false
            }
        }
    }

    fn parse_predicate(&mut self, name: &str, name_span: Span, bag: &mut DiagnosticBag) -> bool {
        enum Predicate {
            Os,
            Arch,
        }
        let pred = match name {
            "os" => Predicate::Os,
            "arch" => Predicate::Arch,
            _ => {
                // Consume optional `(arg)` so we don't emit cascading trailing-token errors
                let mut full_span = name_span;
                if self.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
                    self.bump();
                    while let Some(t) = self.bump() {
                        full_span = full_span.merge_or_self(t.span);
                        if t.kind == TokenKind::RParen {
                            break;
                        }
                    }
                }
                bag.emit(
                    Diagnostic::error(format!("unknown compilation condition `{name}`"))
                        .with_code("E0013")
                        .with_primary_label(full_span, "unknown `#if` predicate")
                        .with_help("supported conditions are `os(macOS)`, `os(Linux)`, `arch(arm64)`, and `arch(x64)`"),
                );
                return false;
            }
        };

        if !self.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
            bag.emit(
                Diagnostic::error(format!("expected `(` after `{name}` in `#if` condition"))
                    .with_code("E0011")
                    .with_primary_label(name_span, "expected argument in parentheses"),
            );
            return false;
        }
        self.bump(); // '('

        let Some(arg_tok) = self.bump() else {
            bag.emit(
                Diagnostic::error(format!("expected target name inside `{name}(...)`"))
                    .with_code("E0011")
                    .with_primary_label(name_span, "missing target name"),
            );
            return false;
        };

        let arg_name = match &arg_tok.kind {
            TokenKind::Ident(s) => s.as_str(),
            other => {
                bag.emit(
                    Diagnostic::error(format!(
                        "expected target identifier inside `{name}(...)`, found {}",
                        other.describe()
                    ))
                    .with_code("E0011")
                    .with_primary_label(arg_tok.span, "expected identifier"),
                );
                if self.peek().is_some_and(|t| t.kind == TokenKind::RParen) {
                    self.bump();
                }
                return false;
            }
        };

        let end_span = if let Some(rparen) = self.peek().filter(|t| t.kind == TokenKind::RParen) {
            let s = rparen.span;
            self.bump();
            s
        } else {
            bag.emit(
                Diagnostic::error(format!("expected `)` after `{name}({arg_name}`"))
                    .with_code("E0011")
                    .with_primary_label(arg_tok.span, "missing closing `)`"),
            );
            arg_tok.span
        };

        let full_span = name_span.merge_or_self(end_span);

        match pred {
            Predicate::Os => match arg_name {
                "macOS" | "Linux" => self.env.os == arg_name,
                _ => {
                    bag.emit(
                        Diagnostic::error(format!("unknown target OS `{arg_name}` in `os(...)`"))
                            .with_code("E0013")
                            .with_primary_label(full_span, "unsupported OS condition")
                            .with_help("supported OS values are `macOS` and `Linux`"),
                    );
                    false
                }
            },
            Predicate::Arch => match arg_name {
                "arm64" => self.env.arch == "arm64",
                // Accept the old spelling in both source and editor environments.
                "x64" | "x86_64" => matches!(self.env.arch, "x64" | "x86_64"),
                _ => {
                    bag.emit(
                        Diagnostic::error(format!(
                            "unknown target architecture `{arg_name}` in `arch(...)`"
                        ))
                        .with_code("E0013")
                        .with_primary_label(full_span, "unsupported architecture condition")
                        .with_help("supported architecture values are `arm64` and `x64`"),
                    );
                    false
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::{DiagnosticBag, FileId};

    use super::{TargetEnv, preprocess};
    use crate::lexer::lex;
    use crate::lexer::token::TokenKind;

    #[test]
    fn preprocessor_evaluates_nested_if_elseif_else_and_recovers_on_errors() {
        let src = r#"
#if os(macOS) && arch(arm64)
let active = 1
#elseif os(Linux)
let active = 2
#else
let active = 3
#endif
"#;
        let mut bag = DiagnosticBag::new();
        let tokens = lex(FileId::new(0), src, &mut bag);
        assert!(!bag.has_errors());

        let mac = preprocess(tokens.clone(), TargetEnv::new("macOS", "arm64"), &mut bag);
        assert!(!bag.has_errors());
        assert!(
            mac.iter()
                .any(|t| matches!(t.kind, TokenKind::IntLit { value: 1, .. }))
        );
        assert!(
            !mac.iter()
                .any(|t| matches!(t.kind, TokenKind::IntLit { value: 2, .. }))
        );
        assert!(
            !mac.iter()
                .any(|t| matches!(t.kind, TokenKind::IntLit { value: 3, .. }))
        );

        let linux = preprocess(tokens, TargetEnv::new("Linux", "x64"), &mut bag);
        assert!(!bag.has_errors());
        assert!(
            linux
                .iter()
                .any(|t| matches!(t.kind, TokenKind::IntLit { value: 2, .. }))
        );

        // Malformed unknown OS + unclosed `#if` emits diagnostics without panicking.
        let bad = "#if os(Plan9)\nlet x = 1\n";
        let mut bad_bag = DiagnosticBag::new();
        let bad_toks = lex(FileId::new(1), bad, &mut bad_bag);
        let _ = preprocess(bad_toks, TargetEnv::new("macOS", "arm64"), &mut bad_bag);
        assert!(bad_bag.has_errors());
    }
}
