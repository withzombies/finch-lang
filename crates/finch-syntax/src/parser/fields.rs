//! Parse literal formatting flags independently of the field's Finch expression.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use super::Parser;
use crate::ast::{Expr, ExprKind, FormatConversion, FormatField, FormatSpec};
use crate::lexer::token::{IntBase, TokenKind};

impl Parser<'_> {
    pub(super) fn parse_format_field(&mut self, bag: &mut DiagnosticBag) -> FormatField<Expr> {
        let start = self.bump().span;
        let value = self.field_expression(bag);
        let label = self.eat(&TokenKind::Eq).map(|_| {
            let span = Span::new(start.file, start.end, self.cur_span().start);
            (self.source_slice(span).to_owned(), span)
        });
        let conversion = if let TokenKind::FormatConversion(code) = *self.cur_kind() {
            let span = self.bump().span;
            match code {
                'r' => Some((FormatConversion::Debug, span)),
                's' => Some((FormatConversion::Display, span)),
                _ => {
                    bag.emit(
                        Diagnostic::error(format!("unknown f-string conversion `!{code}`"))
                            .with_code("E0114")
                            .with_primary_label(span, "use `!r` for Debug or `!s` for Display"),
                    );
                    None
                }
            }
        } else {
            None
        };
        let mut spec = FormatSpec {
            colon: self.eat(&TokenKind::Colon),
            ..FormatSpec::default()
        };
        let mut width = None;
        let mut precision = None;
        if spec.colon.is_some() {
            if let TokenKind::FormatAtom(fill) = self.cur_kind()
                && matches!(&self.peek_nth(1).kind, TokenKind::FormatAtom(align)
                    if matches!(align.as_str(), "<" | ">" | "^" | "="))
            {
                let fill = fill.clone();
                let span = self.bump().span;
                if matches!(fill.as_str(), "{" | "}") {
                    bag.emit(
                        Diagnostic::error("invalid f-string fill character")
                            .with_code("E0114")
                            .with_primary_label(span, "choose a grapheme other than a brace"),
                    );
                }
                spec.fill = Some((fill, span));
            }
            spec.align = self.format_flag("<>^=");
            spec.sign = self.format_flag("+- ");
            spec.alternate = self.format_flag("#").map(|(_, span)| span);
            spec.zero = self.format_flag("0").map(|(_, span)| span);
            width = self.format_dimension(bag);
            spec.group = self.format_flag(",_");
            spec.decimal_point = self.format_flag(".").map(|(_, span)| span);
            if let Some(dot) = spec.decimal_point {
                precision = self.format_dimension(bag);
                if precision.is_none() {
                    bag.emit(
                        Diagnostic::error("missing precision in f-string")
                            .with_code("E0114")
                            .with_primary_label(dot, "write digits or `{expression}` after `.`"),
                    );
                }
            }
            // Type checking can suggest the valid presentation codes for the value.
            if let TokenKind::FormatAtom(atom) = self.cur_kind()
                && atom.len() == 1
                && let Some(code) = atom.chars().next()
            {
                spec.kind = Some((code, self.bump().span));
            }
        }
        if !self.at(&TokenKind::FieldEnd) {
            bag.emit(
                Diagnostic::error("invalid f-string field")
                    .with_code("E0114")
                    .with_primary_label(self.cur_span(), "expected the closing `}` here"),
            );
            while !matches!(
                self.cur_kind(),
                TokenKind::FieldEnd | TokenKind::StringEnd | TokenKind::Eof
            ) {
                self.bump();
            }
        }
        let end = self
            .eat(&TokenKind::FieldEnd)
            .unwrap_or_else(|| self.cur_span());
        FormatField {
            span: start.merge_or_self(end),
            value,
            label,
            conversion,
            spec,
            width,
            precision,
        }
    }

    fn field_expression(&mut self, bag: &mut DiagnosticBag) -> Expr {
        if matches!(
            self.cur_kind(),
            TokenKind::FieldEnd | TokenKind::DimensionEnd | TokenKind::Colon | TokenKind::Eq
        ) {
            let span = self.cur_span();
            bag.emit(
                Diagnostic::error("empty f-string expression")
                    .with_code("E0114")
                    .with_primary_label(span, "expected a value before this token")
                    .with_help("use `{{` and `}}` to write literal braces"),
            );
            Expr {
                id: self.next_id(),
                span,
                kind: ExprKind::Error,
            }
        } else {
            self.parse_expr(bag)
        }
    }

    fn format_flag(&mut self, allowed: &str) -> Option<(char, Span)> {
        let TokenKind::FormatAtom(atom) = self.cur_kind() else {
            return None;
        };
        if atom.len() != 1 || !allowed.contains(atom) {
            return None;
        }
        Some((atom.chars().next()?, self.bump().span))
    }

    fn format_dimension(&mut self, bag: &mut DiagnosticBag) -> Option<Expr> {
        if self.eat(&TokenKind::DimensionStart).is_some() {
            let expr = self.field_expression(bag);
            if !self.at(&TokenKind::DimensionEnd) {
                bag.emit(
                    Diagnostic::error("invalid dynamic width or precision")
                        .with_code("E0114")
                        .with_primary_label(
                            self.cur_span(),
                            "expected `}` after the Int expression",
                        )
                        .with_help(
                            "nested width and precision expressions cannot have their own format",
                        ),
                );
                while !matches!(
                    self.cur_kind(),
                    TokenKind::DimensionEnd
                        | TokenKind::FieldEnd
                        | TokenKind::StringEnd
                        | TokenKind::Eof
                ) {
                    self.bump();
                }
            }
            self.eat(&TokenKind::DimensionEnd);
            return Some(expr);
        }
        let (digit, mut span) = self.format_flag("0123456789")?;
        let mut raw = digit.to_string();
        while let Some((digit, next)) = self.format_flag("0123456789") {
            raw.push(digit);
            span = span.merge_or_self(next);
        }
        let value = raw.parse::<i64>().unwrap_or_else(|_| {
            bag.emit(
                Diagnostic::error("f-string width or precision exceeds Int.max")
                    .with_code("E0114")
                    .with_primary_label(span, "use a smaller nonnegative Int"),
            );
            0
        });
        Some(Expr {
            id: self.next_id(),
            kind: ExprKind::IntLit {
                raw,
                value: value as u128,
                base: IntBase::Decimal,
            },
            span,
        })
    }
}
