//! `let` in a condition opens one optional. It takes what a `let` statement
//! takes: a name, or a tuple of names, `_` and further tuples. A pattern that
//! can fail on its own needs `case let`, so that every test is visible.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use super::Parser;
use crate::ast::{Ident, IfCondition, Pattern, PatternKind, TypeExpr};
use crate::lexer::token::{Keyword, TokenKind};

/// Why a pattern after `let` is refused, with its place.
struct Refusal {
    span: Span,
    message: &'static str,
    label: &'static str,
    help: String,
}

impl Refusal {
    fn emit(self, bag: &mut DiagnosticBag) {
        bag.emit(
            Diagnostic::error(self.message)
                .with_code(codes::E0100)
                .with_primary_label(self.span, self.label)
                .with_help(self.help),
        );
    }
}

/// The first part of a pattern that tests a value and does not only name it.
fn test_in(pattern: &Pattern) -> Option<&Pattern> {
    match &pattern.kind {
        PatternKind::Wildcard | PatternKind::Binding { .. } | PatternKind::Error => None,
        PatternKind::Tuple(parts) => parts.iter().find_map(test_in),
        PatternKind::Literal(_) | PatternKind::EnumCase { .. } | PatternKind::Or(_) => {
            Some(pattern)
        }
    }
}

fn refusal(pattern: &Pattern, ty: Option<&TypeExpr>, has_value: bool) -> Option<Refusal> {
    let refuse = |span, message, label, help: &str| {
        Some(Refusal {
            span,
            message,
            label,
            help: help.to_string(),
        })
    };
    match &pattern.kind {
        PatternKind::Wildcard => refuse(
            pattern.span,
            "`let _` in a condition names nothing",
            "this only asks whether there is a value",
            "write `value != nil`",
        ),
        // `if let user.name` reads like a case, but only lacks a name.
        PatternKind::EnumCase {
            path: Some(path),
            case_name,
            args,
            ..
        } if !has_value && args.is_empty() => Some(Refusal {
            span: pattern.span,
            message: "`let` without `=` needs the name of a variable",
            label: "this is not a single name",
            help: format!(
                "write `let {} = {}.{}`",
                case_name.name,
                path.dotted(),
                case_name.name
            ),
        }),
        PatternKind::EnumCase { .. } => refuse(
            pattern.span,
            "an enum case in a condition needs `case let`",
            "`let` takes only names",
            "write `case let .ok(item) = value`",
        ),
        PatternKind::Tuple(_) => {
            if let Some(part) = test_in(pattern) {
                refuse(
                    part.span,
                    "a pattern that tests a value needs `case let`",
                    "`let` takes only names, `_` and tuples of them",
                    "write `case let .some((1, name)) = value`, or give this part a name",
                )
            } else if !has_value {
                refuse(
                    ty.map_or(pattern.span, |ty| pattern.span.merge_or_self(ty.span)),
                    "a tuple in a condition needs a value",
                    "expected `=` and an optional tuple",
                    "write `let (a, b) = value`",
                )
            } else {
                None
            }
        }
        PatternKind::Binding { .. }
        | PatternKind::Literal(_)
        | PatternKind::Or(_)
        | PatternKind::Error => None,
    }
}

impl Parser<'_> {
    /// Parse what follows `let` in a condition. A refused pattern still
    /// binds its names, so the body gives no further errors.
    pub(super) fn parse_let_condition(
        &mut self,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> Option<IfCondition> {
        let pattern = match self.cur_kind() {
            TokenKind::LParen | TokenKind::Dot | TokenKind::Kw(Keyword::Underscore) => {
                self.parse_pattern_with_let(true, bag)
            }
            _ if matches!(self.peek_nth(1).kind, TokenKind::Dot) => {
                self.parse_pattern_with_let(true, bag)
            }
            _ => {
                let name = self.expect_ident(bag)?;
                if self.at(&TokenKind::LParen) {
                    self.refuse_struct_pattern(&name, bag)
                } else {
                    let span = name.span;
                    self.pattern(PatternKind::Binding { name, is_let: true }, span)
                }
            }
        };
        let ty = self.eat(&TokenKind::Colon).map(|_| self.parse_type(bag));
        let value = self
            .eat(&TokenKind::Eq)
            .map(|_| self.parse_expr_no_trailing_closure(bag));
        let refused = refusal(&pattern, ty.as_ref(), value.is_some());
        let is_refused = refused.is_some();
        if let Some(refused) = refused {
            refused.emit(bag);
        }
        let end = value
            .as_ref()
            .map(|v| v.span)
            .or_else(|| ty.as_ref().map(|t| t.span))
            .unwrap_or(pattern.span);
        let span = start.merge_or_self(end);
        // `if let .ok(a) = value` was meant as a case of the value itself.
        // Every other pattern is applied to the content of the optional.
        Some(match (pattern.kind, value) {
            (kind @ PatternKind::EnumCase { .. }, Some(value)) if is_refused => IfCondition::Case {
                pattern: Pattern {
                    id: pattern.id,
                    kind,
                    span: pattern.span,
                },
                value,
                span,
            },
            (kind, value) => IfCondition::Let {
                pattern: Pattern {
                    id: pattern.id,
                    kind,
                    span: pattern.span,
                },
                ty,
                value,
                span,
            },
        })
    }

    /// `if let Point(x: a) = point`. Skip the parentheses and go on.
    fn refuse_struct_pattern(&mut self, name: &Ident, bag: &mut DiagnosticBag) -> Pattern {
        let mut depth = 0usize;
        let mut end = name.span;
        while !self.at_eof() {
            match self.cur_kind() {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            end = self.bump().span;
            if depth == 0 {
                break;
            }
        }
        let span = name.span.merge_or_self(end);
        bag.emit(
            Diagnostic::error("Finch has no struct patterns")
                .with_code(codes::E0100)
                .with_primary_label(span, "`let` takes only names, `_` and tuples of them")
                .with_help("give the value a name and read its fields"),
        );
        self.pattern(PatternKind::Error, span)
    }
}
