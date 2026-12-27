//! A value where an optional is expected is an error. This module finds the
//! edit that puts `.some(` and `)` around it, for `finch lint --fix` and the
//! editor. It never decides between two meanings: a value that is an optional
//! already, and any other pair of types, gets an explanation and no edit.

use finch_diagnostics::{Diagnostic, Span, Suggestion, TextEdit};
use finch_syntax::ast::{BinaryOp, CallArg, Expr, ExprKind, Ident, OptionalMember};

use super::{FnChecker, HirBlock, HirExpr, HirExprKind, Ty};
use crate::hints::{self, WithHint};

/// What starts a value on the last line of a block. After another statement
/// a leading dot would continue that statement.
#[derive(Clone, Copy)]
enum LastLine {
    /// The block belongs to a function or closure.
    Returns,
    /// The block belongs to an `if` or `match` whose value something reads.
    Yields,
}

impl LastLine {
    fn opening(self) -> &'static str {
        match self {
            Self::Returns => "return .some(",
            Self::Yields => "Optional.some(",
        }
    }
}

pub(super) const INLINE: &str = ".some(";

pub(super) fn around(span: Span, opening: &str) -> [TextEdit; 2] {
    let insert = |start, end, text: &str| TextEdit {
        span: Span::new(span.file, start, end),
        text: text.to_string(),
    };
    [
        insert(span.start, span.start, opening),
        insert(span.end, span.end, ")"),
    ]
}

/// The payload that a function type lacks to return `T?` in place of `T`.
fn wrapped_result(expected: &Ty, actual: &Ty) -> Option<Ty> {
    let (Ty::Fn { ret, .. }, Ty::Fn { ret: found, .. }) = (expected, actual) else {
        return None;
    };
    let Ty::Optional(payload) = ret.as_ref() else {
        return None;
    };
    let mut same = actual.clone();
    if let Ty::Fn { ret, .. } = &mut same {
        **ret = Ty::optional((**found).clone());
    }
    (payload == found && same == *expected).then(|| (**payload).clone())
}

impl FnChecker<'_> {
    pub(super) fn check_fits(&mut self, expected: &Ty, value: &HirExpr, span: Span, context: &str) {
        if !self.is_assignable(expected, &value.ty) {
            if let Some(repair) = self.made_from(expected, value) {
                let (error, detail) = self.mismatch(expected, &value.ty, "", context);
                let error = error.with_primary_label(span, detail);
                self.bag.emit(error.with_suggestion(repair));
                return;
            }
            let edits = self.wrapping_edits(expected, value);
            self.check_assignable_or(expected, &value.ty, span, context, edits);
        }
    }

    /// The last expression of a function body.
    pub(super) fn check_body_fits(&mut self, expected: &Ty, body: &HirBlock) {
        if let Some(tail) = &body.tail_expr
            && !self.is_assignable(expected, &tail.ty)
        {
            if self.made_from(expected, tail).is_some() {
                return self.check_fits(expected, tail, tail.span, "return value");
            }
            let expected = self.where_env.normalize(self.ctx, expected);
            let edits = match &expected {
                Ty::Optional(payload) => self.complete_edits(payload, |this, edits| {
                    this.wrap_block(payload, body, LastLine::Returns, edits)
                }),
                _ => self.wrapping_edits(&expected, tail),
            };
            self.check_assignable_or(&expected, &tail.ty, tail.span, "return value", edits);
        }
    }

    /// `f { ... }` has no parentheses that could take a `.some(...)`.
    pub(super) fn check_argument_fits(
        &mut self,
        expected: &Ty,
        value: &HirExpr,
        arg: &CallArg,
        context: &str,
    ) {
        if arg.is_trailing_closure && matches!(expected, Ty::Optional(_)) {
            self.check_assignable(expected, &value.ty, arg.span, context);
        } else {
            self.check_fits(expected, value, arg.span, context);
        }
    }

    /// Keep the edits only if they cover the whole value. An optional inside
    /// an optional has two readings, so it never gets one.
    fn complete_edits(
        &self,
        payload: &Ty,
        collect: impl FnOnce(&Self, &mut Vec<TextEdit>) -> bool,
    ) -> Vec<TextEdit> {
        let mut edits = Vec::new();
        if matches!(payload, Ty::Optional(_)) || !collect(self, &mut edits) {
            edits.clear();
        }
        edits
    }

    fn wrapping_edits(&self, expected: &Ty, value: &HirExpr) -> Vec<TextEdit> {
        let expected = self.where_env.normalize(self.ctx, expected);
        if let Ty::Optional(payload) = &expected {
            return self.complete_edits(payload, |this, edits| {
                this.wrap_value(payload, value, INLINE, LastLine::Yields, edits)
            });
        }
        // `(1, "a")` for `(Int?, String?)`. Every other part must fit as it is.
        if let (Ty::Tuple(wanted), HirExprKind::Tuple(parts)) = (&expected, &value.kind)
            && wanted.len() == parts.len()
        {
            let mut edits = Vec::new();
            for (field, part) in wanted.iter().zip(parts) {
                if self.is_assignable(&field.ty, &part.ty) {
                    continue;
                }
                let inner = self.wrapping_edits(&field.ty, part);
                if inner.is_empty() {
                    return inner;
                }
                edits.extend(inner);
            }
            return edits;
        }
        // The result of a closure that stands here itself.
        let actual = self.where_env.normalize(self.ctx, &value.ty);
        if let HirExprKind::Closure { body, .. } = &value.kind
            && let Some(payload) = wrapped_result(&expected, &actual)
        {
            return self.complete_edits(&payload, |this, edits| {
                this.wrap_block(&payload, body, LastLine::Returns, edits)
            });
        }
        Vec::new()
    }

    fn wrap_block(
        &self,
        payload: &Ty,
        block: &HirBlock,
        last: LastLine,
        edits: &mut Vec<TextEdit>,
    ) -> bool {
        let Some(tail) = &block.tail_expr else {
            return block.ty.is_never();
        };
        let opening = if block.stmts.is_empty() {
            INLINE
        } else {
            last.opening()
        };
        self.wrap_value(payload, tail, opening, last, edits)
    }

    /// Wrap each branch by itself. The edit counts only if every branch that
    /// gives a value has exactly the payload's type or is an optional.
    fn wrap_value(
        &self,
        payload: &Ty,
        value: &HirExpr,
        opening: &str,
        last: LastLine,
        edits: &mut Vec<TextEdit>,
    ) -> bool {
        let ty = self.where_env.normalize(self.ctx, &value.ty);
        if ty.is_never() {
            return true;
        }
        match &value.kind {
            HirExprKind::Block(block) => return self.wrap_block(payload, block, last, edits),
            HirExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            } => {
                return self.wrap_block(payload, then_branch, last, edits)
                    && self.wrap_value(payload, other, INLINE, last, edits);
            }
            HirExprKind::Match { arms, .. } => {
                return arms
                    .iter()
                    .all(|arm| self.wrap_value(payload, &arm.body, INLINE, last, edits));
            }
            _ => {}
        }
        if matches!(&ty, Ty::Optional(held) if **held == *payload) {
            return true;
        }
        let fits = match (&value.kind, payload) {
            _ if value.span.is_dummy() => false,
            // `5` is an `Int` only because nothing said otherwise.
            (HirExprKind::IntLit { value, .. }, Ty::Int(kind)) => kind
                .literal_value(value.unsigned_abs(), *value < 0)
                .is_some(),
            (HirExprKind::Move { .. } | HirExprKind::Error, _) => false,
            _ => self.where_env.are_equal(self.ctx, payload, &ty),
        };
        if fits {
            edits.extend(around(value.span, opening));
        }
        fits
    }

    /// `.left` where `Side?` is expected. Offer the case only if the payload
    /// has it. `some` and `none` belong to the optional itself.
    pub(super) fn wrap_case(&self, expected: &Ty, case: &Ident, span: Span) -> Option<Suggestion> {
        let expected = self.where_env.normalize(self.ctx, expected);
        self.payload_has_case(&expected, case).then(|| {
            Suggestion::safe_fix(
                format!(
                    "write `.some(.{})`. `finch lint --fix` can do it",
                    case.name
                ),
                around(span, ".some(").to_vec(),
            )
        })
    }

    fn payload_has_case(&self, optional: &Ty, case: &Ident) -> bool {
        let Ty::Optional(payload) = optional else {
            return false;
        };
        !matches!(case.name.as_str(), "some" | "none")
            && !matches!(**payload, Ty::Optional(_))
            && self.resolve_enum_case(payload, &case.name).is_some()
    }

    /// `x == 3` for an `Int?`. Whoever decides something about an optional
    /// should open it first, so explain that and offer no edit. Return true
    /// if an error was reported.
    pub(super) fn refuse_optional_operand(
        &mut self,
        op: BinaryOp,
        (left, left_ty): (&Expr, &Ty),
        (right, right_ty): (&Expr, &Ty),
    ) -> bool {
        let left_ty = self.where_env.normalize(self.ctx, left_ty);
        let right_ty = self.where_env.normalize(self.ctx, right_ty);
        let holds = |optional: &Ty, value: &Ty, literal: &Expr| {
            matches!(optional, Ty::Optional(payload) if **payload == *value
                || matches!((&**payload, &literal.kind), (Ty::Int(_), ExprKind::IntLit { .. })))
        };
        let help = if holds(&left_ty, &right_ty, right) {
            unwrap_first(op, left, right)
        } else if holds(&right_ty, &left_ty, left) {
            unwrap_first(op, right, left)
        } else {
            return false;
        };
        self.refuse_operand(&left_ty, &right_ty, right.span, help);
        true
    }

    fn refuse_operand(&mut self, left: &Ty, right: &Ty, span: Span, help: String) {
        let detail = format!(
            "expected `{}`, found `{}`",
            self.ctx.display_ty(left),
            self.ctx.display_ty(right)
        );
        self.bag.emit(
            Diagnostic::error(format!("type mismatch in comparison operand: {detail}"))
                .with_code("E0371")
                .with_primary_label(span, detail)
                .with_help(help),
        );
    }

    /// `side == .left` for a `Side?`. The dot is looked up in the optional.
    pub(super) fn refuse_optional_case(
        &mut self,
        op: BinaryOp,
        (left, left_ty): (&Expr, &Ty),
        right: &Expr,
    ) -> bool {
        let case = match &right.kind {
            ExprKind::ImplicitMember(case) => case,
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::ImplicitMember(case) => case,
                _ => return false,
            },
            _ => return false,
        };
        let left_ty = self.where_env.normalize(self.ctx, left_ty);
        if !self.payload_has_case(&left_ty, case) {
            return false;
        }
        let shown = self.ctx.display_ty(&left_ty);
        self.bag.emit(
            Diagnostic::error(format!("type `{shown}` has no case `.{}`", case.name))
                .with_code("E0352")
                .with_primary_label(right.span, "unknown enum case")
                .with_help(unwrap_first(op, left, right)),
        );
        true
    }
}

/// The source of a short expression. `None` for anything longer.
fn spelling(expr: &Expr) -> Option<String> {
    Some(match &expr.kind {
        ExprKind::Ident(name) => name.name.clone(),
        ExprKind::SelfVal => "self".to_string(),
        ExprKind::IntLit { raw, .. } | ExprKind::FloatLit { raw } => raw.clone(),
        ExprKind::BoolLit(value) => value.to_string(),
        ExprKind::StringLit(text) if text.len() <= 24 && !text.contains(['"', '\\', '\n']) => {
            format!("\"{text}\"")
        }
        ExprKind::ImplicitMember(case) => format!(".{}", case.name),
        ExprKind::Grouped(inner) => spelling(inner)?,
        ExprKind::FieldAccess { receiver, field } => {
            format!("{}.{}", spelling(receiver)?, field.name)
        }
        ExprKind::OptionalChain {
            receiver,
            member: OptionalMember::Field(field),
        } => format!("{}?.{}", spelling(receiver)?, field.name),
        ExprKind::Index { receiver, index } => {
            format!("{}[{}]", spelling(receiver)?, spelling(index)?)
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } if type_args.is_empty() && args.is_empty() => format!("{}()", spelling(callee)?),
        _ => return None,
    })
}

/// A name for the content of an optional, taken from its last member.
fn content_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Grouped(inner) => content_name(inner),
        ExprKind::FieldAccess { field, .. }
        | ExprKind::OptionalChain {
            member: OptionalMember::Field(field),
            ..
        } => Some(&field.name),
        _ => None,
    }
}

fn unwrap_first(op: BinaryOp, optional: &Expr, value: &Expr) -> String {
    let op = if op == BinaryOp::Ne { "!=" } else { "==" };
    let wanted = spelling(value);
    let uses = |name: &str| {
        wanted.as_ref().is_none_or(|text| {
            text.split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == name)
        })
    };
    let wanted_text = wanted.as_deref().unwrap_or("...");
    if let ExprKind::Ident(name) = &optional.kind {
        let name = &name.name;
        return format!(
            "`{name}` may be `nil`. Unwrap it first: `guard let {name} else {{ ... }}`, `if let {name}, {name} {op} {wanted_text} {{ ... }}` or a `match`"
        );
    }
    let name = content_name(optional)
        .filter(|name| !uses(name))
        .unwrap_or("value");
    let source = spelling(optional);
    let what = source
        .as_ref()
        .map_or("this value".to_string(), |text| format!("`{text}`"));
    let source = source.as_deref().unwrap_or("...");
    format!(
        "{what} may be `nil`. Unwrap it first: `guard let {name} = {source} else {{ ... }}`, `if let {name} = {source}, {name} {op} {wanted_text} {{ ... }}` or a `match`"
    )
}

/// The help for `E0371` when one of the two types is an optional.
pub(super) fn explain(
    error: Diagnostic,
    expected: &Ty,
    payload: bool,
    optional: bool,
    edits: Vec<TextEdit>,
) -> Diagnostic {
    let nested = matches!(expected, Ty::Optional(held) if matches!(**held, Ty::Optional(_)));
    let hint = hints::wrapping(payload, optional, nested);
    if edits.is_empty() {
        return error.with_hint(hint);
    }
    let help = hint.unwrap_or(hints::WRAP);
    error.with_suggestion(Suggestion::safe_fix(
        format!("{help}. `finch lint --fix` can do it"),
        edits,
    ))
}
