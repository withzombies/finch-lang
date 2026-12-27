//! Places in a program: `x`, `x.name`, `x.0` and `x[k]`.

use finch_diagnostics::Span;

use crate::collect::SemaContext;
use crate::hir::{
    AssignOp, BinaryOp, CallTarget, HirAssignTarget, HirExpr, HirExprKind, HirPattern,
    HirPatternKind, HirStmt, HirStmtKind, HirStringPart,
};
use crate::ids::{LocalId, WellKnown};
use crate::ty::Ty;
use crate::visit::mutable::visit_expr as visit_expr_mut;

/// Write to a place that was read. An element of a tuple has no assignment of
/// its own, so the tuple around it gets a new value.
pub(super) fn store(place: HirExpr, value: HirExpr, span: Span) -> Option<HirStmt> {
    let target = match place.kind {
        HirExprKind::Local(id) => HirAssignTarget::Local(id),
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            field_name,
            name_span,
            builtin: _,
            is_class_field,
            is_weak,
        } => HirAssignTarget::Field {
            receiver,
            field_index,
            field_name,
            name_span,
            is_class_field,
            is_weak,
        },
        HirExprKind::Index {
            receiver,
            index,
            is_dict,
        } => HirAssignTarget::Index {
            receiver,
            index,
            is_dict,
        },
        HirExprKind::TupleIndex { receiver, index } => {
            let Ty::Tuple(fields) = &receiver.ty else {
                return None;
            };
            let mut value = Some(value);
            let parts = (0..).zip(fields).map(|(at, field)| {
                let part = || HirExpr {
                    kind: HirExprKind::TupleIndex {
                        receiver: receiver.clone(),
                        index: at,
                    },
                    ty: field.ty.clone(),
                    span,
                };
                value.take_if(|_| at == index).unwrap_or_else(part)
            });
            let whole = HirExpr {
                kind: HirExprKind::Tuple(parts.collect()),
                ty: receiver.ty.clone(),
                span,
            };
            return store(*receiver, whole, span);
        }
        _ => return None,
    };
    Some(assign(target, value, span))
}

/// The value of a target before the assignment.
pub(super) fn read(target: &HirAssignTarget, ty: &Ty, span: Span) -> HirExpr {
    let kind = match target {
        HirAssignTarget::Local(id) => HirExprKind::Local(*id),
        HirAssignTarget::Field {
            receiver,
            field_index,
            field_name,
            name_span,
            is_class_field,
            is_weak,
        } => HirExprKind::FieldAccess {
            receiver: receiver.clone(),
            field_index: *field_index,
            field_name: field_name.clone(),
            name_span: *name_span,
            builtin: None,
            is_class_field: *is_class_field,
            is_weak: *is_weak,
        },
        HirAssignTarget::Index {
            receiver,
            index,
            is_dict,
        } => HirExprKind::Index {
            receiver: receiver.clone(),
            index: index.clone(),
            is_dict: *is_dict,
        },
        HirAssignTarget::Wildcard | HirAssignTarget::Tuple(_) => HirExprKind::Error,
    };
    HirExpr {
        kind,
        ty: ty.clone(),
        span,
    }
}

/// `old op more`, as the checker writes it for a binary expression.
pub(super) fn combine(op: BinaryOp, old: HirExpr, more: HirExpr, span: Span) -> HirExpr {
    if op == BinaryOp::Add && matches!(old.ty, Ty::Array(_)) {
        return crate::updates::join_arrays(old, &more, span);
    }
    HirExpr {
        ty: old.ty.clone(),
        kind: HirExprKind::Binary {
            op,
            lhs: Box::new(old),
            rhs: Box::new(more),
        },
        span,
    }
}

pub(super) fn statement(kind: HirStmtKind, span: Span) -> HirStmt {
    HirStmt { kind, span }
}

pub(super) fn assign(target: HirAssignTarget, value: HirExpr, span: Span) -> HirStmt {
    let op = AssignOp::Assign;
    statement(HirStmtKind::Assign { target, op, value }, span)
}

pub(super) fn local(id: LocalId, ty: Ty, span: Span) -> HirExpr {
    HirExpr {
        kind: HirExprKind::Local(id),
        ty,
        span,
    }
}

pub(super) fn binding(id: LocalId, ty: Ty, span: Span) -> HirPattern {
    HirPattern {
        kind: HirPatternKind::Binding(id),
        ty,
        span,
    }
}

/// Whether both read the same place, if nothing is assigned between them.
pub(super) fn same_place(a: &HirExpr, b: &HirExpr) -> bool {
    match (&a.kind, &b.kind) {
        (HirExprKind::Local(a), HirExprKind::Local(b)) => a == b,
        (HirExprKind::ModuleLet(a), HirExprKind::ModuleLet(b)) => a == b,
        (HirExprKind::BoolLit(a), HirExprKind::BoolLit(b)) => a == b,
        (HirExprKind::StringLit(a), HirExprKind::StringLit(b)) => a == b,
        (HirExprKind::NilLit, HirExprKind::NilLit) => true,
        (HirExprKind::IntLit { value: a, .. }, HirExprKind::IntLit { value: b, .. }) => a == b,
        (
            HirExprKind::EnumUnit {
                enum_def: a, tag, ..
            },
            HirExprKind::EnumUnit {
                enum_def: b,
                tag: other,
                ..
            },
        ) => a == b && tag == other,
        (
            HirExprKind::FieldAccess {
                receiver: a,
                field_index,
                ..
            },
            HirExprKind::FieldAccess {
                receiver: b,
                field_index: other,
                ..
            },
        ) => field_index == other && same_place(a, b),
        (
            HirExprKind::TupleIndex { receiver: a, index },
            HirExprKind::TupleIndex {
                receiver: b,
                index: other,
            },
        ) => index == other && same_place(a, b),
        (
            HirExprKind::Index {
                receiver: a, index, ..
            },
            HirExprKind::Index {
                receiver: b,
                index: other,
                ..
            },
        ) => same_place(a, b) && same_place(index, other),
        (
            HirExprKind::Binary { op, lhs, rhs },
            HirExprKind::Binary {
                op: other,
                lhs: left,
                rhs: right,
            },
        ) => op == other && same_place(lhs, left) && same_place(rhs, right),
        (
            HirExprKind::Unary { op, operand: a },
            HirExprKind::Unary {
                op: other,
                operand: b,
            },
        ) => op == other && same_place(a, b),
        (HirExprKind::InterpolatedString(a), HirExprKind::InterpolatedString(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_part(a, b))
        }
        _ => false,
    }
}

pub(super) fn same_part(a: &HirStringPart, b: &HirStringPart) -> bool {
    match (a, b) {
        (HirStringPart::Literal(a), HirStringPart::Literal(b)) => a == b,
        (HirStringPart::Formatted(a), HirStringPart::Formatted(b)) => {
            let is_bare = [a, b].iter().all(|field| {
                field.label.is_none() && field.conversion.is_none() && field.spec.colon.is_none()
            });
            is_bare && same_place(&a.value, &b.value)
        }
        _ => false,
    }
}

/// A type whose operators, hash and text run no code of the program.
pub(super) const fn is_plain(ty: &Ty) -> bool {
    matches!(ty, Ty::Int(_) | Ty::Float64 | Ty::Bool | Ty::String)
}

/// Put `new` where `expr` reads `place`. A closure keeps its own reads,
/// because it would have to capture `new`.
pub(super) fn replace_reads(expr: &mut HirExpr, place: &HirExpr, new: &HirExpr) {
    visit_expr_mut(expr, &mut |expr: &mut HirExpr| {
        let found = same_place(expr, place);
        if found {
            let span = expr.span;
            *expr = new.clone();
            expr.span = span;
        }
        !found && !matches!(expr.kind, HirExprKind::Closure { .. })
    });
}

pub(super) fn replace_in_target(target: &mut HirAssignTarget, place: &HirExpr, new: &HirExpr) {
    if let HirAssignTarget::Index { receiver, .. } | HirAssignTarget::Field { receiver, .. } =
        target
    {
        replace_reads(receiver, place, new);
    }
}

/// Whether a call reaches no code of the program.
pub(super) fn is_native(ctx: &SemaContext, target: &CallTarget, args: &[HirExpr]) -> bool {
    use CallTarget::{ClassInit, Direct, EnumVariant, NumericConversion, StructCopy, StructInit};
    match target {
        // A function that it gets, or the hash and equality of a key.
        Direct { def_id, .. } => {
            WellKnown::from_def_id(*def_id)
                .is_some_and(|method| crate::updates::UpdateKind::of_method(method).is_some())
                && !ctx.implicit_calls.contains_key(def_id)
                && !args.iter().any(|arg| matches!(arg.ty, Ty::Fn { .. }))
        }
        // A default of a field sees no variable of this function.
        StructInit { .. }
        | ClassInit { .. }
        | StructCopy { .. }
        | EnumVariant { .. }
        | NumericConversion(_) => true,
        _ => false,
    }
}
