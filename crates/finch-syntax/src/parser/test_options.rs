//! The options in `@Test(arguments: [...], limit: .minutes(5), sharing: "x")`.
//! The runner needs them before the test starts, so they are literals.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ast::{Expr, ExprKind, Ident, TestOptions};
use crate::lexer::token::TokenKind;

use super::Parser;

/// What stands in the parentheses.
#[derive(Default)]
pub(super) struct WrittenOptions {
    /// One expression for each case.
    pub rows: Vec<Expr>,
    pub options: TestOptions,
}

/// A longer one has no use, and one of zero stops every test.
const LONGEST_LIMIT_MS: u128 = 24 * 60 * 60 * 1000;

impl Parser<'_> {
    /// Read the options up to and including the closing parenthesis.
    pub(super) fn parse_test_options(&mut self, bag: &mut DiagnosticBag) -> (WrittenOptions, Span) {
        let mut written = WrittenOptions::default();
        let mut seen: Vec<Ident> = Vec::new();
        let mut end = self.cur_span();
        self.grouping_depth += 1;
        while let Some(label) = self.expect_ident(bag) {
            self.expect(&TokenKind::Colon, bag);
            let value = self.parse_expr(bag);
            end = value.span;
            if let Some(first) = seen.iter().find(|first| first.name == label.name) {
                bag.emit(
                    option_error(format!("`{}` is given twice", label.name))
                        .with_primary_label(label.span, "remove this one")
                        .with_secondary_label(first.span, "first given here"),
                );
            } else {
                written.read(&label, value, bag);
                seen.push(label);
            }
            if self.eat(&TokenKind::Comma).is_none() || self.cur_kind() == &TokenKind::RParen {
                break;
            }
        }
        let place = |name| seen.iter().find(|label| label.name == name);
        if written.options.alone
            && written.options.sharing.is_some()
            && let (Some(alone), Some(sharing)) = (place("alone"), place("sharing"))
        {
            bag.emit(
                option_error("`alone: true` already keeps every other case away")
                    .with_primary_label(sharing.span, "so this adds nothing")
                    .with_secondary_label(alone.span, "no other case runs beside this one")
                    .with_help(
                        "keep `alone: true` if the case measures real time, and otherwise keep `sharing:`",
                    ),
            );
        }
        let end = self.expect(&TokenKind::RParen, bag).unwrap_or(end);
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        (written, end)
    }
}

impl WrittenOptions {
    fn read(&mut self, label: &Ident, value: Expr, bag: &mut DiagnosticBag) {
        let span = value.span;
        let refused = match (label.name.as_str(), value.kind) {
            ("arguments", ExprKind::ArrayLit(rows)) if !rows.is_empty() => {
                self.rows = rows;
                return;
            }
            ("arguments", _) => option_error("test arguments require a nonempty array literal")
                .with_primary_label(span, "provide one element per test case"),
            ("alone", ExprKind::BoolLit(alone)) => {
                self.options.alone = alone;
                return;
            }
            ("alone", _) => option_error("`alone` is `true` or `false`")
                .with_primary_label(span, "the runner reads this before the test starts"),
            ("sharing", ExprKind::StringLit(name)) if !name.trim().is_empty() => {
                self.options.sharing = Some(name);
                return;
            }
            ("sharing", _) => option_error("`sharing` is a text that is not empty")
                .with_primary_label(span, "the runner reads this before the test starts")
                .with_help("name what the cases share, as in `sharing: \"postgres\"`"),
            ("limit", value) => match limit(&value) {
                Some(limit) => {
                    self.options.limit_ms = limit;
                    return;
                }
                None => option_error("a limit is between 1 millisecond and 24 hours")
                    .with_primary_label(span, "the runner reads this before the test starts")
                    .with_help("write a number, as in `.seconds(90)` or `.minutes(5)`"),
            },
            _ => option_error("unknown test option").with_primary_label(
                label.span,
                "expected `arguments:`, `limit:`, `sharing:` or `alone:`",
            ),
        };
        bag.emit(refused);
    }
}

fn option_error(message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(message.into()).with_code("E0122")
}

/// `.seconds(90)` and the other units of `time.Duration`, in milliseconds.
fn limit(value: &ExprKind) -> Option<u64> {
    let ExprKind::Call { callee, args, .. } = value else {
        return None;
    };
    let ExprKind::ImplicitMember(unit) = &callee.kind else {
        return None;
    };
    let [number] = args.as_slice() else {
        return None;
    };
    let ExprKind::IntLit { value, .. } = number.value.kind else {
        return None;
    };
    let unit = match unit.name.as_str() {
        "milliseconds" => 1,
        "seconds" => 1000,
        "minutes" => 60 * 1000,
        "hours" => 60 * 60 * 1000,
        _ => return None,
    };
    let limit = value.checked_mul(unit)?;
    if number.label.is_some() || !(1..=LONGEST_LIMIT_MS).contains(&limit) {
        return None;
    }
    u64::try_from(limit).ok()
}
