//! A call of the library with what else can stand there.

use finch_abi::prelude_cases::RES_OK_TAG;
use finch_sema::Ty;
use finch_sema::hir::{
    BinaryOp, CallNames, CallTarget, ChangeStep, HirExpr, HirExprKind, HirStmt, HirStmtKind,
};
use finch_sema::ids::WellKnown;
use finch_sema::rewrite::DeclaredItem;

use super::{Build, is_plain};
use crate::neighbors::{Instead, Value};

/// Every operand runs once and before all forms. What only makes a function
/// stays in each of them, since a saved function could leave the call.
pub(crate) fn neighbors(
    mut build: Build<'_>,
    mut expr: HirExpr,
    others: Vec<(u32, Instead)>,
) -> HirExpr {
    let mut stmts = Vec::new();
    let mut is_simple = true;
    for operand in operands(&mut expr) {
        is_simple &= is_comparable(&operand.ty);
        if !is_function(operand) {
            let written = std::mem::replace(operand, build.truth(false));
            let saved = build.save(&mut stmts, "operand", written);
            *operand = build.read(&saved);
        }
    }
    let forms = others.into_iter().filter_map(|(number, instead)| {
        let form = form(&mut build, &expr, &instead)?;
        // Another function of the library runs no code of the program if it gets
        // only plain values, and it stops where the written one does.
        let is_known = match instead {
            Instead::Named(_) => is_simple,
            Instead::Value(ref value) => value.runs_nothing(),
        };
        Some((number, form, is_known && is_comparable(&expr.ty)))
    });
    let forms: Vec<_> = forms.collect();
    let mut notes = Vec::new();
    for (number, _, is_known) in &forms {
        if !is_known {
            build.note(&mut notes, *number, ChangeStep::RunsOther);
        }
    }
    let value = build.save(&mut notes, "value", expr);
    for (number, form, is_known) in &forms {
        if *is_known {
            let other = build.save(&mut notes, "other", form.clone());
            let differs = build.tools.operation(
                BinaryOp::Ne,
                build.read(&value),
                build.read(&other),
                build.span,
            );
            let mut note = Vec::new();
            build.note(&mut note, *number, ChangeStep::HasOtherValue);
            build.note_if(&mut notes, differs, note);
        }
    }
    let result = build.read(&value);
    let written = build.block_expr(notes, result);
    let forms = forms.into_iter().rev();
    let chosen = forms.fold(written, |rest, (number, form, _)| {
        build.if_on(number, form, rest)
    });
    build.block_expr(stmts, chosen)
}

/// The receiver and the arguments, in the order in which they run.
fn operands(expr: &mut HirExpr) -> Vec<&mut HirExpr> {
    match &mut expr.kind {
        HirExprKind::Call { receiver, args, .. } => {
            receiver.iter_mut().map(|r| &mut **r).chain(args).collect()
        }
        HirExprKind::FieldAccess { receiver, .. } => vec![receiver],
        _ => Vec::new(),
    }
}

/// Whether `expr` has the operands of a call that can stand in several forms.
/// One that never ends has no value to save, a moved one can move once, and the
/// function of a call could leave it.
pub(crate) fn can_save(expr: &HirExpr) -> bool {
    let is_kept = |operand: &HirExpr| {
        let is_moved = matches!(operand.kind, HirExprKind::Move { .. });
        let is_unknown = matches!(operand.ty, Ty::Fn { .. }) && !is_function(operand);
        !operand.ty.is_never() && !is_moved && !is_unknown
    };
    match &expr.kind {
        HirExprKind::Call { receiver, args, .. } => {
            receiver.iter().all(|receiver| is_kept(receiver)) && args.iter().all(is_kept)
        }
        HirExprKind::FieldAccess { receiver, .. } => is_kept(receiver),
        _ => true,
    }
}

/// A function that is there without running any code.
fn is_function(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::Closure { .. } | HirExprKind::FuncRef { receiver: None, .. } => true,
        HirExprKind::Local(_) => matches!(expr.ty, Ty::Fn { .. }),
        HirExprKind::ConvertFunction(inner) => is_function(inner),
        _ => false,
    }
}

/// Whether `==` of the type runs no code of a program and tells every two values
/// apart. The two zeros of a float are equal and print differently.
fn is_comparable(ty: &Ty) -> bool {
    match ty {
        Ty::Float64 => false,
        Ty::Optional(item) | Ty::Array(item) => is_comparable(item),
        Ty::Tuple(fields) => fields.iter().all(|field| is_comparable(&field.ty)),
        _ => is_plain(ty),
    }
}

impl Value {
    fn runs_nothing(&self) -> bool {
        !matches!(self, Self::Run(..))
    }
}

fn form(build: &mut Build<'_>, expr: &HirExpr, instead: &Instead) -> Option<HirExpr> {
    match instead {
        Instead::Named(item) => {
            let mut other = copy(build, expr);
            match (&mut other.kind, *item) {
                (
                    HirExprKind::Call {
                        target: CallTarget::Direct { def_id, .. },
                        ..
                    },
                    DeclaredItem::Function(def),
                ) => *def_id = def,
                (
                    HirExprKind::FieldAccess {
                        field_name,
                        builtin,
                        ..
                    },
                    DeclaredItem::Property(_, property),
                ) => {
                    property.name().clone_into(field_name);
                    *builtin = Some(property);
                }
                (HirExprKind::EnumUnit { tag, .. }, DeclaredItem::Case(_, other)) => *tag = other,
                _ => return None,
            }
            Some(other)
        }
        Instead::Value(value) => self::value(build, expr, value, &expr.ty),
    }
}

/// `value` as one of the type `ty`.
fn value(build: &mut Build<'_>, expr: &HirExpr, value: &Value, ty: &Ty) -> Option<HirExpr> {
    let HirExprKind::Call { receiver, args, .. } = &expr.kind else {
        return None;
    };
    match value {
        Value::Receiver => receiver.as_deref().cloned(),
        Value::Argument(position) => args.get(*position).cloned(),
        Value::True => Some(build.truth(true)),
        Value::Nothing => Some(build.expr(HirExprKind::Tuple(Vec::new()), Ty::Void)),
        Value::Ok(inner) => {
            let Ty::Result { ok, .. } = ty else {
                return None;
            };
            let inner = self::value(build, expr, inner, ok)?;
            let target = CallTarget::EnumVariant {
                enum_def: WellKnown::Result.def_id(),
                tag: RES_OK_TAG,
            };
            Some(call(build, None, target, vec![inner], ty))
        }
        Value::Run(function, with) => {
            let function = copy(build, args.get(*function)?);
            let with = with.iter().map(|position| args.get(*position).cloned());
            let with = with.collect::<Option<_>>()?;
            Some(call(build, Some(function), CallTarget::Indirect, with, ty))
        }
    }
}

fn call(
    build: &Build<'_>,
    callee: Option<HirExpr>,
    target: CallTarget,
    args: Vec<HirExpr>,
    ty: &Ty,
) -> HirExpr {
    let kind = HirExprKind::Call {
        callee: callee.map(Box::new),
        receiver: None,
        target,
        args,
        names: CallNames::default(),
    };
    build.expr(kind, ty.clone())
}

/// A second `expr`, whose closures are closures of their own.
fn copy(build: &mut Build<'_>, expr: &HirExpr) -> HirExpr {
    let mut stmt = build.stmt(HirStmtKind::Expr(expr.clone()));
    build.tools.separate_closures(&mut stmt);
    match stmt {
        HirStmt {
            kind: HirStmtKind::Expr(copy),
            ..
        } => copy,
        _ => expr.clone(),
    }
}
