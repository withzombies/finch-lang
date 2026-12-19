//! F-string specifications are checked once, against the unconverted value.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{BinaryOp, UnaryOp};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{ConstValue, HirExpr, HirExprKind, HirFormatField};
use crate::traits::satisfies_trait;
use crate::{Ty, WellKnown};

fn constant_int(ctx: &SemaContext, expr: &HirExpr) -> Option<i128> {
    match &expr.kind {
        HirExprKind::IntLit { value, .. } => Some(*value),
        HirExprKind::ModuleLet(id) => match ctx.module_lets.get(id)?.const_val.as_ref()? {
            ConstValue::Int { value, .. } => Some(*value),
            _ => None,
        },
        HirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => constant_int(ctx, operand)?.checked_neg(),
        HirExprKind::Binary { op, lhs, rhs } => {
            let left = constant_int(ctx, lhs)?;
            let right = constant_int(ctx, rhs)?;
            match op {
                BinaryOp::Add => left.checked_add(right),
                BinaryOp::Sub => left.checked_sub(right),
                BinaryOp::Mul => left.checked_mul(right),
                BinaryOp::Div => left.checked_div(right),
                BinaryOp::Rem => left.checked_rem(right),
                _ => None,
            }
        }
        _ => None,
    }
}

fn report(bag: &mut DiagnosticBag, span: Span, message: impl Into<String>, suggestion: &str) {
    bag.emit(
        Diagnostic::error(message)
            .with_code("E0398")
            .with_primary_label(span, suggestion),
    );
}

pub(crate) fn check_field(
    ctx: &SemaContext,
    env: &WhereEnv,
    field: &HirFormatField,
    bag: &mut DiagnosticBag,
) {
    for (name, expr) in [
        ("width", field.width.as_deref()),
        ("precision", field.precision.as_deref()),
    ] {
        let Some(expr) = expr else { continue };
        if expr.ty.is_error() {
            continue;
        }
        if expr.ty != Ty::int() {
            report(
                bag,
                expr.span,
                format!(
                    "f-string {name} must be an `Int`, found `{}`",
                    ctx.display_ty(&expr.ty)
                ),
                "supply a nonnegative Int expression",
            );
        } else if let Some(n) = constant_int(ctx, expr)
            && !(0..=i128::from(i64::MAX)).contains(&n)
        {
            report(
                bag,
                expr.span,
                format!("f-string {name} must be a nonnegative Int"),
                "choose a value between zero and Int.max",
            );
        }
    }
    let ty = &field.value.ty;
    if ty.is_error() {
        return;
    }
    let debug = field.uses_debug();
    let (required, help) = if debug {
        (
            WellKnown::Debug,
            "request `Debug` synthesis or implement `Debug` explicitly",
        )
    } else {
        (
            WellKnown::Display,
            "provide a `Display` implementation or use `!r` with a `Debug` value",
        )
    };
    if !satisfies_trait(ctx, ty, required.def_id(), env) {
        report(
            bag,
            field.value.span,
            format!(
                "f-string expression of type `{}` requires `{}`",
                ctx.display_ty(ty),
                ctx.def_name(required.def_id())
            ),
            help,
        );
        return;
    }
    let spec = &field.spec;
    let Some(colon) = spec.colon else { return };
    let converted = field.conversion.is_some();
    let integer = !converted && matches!(ty, Ty::Int(_));
    let float = !converted && matches!(ty, Ty::Float64);
    let code = spec.kind.map(|(code, _)| code);
    if let Some((code, span)) = spec.kind {
        let supported = if integer {
            "dboxX"
        } else if float {
            "fFeEgG%"
        } else {
            "s"
        };
        if !supported.contains(code) {
            let help = match code {
                _ if converted && matches!(ty, Ty::Int(_) | Ty::Float64) => {
                    "the conversion produced text. Remove the conversion to format the number"
                }
                'f' | 'F' | 'e' | 'E' | 'g' | 'G' | '%' if integer => {
                    "this format requires a Float64. Use `Float64(value)` for an explicit conversion"
                }
                'd' | 'b' | 'o' | 'x' | 'X' if !integer => {
                    "this format needs an integer. Use `>4` for a right-aligned column"
                }
                _ if integer => "valid integer codes are `d`, `b`, `o`, `x` and `X`",
                _ if float => "valid Float64 codes are `f`, `F`, `e`, `E`, `g`, `G` and `%`",
                _ => "text supports `s` or an omitted presentation code",
            };
            report(
                bag,
                span,
                format!(
                    "invalid f-string presentation `{code}` for `{}`",
                    if converted {
                        "String".to_owned()
                    } else {
                        ctx.display_ty(ty)
                    }
                ),
                help,
            );
            return;
        }
    }
    if integer || float {
        let base = matches!(code, Some('b' | 'o' | 'x' | 'X'));
        if let Some(hash) = spec.alternate
            && !base
        {
            report(
                bag,
                hash,
                "prefix requires a nondecimal integer format",
                "use `#` with `b`, `o`, `x` or `X`",
            );
        }
        if let Some((',', span)) = spec.group
            && base
        {
            report(
                bag,
                span,
                "commas are only for decimal groups",
                "use `_` for groups of four digits",
            );
        }
        if let Some(dot) = spec.decimal_point {
            if integer {
                report(
                    bag,
                    dot,
                    "integer precision is undefined",
                    "use a width such as `02d` for zero padding",
                );
            } else if code.is_none() {
                report(
                    bag,
                    dot,
                    "Float64 precision needs a presentation code",
                    "choose `f`, `e`, `g` or `%`",
                );
            }
        }
    } else if !converted
        && matches!(ty, Ty::Bool)
        && (field.width.is_some()
            || field.precision.is_some()
            || spec.kind.is_some()
            || spec.align.is_some()
            || spec.sign.is_some()
            || spec.zero.is_some()
            || spec.alternate.is_some()
            || spec.group.is_some())
    {
        report(
            bag,
            colon,
            "Bool fields use ordinary Finch text",
            "write `!s` before the colon to format the text",
        );
    } else if let Some(span) = spec
        .align
        .filter(|(c, _)| *c == '=')
        .map(|(_, span)| span)
        .or(spec.sign.map(|(_, span)| span))
        .or(spec.alternate)
        .or(spec.zero)
        .or(spec.group.map(|(_, span)| span))
    {
        report(
            bag,
            span,
            "numeric flag on a text field",
            "use `<`, `>` or `^` and an optional fill, for example `0>4`",
        );
    }
}
