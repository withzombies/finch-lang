//! The options in `@Test(arguments: [...], limit: .minutes(5), sharing: "x")` and
//! in `@Test(tries: 200)`.
//! The runner needs them before the test starts, so they are literals.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use crate::ast::{BinaryOp, Expr, ExprKind, Ident, NodeId, TestOptions, UnaryOp};
use crate::lexer::token::{IntBase, TokenKind};

use super::Parser;

/// What stands in the parentheses.
#[derive(Default)]
pub(super) struct WrittenOptions {
    pub rows: Vec<Row>,
    pub options: TestOptions,
}

/// The arguments of one case.
pub(super) struct Row {
    /// What the name of the case shows.
    pub label: String,
    pub value: Expr,
}

/// A longer one has no use, and one of zero stops every test.
const LONGEST_LIMIT_MS: u128 = 24 * 60 * 60 * 1000;
/// More than a machine has. A larger number is a mistake.
const LARGEST_MEMORY: u128 = 1 << 40;
/// Each case is compiled and gets a process.
const MOST_ROWS_OF_A_RANGE: i128 = 1000;
const MOST_TRIES: u128 = 1_000_000_000;

impl Parser<'_> {
    /// Read the options up to and including the closing parenthesis.
    pub(super) fn parse_test_options(&mut self, bag: &mut DiagnosticBag) -> (WrittenOptions, Span) {
        let mut written = WrittenOptions::default();
        let (_, end) = self.finish_brackets(&TokenKind::RParen, bag, |this, bag| {
            let mut seen: Vec<Ident> = Vec::new();
            while let Some(label) = this.expect_ident(bag) {
                this.expect(&TokenKind::Colon, bag);
                let value = this.parse_expr(bag);
                if let Some(first) = seen.iter().find(|first| first.name == label.name) {
                    bag.emit(
                        option_error(format!("`{}` is given twice", label.name))
                            .with_primary_label(label.span, "remove this one")
                            .with_secondary_label(first.span, "first given here"),
                    );
                } else {
                    this.read_test_option(&mut written, &label, value, bag);
                    seen.push(label);
                }
                if !this.eat_comma_before(&TokenKind::RParen) {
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
        });
        (written, end)
    }

    fn read_test_option(
        &self,
        written: &mut WrittenOptions,
        label: &Ident,
        value: Expr,
        bag: &mut DiagnosticBag,
    ) {
        let span = value.span;
        let refused = match (label.name.as_str(), value.kind) {
            ("arguments", ExprKind::ArrayLit(rows)) if !rows.is_empty() => {
                written.rows = rows
                    .into_iter()
                    .map(|value| Row {
                        label: self.row_label(value.span),
                        value,
                    })
                    .collect();
                return;
            }
            ("arguments", kind) => match rows_of_range(&kind, span) {
                Some(rows) => {
                    written.rows = rows;
                    return;
                }
                None => option_error(
                    "test arguments are a nonempty array literal or a range such as `1...24`",
                )
                .with_primary_label(
                    span,
                    format!(
                        "provide one element per test case, or both ends of 1 to {MOST_ROWS_OF_A_RANGE} numbers"
                    ),
                ),
            },
            ("alone", ExprKind::BoolLit(alone)) => {
                written.options.alone = alone;
                return;
            }
            ("alone", _) => option_error("`alone` is `true` or `false`")
                .with_primary_label(span, "the runner reads this before the test starts"),
            ("sharing", ExprKind::StringLit(name)) if !name.trim().is_empty() => {
                written.options.sharing = Some(name);
                return;
            }
            ("sharing", _) => option_error("`sharing` is a text that is not empty")
                .with_primary_label(span, "the runner reads this before the test starts")
                .with_help("name what the cases share, as in `sharing: \"postgres\"`"),
            ("tries", ExprKind::IntLit { value, .. }) if (1..=MOST_TRIES).contains(&value) => {
                written.options.tries = u64::try_from(value).ok();
                return;
            }
            ("tries", _) => option_error("`tries` is a number of at least 1")
                .with_primary_label(span, "the runner reads this before the test starts"),
            ("limit", value) => match limit(&value) {
                Some(limit) => {
                    written.options.limit_ms = limit;
                    return;
                }
                None => option_error("a limit is between 1 millisecond and 24 hours")
                    .with_primary_label(span, "the runner reads this before the test starts")
                    .with_help("write a number, as in `.seconds(90)` or `.minutes(5)`"),
            },
            ("memory", value) => match memory(&value) {
                Some(memory) => {
                    written.options.memory = Some(memory);
                    return;
                }
                None => option_error("a limit of memory is between 1 byte and 1024 GiB")
                    .with_primary_label(span, "the runner reads this before the test starts")
                    .with_help("write a number, as in `.mib(64)` or `.gib(2)`"),
            },
            _ => option_error("unknown test option").with_primary_label(
                label.span,
                "expected `arguments:`, `limit:`, `memory:`, `sharing:`, `alone:` or `tries:`",
            ),
        };
        bag.emit(refused);
    }

    /// The source of a row on one line.
    fn row_label(&self, span: Span) -> String {
        let source = self.source_slice(span).replace(['\n', '\r', '\t'], " ");
        let mut label: String = source.chars().take(100).collect();
        if label.len() < source.len() {
            label.push('…');
        }
        label
    }
}

/// One case for each number of `1...24` or `0..<8`.
fn rows_of_range(range: &ExprKind, span: Span) -> Option<Vec<Row>> {
    let ExprKind::Binary { op, lhs, rhs } = range else {
        return None;
    };
    let [first, mut end] = [int_literal(lhs)?, int_literal(rhs)?];
    match op {
        BinaryOp::RangeClosed => end += 1,
        BinaryOp::RangeHalfOpen => {}
        _ => return None,
    }
    if !(1..=MOST_ROWS_OF_A_RANGE).contains(&(end - first)) {
        return None;
    }
    let row = |number: i128| Row {
        label: number.to_string(),
        value: int_expr(number, span),
    };
    Some((first..end).map(row).collect())
}

fn int_literal(expr: &Expr) -> Option<i128> {
    match &expr.kind {
        ExprKind::IntLit { value, .. } => i64::try_from(*value).ok().map(i128::from),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => int_literal(operand).map(|number| -number),
        _ => None,
    }
}

/// The number as somebody would write it at `span`.
fn int_expr(number: i128, span: Span) -> Expr {
    let value = number.unsigned_abs();
    let expr = |kind| Expr {
        id: NodeId::DUMMY,
        span,
        kind,
    };
    let literal = expr(ExprKind::IntLit {
        raw: value.to_string(),
        value,
        base: IntBase::Decimal,
    });
    if number < 0 {
        expr(ExprKind::Unary {
            op: UnaryOp::Neg,
            operand: Box::new(literal),
        })
    } else {
        literal
    }
}

fn option_error(message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(message.into()).with_code(codes::E0122)
}

/// `.seconds(90)` and the other units of `time.Duration`, in milliseconds.
fn limit(value: &ExprKind) -> Option<u64> {
    let unit = |name: &str| match name {
        "milliseconds" => Some(1),
        "seconds" => Some(1000),
        "minutes" => Some(60 * 1000),
        "hours" => Some(60 * 60 * 1000),
        _ => None,
    };
    amount(value, unit, LONGEST_LIMIT_MS)
}

/// `.mib(64)` and the other units of `mem.ByteSize`, in bytes.
fn memory(value: &ExprKind) -> Option<u64> {
    let unit = |name: &str| match name {
        "bytes" => Some(1),
        "kib" => Some(1 << 10),
        "mib" => Some(1 << 20),
        "gib" => Some(1 << 30),
        _ => None,
    };
    amount(value, unit, LARGEST_MEMORY)
}

/// A literal number of units, as in `.seconds(90)`, from 1 to `most`.
fn amount(value: &ExprKind, unit: impl Fn(&str) -> Option<u128>, most: u128) -> Option<u64> {
    let ExprKind::Call { callee, args, .. } = value else {
        return None;
    };
    let ExprKind::ImplicitMember(name) = &callee.kind else {
        return None;
    };
    let [number] = args.as_slice() else {
        return None;
    };
    let ExprKind::IntLit { value, .. } = number.value.kind else {
        return None;
    };
    let amount = value.checked_mul(unit(&name.name)?)?;
    if number.label.is_some() || !(1..=most).contains(&amount) {
        return None;
    }
    u64::try_from(amount).ok()
}
