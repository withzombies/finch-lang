//! Pattern parsing (`case let .ok(.some(u))`, literals, tuples, wildcards, or-patterns).

use finch_diagnostics::{Diagnostic, DiagnosticBag};

use crate::ast::{PatLiteral, Path, Pattern, PatternKind};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

impl<'src> Parser<'src> {
    /// Parses a pattern, including top-level `|` or-patterns (`.a | .b`).
    pub fn parse_pattern(&mut self, bag: &mut DiagnosticBag) -> Pattern {
        self.parse_pattern_with_let(false, bag)
    }

    /// Recognize a range only where a match arm would otherwise expect
    /// `if` or `=>`. An ordinary range expression inside a guard is valid.
    pub(super) fn match_range_error(&self, pattern: &Pattern) -> Option<Diagnostic> {
        let (operator, next) = match self.cur_kind() {
            TokenKind::DotDotDot | TokenKind::DotDotLt => (self.cur_span(), 1),
            // Finch lexes the ambiguous `..` spelling as two dots.
            TokenKind::Dot if self.peek_nth(1).kind == TokenKind::Dot => {
                (self.cur_span().merge_or_self(self.peek_nth(1).span), 2)
            }
            _ => return None,
        };

        // Keep literal bounds in the example. Avoid guessing where a more
        // complicated expression ends or which names it references.
        let minus = self.peek_nth(next).kind == TokenKind::Minus;
        let upper = next + usize::from(minus);
        let (lo, hi) = match (
            &pattern.kind,
            &self.peek_nth(upper).kind,
            &self.peek_nth(upper + 1).kind,
        ) {
            (
                PatternKind::Literal(PatLiteral::Int {
                    raw: lo, negated, ..
                }),
                TokenKind::IntLit { raw: hi, .. },
                TokenKind::FatArrow,
            ) => {
                let signed = |digits: &str, negative| {
                    if negative {
                        format!("-{digits}")
                    } else {
                        digits.to_owned()
                    }
                };
                (signed(lo, *negated), signed(hi, minus))
            }
            _ => ("lower".to_owned(), "upper".to_owned()),
        };
        let mut error = Diagnostic::error("a range cannot be used as a match pattern")
            .with_code("E0104")
            .with_primary_label(operator, "test the range in an `if` guard");
        if !self.at(&TokenKind::DotDotLt) {
            error = error.with_help(format!(
                "include the upper bound with `case let n if ({lo}...{hi}).contains(n) =>`"
            ));
        }
        if !self.at(&TokenKind::DotDotDot) {
            error = error.with_help(format!(
                "exclude the upper bound with `case let n if ({lo}..<{hi}).contains(n) =>`"
            ));
        }
        Some(error)
    }

    /// Parses a pattern where `in_let` propagates a leading `case let` into nested bindings.
    pub(crate) fn parse_pattern_with_let(
        &mut self,
        in_let: bool,
        bag: &mut DiagnosticBag,
    ) -> Pattern {
        let first = self.parse_single_pattern(in_let, bag);
        if !self.at(&TokenKind::Pipe) {
            return first;
        }

        let start = first.span;
        let mut alts = vec![first];
        while self.eat(&TokenKind::Pipe).is_some() {
            alts.push(self.parse_single_pattern(in_let, bag));
        }
        let end = alts.last().map(|p| p.span).unwrap_or(start);
        self.pattern(PatternKind::Or(alts), start.merge_or_self(end))
    }

    fn parse_single_pattern(&mut self, in_let: bool, bag: &mut DiagnosticBag) -> Pattern {
        self.nested(bag, |this, bag| {
            this.parse_single_pattern_inner(in_let, bag)
        })
        .unwrap_or_else(|| self.pattern(PatternKind::Error, self.cur_span()))
    }

    fn parse_single_pattern_inner(&mut self, in_let: bool, bag: &mut DiagnosticBag) -> Pattern {
        self.skip_stray_doc_comments();
        let start = self.cur_span();

        // Leading `let` before pattern: `case let .ok(.some(user))` or `let x`
        if self.eat_kw(Keyword::Let).is_some() {
            let mut inner = self.parse_single_pattern(true, bag);
            inner.span = start.merge_or_self(inner.span);
            if let PatternKind::EnumCase {
                ref mut has_leading_let,
                ..
            } = inner.kind
            {
                *has_leading_let = true;
            }
            return inner;
        }

        match self.cur_kind() {
            // Wildcard `_`
            TokenKind::Kw(Keyword::Underscore) => self.token_pattern(PatternKind::Wildcard),

            // Boolean / nil / string / numeric literals
            TokenKind::Kw(Keyword::True) => {
                self.token_pattern(PatternKind::Literal(PatLiteral::Bool(true)))
            }
            TokenKind::Kw(Keyword::False) => {
                self.token_pattern(PatternKind::Literal(PatLiteral::Bool(false)))
            }
            TokenKind::Kw(Keyword::Nil) => {
                self.token_pattern(PatternKind::Literal(PatLiteral::Nil))
            }
            TokenKind::StringLit(_) => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::StringLit(s) => {
                        self.pattern(PatternKind::Literal(PatLiteral::String(s)), tok.span)
                    }
                    _ => self.pattern(PatternKind::Error, tok.span),
                }
            }
            TokenKind::IntLit { .. } => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::IntLit { raw, value, base } => self.pattern(
                        PatternKind::Literal(PatLiteral::Int {
                            raw,
                            value,
                            base,
                            negated: false,
                        }),
                        tok.span,
                    ),
                    _ => self.pattern(PatternKind::Error, tok.span),
                }
            }
            TokenKind::FloatLit { .. } => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::FloatLit { raw } => self.pattern(
                        PatternKind::Literal(PatLiteral::Float {
                            raw,
                            negated: false,
                        }),
                        tok.span,
                    ),
                    _ => self.pattern(PatternKind::Error, tok.span),
                }
            }
            TokenKind::Minus => {
                self.bump();
                match self.cur_kind() {
                    TokenKind::IntLit { .. } => {
                        let tok = self.bump();
                        match tok.kind {
                            TokenKind::IntLit { raw, value, base } => self.pattern(
                                PatternKind::Literal(PatLiteral::Int {
                                    raw,
                                    value,
                                    base,
                                    negated: true,
                                }),
                                start.merge_or_self(tok.span),
                            ),
                            _ => self.pattern(PatternKind::Error, start.merge_or_self(tok.span)),
                        }
                    }
                    TokenKind::FloatLit { .. } => {
                        let tok = self.bump();
                        match tok.kind {
                            TokenKind::FloatLit { raw } => self.pattern(
                                PatternKind::Literal(PatLiteral::Float { raw, negated: true }),
                                start.merge_or_self(tok.span),
                            ),
                            _ => self.pattern(PatternKind::Error, start.merge_or_self(tok.span)),
                        }
                    }
                    other => {
                        let found = other.describe();
                        let span = self.cur_span();
                        bag.emit(
                            Diagnostic::error(format!(
                                "expected numeric literal after `-` in pattern, found {found}"
                            ))
                            .with_code("E0104")
                            .with_primary_label(span, "expected number"),
                        );
                        self.pattern(PatternKind::Error, start.merge_or_self(span))
                    }
                }
            }

            // Leading-dot enum case pattern: `.ok(.some(user))`, `.absent`, `.stale(_, _)`
            TokenKind::Dot => {
                self.bump();
                let Some(case_name) = self.expect_ident(bag) else {
                    return self.pattern(PatternKind::Error, start);
                };
                let (args, end) = self.parse_optional_pattern_args(in_let, case_name.span, bag);
                self.pattern(
                    PatternKind::EnumCase {
                        path: None,
                        case_name,
                        args,
                        has_leading_let: false,
                    },
                    start.merge_or_self(end),
                )
            }

            // Tuple pattern `(a, b)` or `(name, _)`
            TokenKind::LParen => {
                self.bump();
                let (elems, end) =
                    self.finish_list(bag, |this, bag| this.parse_pattern_with_let(in_let, bag));
                self.pattern(PatternKind::Tuple(elems), start.merge_or_self(end))
            }

            // Identifier binding `x` OR qualified enum case `Lookup.found(value)`
            TokenKind::Ident(_) => {
                let Some(first_name) = self.eat_ident() else {
                    return self.pattern(PatternKind::Error, start);
                };

                if self.at(&TokenKind::Dot) {
                    let mut segments = vec![first_name];
                    while self.eat(&TokenKind::Dot).is_some() {
                        if let Some(seg) = self.expect_ident(bag) {
                            segments.push(seg);
                        } else {
                            break;
                        }
                    }
                    if segments.len() < 2 {
                        let end = segments.last().map_or(start, |s| s.span);
                        return self.pattern(PatternKind::Error, start.merge_or_self(end));
                    }
                    let Some(case_name) = segments.pop() else {
                        return self.pattern(PatternKind::Error, start);
                    };
                    let path_span = match (segments.first(), segments.last()) {
                        (Some(first), Some(last)) => first.span.merge_or_self(last.span),
                        _ => start,
                    };
                    let path = Path {
                        segments,
                        span: path_span,
                    };
                    let (args, end) = self.parse_optional_pattern_args(in_let, case_name.span, bag);
                    self.pattern(
                        PatternKind::EnumCase {
                            path: Some(path),
                            case_name,
                            args,
                            has_leading_let: false,
                        },
                        start.merge_or_self(end),
                    )
                } else {
                    let span = first_name.span;
                    self.pattern(
                        PatternKind::Binding {
                            name: first_name,
                            is_let: in_let,
                        },
                        span,
                    )
                }
            }

            other => {
                let found = other.describe();
                bag.emit(
                    Diagnostic::error(format!("expected pattern, found {found}"))
                        .with_code("E0104")
                        .with_primary_label(start, "expected a pattern"),
                );
                self.pattern(PatternKind::Error, start)
            }
        }
    }

    fn parse_optional_pattern_args(
        &mut self,
        in_let: bool,
        fallback_end: finch_diagnostics::Span,
        bag: &mut DiagnosticBag,
    ) -> (Vec<Pattern>, finch_diagnostics::Span) {
        if !self.at(&TokenKind::LParen) {
            return (Vec::new(), fallback_end);
        }
        self.bump(); // '('
        self.finish_list(bag, |this, bag| this.parse_pattern_with_let(in_let, bag))
    }
}
