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
        Pattern {
            id: self.next_id(),
            kind: PatternKind::Or(alts),
            span: start.merge_or_self(end),
        }
    }

    fn parse_single_pattern(&mut self, in_let: bool, bag: &mut DiagnosticBag) -> Pattern {
        let Some(parent) = self.enter(bag) else {
            return Pattern {
                id: self.next_id(),
                kind: PatternKind::Error,
                span: self.cur_span(),
            };
        };
        let result = self.parse_single_pattern_inner(in_let, bag);
        self.leave(parent);
        result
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

        match self.cur_kind().clone() {
            // Wildcard `_`
            TokenKind::Kw(Keyword::Underscore) => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Wildcard,
                    span,
                }
            }

            // Boolean / nil / string / numeric literals
            TokenKind::Kw(Keyword::True) => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::Bool(true)),
                    span,
                }
            }
            TokenKind::Kw(Keyword::False) => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::Bool(false)),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Nil) => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::Nil),
                    span,
                }
            }
            TokenKind::StringLit(s) => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::String(s)),
                    span,
                }
            }
            TokenKind::IntLit { raw, value, base } => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::Int {
                        raw,
                        value,
                        base,
                        negated: false,
                    }),
                    span,
                }
            }
            TokenKind::FloatLit { raw } => {
                let span = self.bump().span;
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Literal(PatLiteral::Float {
                        raw,
                        negated: false,
                    }),
                    span,
                }
            }
            TokenKind::Minus => {
                self.bump();
                match self.cur_kind().clone() {
                    TokenKind::IntLit { raw, value, base } => {
                        let end = self.bump().span;
                        Pattern {
                            id: self.next_id(),
                            kind: PatternKind::Literal(PatLiteral::Int {
                                raw,
                                value,
                                base,
                                negated: true,
                            }),
                            span: start.merge_or_self(end),
                        }
                    }
                    TokenKind::FloatLit { raw } => {
                        let end = self.bump().span;
                        Pattern {
                            id: self.next_id(),
                            kind: PatternKind::Literal(PatLiteral::Float { raw, negated: true }),
                            span: start.merge_or_self(end),
                        }
                    }
                    other => {
                        let span = self.cur_span();
                        bag.emit(
                            Diagnostic::error(format!(
                                "expected numeric literal after `-` in pattern, found {}",
                                other.describe()
                            ))
                            .with_code("E0104")
                            .with_primary_label(span, "expected number"),
                        );
                        Pattern {
                            id: self.next_id(),
                            kind: PatternKind::Error,
                            span: start.merge_or_self(span),
                        }
                    }
                }
            }

            // Leading-dot enum case pattern: `.ok(.some(user))`, `.absent`, `.stale(_, _)`
            TokenKind::Dot => {
                self.bump();
                let Some(case_name) = self.expect_ident(bag) else {
                    return Pattern {
                        id: self.next_id(),
                        kind: PatternKind::Error,
                        span: start,
                    };
                };
                let (args, end) = self.parse_optional_pattern_args(in_let, case_name.span, bag);
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::EnumCase {
                        path: None,
                        case_name,
                        args,
                        has_leading_let: false,
                    },
                    span: start.merge_or_self(end),
                }
            }

            // Tuple pattern `(a, b)` or `(name, _)`
            TokenKind::LParen => {
                self.bump();
                self.grouping_depth += 1;
                let mut elems = Vec::new();
                if !self.at(&TokenKind::RParen) && !self.at_eof() {
                    loop {
                        elems.push(self.parse_pattern_with_let(in_let, bag));
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                        if self.at(&TokenKind::RParen) {
                            break;
                        }
                    }
                }
                let end = self
                    .expect(&TokenKind::RParen, bag)
                    .unwrap_or_else(|| self.cur_span());
                self.grouping_depth = self.grouping_depth.saturating_sub(1);
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Tuple(elems),
                    span: start.merge_or_self(end),
                }
            }

            // Identifier binding `x` OR qualified enum case `Lookup.found(value)`
            TokenKind::Ident(_) => {
                let Some(first_name) = self.eat_ident() else {
                    return Pattern {
                        id: self.next_id(),
                        kind: PatternKind::Error,
                        span: start,
                    };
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
                        return Pattern {
                            id: self.next_id(),
                            kind: PatternKind::Error,
                            span: start.merge_or_self(end),
                        };
                    }
                    let Some(case_name) = segments.pop() else {
                        return Pattern {
                            id: self.next_id(),
                            kind: PatternKind::Error,
                            span: start,
                        };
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
                    Pattern {
                        id: self.next_id(),
                        kind: PatternKind::EnumCase {
                            path: Some(path),
                            case_name,
                            args,
                            has_leading_let: false,
                        },
                        span: start.merge_or_self(end),
                    }
                } else {
                    let span = first_name.span;
                    Pattern {
                        id: self.next_id(),
                        kind: PatternKind::Binding {
                            name: first_name,
                            is_let: in_let,
                        },
                        span,
                    }
                }
            }

            other => {
                bag.emit(
                    Diagnostic::error(format!("expected pattern, found {}", other.describe()))
                        .with_code("E0104")
                        .with_primary_label(start, "expected a pattern"),
                );
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Error,
                    span: start,
                }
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
        self.grouping_depth += 1;
        let mut args = Vec::new();
        if !self.at(&TokenKind::RParen) && !self.at_eof() {
            loop {
                args.push(self.parse_pattern_with_let(in_let, bag));
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                if self.at(&TokenKind::RParen) {
                    break;
                }
            }
        }
        let end = self
            .expect(&TokenKind::RParen, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        (args, end)
    }
}
