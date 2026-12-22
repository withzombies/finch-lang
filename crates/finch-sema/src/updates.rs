//! Expressions that turn an old value into its replacement.
//!
//! `items.appending(x)` updates a collection. `order.copy(items: ...)`,
//! `Order(id: order.id, items: ...)`, `(count, items)` and `.some(items)`
//! rebuild the value around it. The compiler reuses the old storage for these
//! shapes and `finch lint` reports the ones for which it cannot, so both
//! read them from here.

use crate::hir::{
    BinaryOp, CallTarget, FuncKind, HirExpr, HirExprKind, HirFunction, HirStmt, HirStmtKind,
    HirStringPart,
};
use crate::visit::{Visitor, visit_expr};
use crate::{LocalId, Ty, WellKnown};

/// An operation that returns an updated copy of its receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    ArrayAppend,
    ArrayAppendAll,
    ArrayReplace,
    ArrayInsert,
    ArrayRemove,
    ArrayRemoveFirst,
    ArrayRemoveLast,
    DictInsert,
    DictRemove,
    DictMerge,
    SetInsert,
    SetRemove,
    SetUnion,
    SetSubtract,
    SetSymmetricDifference,
    /// `text + more`, or an f-string that starts with a string.
    StringJoin,
}

impl UpdateKind {
    pub fn of_method(method: WellKnown) -> Option<Self> {
        Some(match method {
            WellKnown::ArrayAppendingMethod => Self::ArrayAppend,
            WellKnown::ArrayAppendingContentsOfMethod => Self::ArrayAppendAll,
            WellKnown::ArrayReplacingAtWithMethod => Self::ArrayReplace,
            WellKnown::ArrayInsertingAtMethod => Self::ArrayInsert,
            WellKnown::ArrayRemovingAtMethod => Self::ArrayRemove,
            WellKnown::ArrayRemovingFirstMethod => Self::ArrayRemoveFirst,
            WellKnown::ArrayRemovingLastMethod => Self::ArrayRemoveLast,
            WellKnown::DictInsertingForKeyMethod => Self::DictInsert,
            WellKnown::DictRemovingMethod => Self::DictRemove,
            WellKnown::DictMergingMethod => Self::DictMerge,
            WellKnown::SetInsertingMethod => Self::SetInsert,
            WellKnown::SetRemovingMethod => Self::SetRemove,
            WellKnown::SetUnionMethod => Self::SetUnion,
            WellKnown::SetSubtractingMethod => Self::SetSubtract,
            WellKnown::SetSymmetricDifferenceMethod => Self::SetSymmetricDifference,
            _ => return None,
        })
    }

    /// Whether the update hashes and compares keys. A handwritten method can
    /// then run, and it can read the variable that is being updated.
    pub fn hashes_keys(self) -> bool {
        match self {
            Self::ArrayAppend
            | Self::ArrayAppendAll
            | Self::ArrayReplace
            | Self::ArrayInsert
            | Self::ArrayRemove
            | Self::ArrayRemoveFirst
            | Self::ArrayRemoveLast
            | Self::StringJoin => false,
            Self::DictInsert
            | Self::DictRemove
            | Self::DictMerge
            | Self::SetInsert
            | Self::SetRemove
            | Self::SetUnion
            | Self::SetSubtract
            | Self::SetSymmetricDifference => true,
        }
    }
}

/// What an update adds or removes, in source order.
#[derive(Debug, Clone, Copy)]
pub enum Operands<'e> {
    Values(&'e [HirExpr]),
    /// The rest of an f-string.
    Text(&'e [HirStringPart]),
}

impl<'e> Operands<'e> {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Values(values) => values.is_empty(),
            Self::Text(parts) => parts.is_empty(),
        }
    }

    /// Whether evaluating an operand can change a local variable of the
    /// function, or move its value away.
    pub fn assign_locals(&self) -> bool {
        match self {
            Self::Values(values) => values.iter().any(assigns_locals),
            Self::Text(parts) => parts
                .iter()
                .flat_map(HirStringPart::expressions)
                .any(|expr| assigns_locals(expr)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Update<'e> {
    pub kind: UpdateKind,
    pub receiver: &'e HirExpr,
    pub operands: Operands<'e>,
}

/// Recognize an update by its declaration, never by its name.
pub fn update(expr: &HirExpr) -> Option<Update<'_>> {
    match &expr.kind {
        HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } => Some(Update {
            kind: UpdateKind::of_method(WellKnown::from_def_id(*def_id)?)?,
            receiver,
            operands: Operands::Values(args),
        }),
        HirExprKind::Binary {
            op: BinaryOp::Add,
            lhs,
            rhs,
        } if lhs.ty == Ty::String => Some(Update {
            kind: UpdateKind::StringJoin,
            receiver: lhs,
            operands: Operands::Values(std::slice::from_ref(rhs)),
        }),
        HirExprKind::InterpolatedString(parts) => {
            let (first, rest) = parts.split_first()?;
            let first = match first {
                HirStringPart::Expr(value) => value,
                HirStringPart::Formatted(field)
                    if field.label.is_none()
                        && field.spec.colon.is_none()
                        && !field.uses_debug() =>
                {
                    &field.value
                }
                _ => return None,
            };
            (first.ty == Ty::String).then_some(Update {
                kind: UpdateKind::StringJoin,
                receiver: first,
                operands: Operands::Text(rest),
            })
        }
        _ => None,
    }
}

/// How a rebuilt value holds its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Struct,
    Tuple,
    /// An enum case. `.some(value)` is the most common one.
    Case(u32),
}

/// A value put together from parts.
#[derive(Debug, Clone)]
pub struct Rebuild<'e> {
    pub shape: Shape,
    /// The receiver of `copy`, which supplies every part not listed.
    pub base: Option<&'e HirExpr>,
    /// Each part with its declaration index, in evaluation order.
    pub parts: Vec<(usize, &'e HirExpr)>,
}

pub fn rebuild(expr: &HirExpr) -> Option<Rebuild<'_>> {
    let (shape, base, parts) = match &expr.kind {
        HirExprKind::Tuple(items) => (Shape::Tuple, None, items.iter().enumerate().collect()),
        HirExprKind::Call {
            receiver,
            target,
            args,
            ..
        } => match target {
            CallTarget::StructCopy {
                supplied_fields, ..
            } => (
                Shape::Struct,
                Some(receiver.as_deref()?),
                supplied_fields.iter().copied().zip(args).collect(),
            ),
            CallTarget::StructInit {
                supplied_fields, ..
            } => (
                Shape::Struct,
                None,
                supplied_fields.iter().copied().zip(args).collect(),
            ),
            CallTarget::EnumVariant { tag, .. } => {
                (Shape::Case(*tag), None, args.iter().enumerate().collect())
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(Rebuild { shape, base, parts })
}

/// A local variable, or a part of one that no reference separates from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub local: LocalId,
    /// Struct fields and tuple indices, outermost first.
    pub path: Vec<usize>,
}

pub fn source(expr: &HirExpr) -> Option<Source> {
    let (receiver, index) = match &expr.kind {
        HirExprKind::Local(local) => {
            return Some(Source {
                local: *local,
                path: Vec::new(),
            });
        }
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            is_class_field: false,
            is_weak: false,
            ..
        } if matches!(receiver.ty, Ty::Struct { .. }) => (receiver, *field_index),
        HirExprKind::TupleIndex { receiver, index } => (receiver, *index as usize),
        _ => return None,
    };
    let mut found = source(receiver)?;
    found.path.push(index);
    Some(found)
}

/// Whether evaluating `expr` can assign a local variable or move one away.
pub fn assigns_locals(expr: &HirExpr) -> bool {
    struct Assignments(bool);
    impl Visitor for Assignments {
        fn statement(&mut self, statement: &HirStmt) {
            self.0 |= matches!(statement.kind, HirStmtKind::Assign { .. });
        }
        fn expression(&mut self, expr: &HirExpr) -> bool {
            self.0 |= matches!(expr.kind, HirExprKind::Move { .. });
            !self.0
        }
    }
    let mut found = Assignments(false);
    visit_expr(expr, &mut found);
    found.0
}

/// Whether evaluating `expr` reads a local variable on every path.
pub fn always_reads(expr: &HirExpr, local: LocalId) -> bool {
    let reads = |expr: &HirExpr| always_reads(expr, local);
    match &expr.kind {
        HirExprKind::Local(id) => *id == local,
        HirExprKind::FieldAccess { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            reads(receiver)
        }
        HirExprKind::Index {
            receiver, index, ..
        } => reads(receiver) || reads(index),
        HirExprKind::Call { receiver, args, .. } => {
            receiver.as_deref().is_some_and(reads) || args.iter().any(reads)
        }
        HirExprKind::Tuple(items) => items.iter().any(reads),
        HirExprKind::InterpolatedString(parts) => parts
            .iter()
            .flat_map(HirStringPart::expressions)
            .any(|expr| reads(expr)),
        // The right operand of `&&`, `||` and `??` is optional.
        HirExprKind::Binary { lhs, .. } => reads(lhs),
        _ => false,
    }
}

/// The result of a function whose whole body is one expression that names
/// nothing but its parameters. A caller can evaluate that expression itself,
/// where the old value can give up its storage.
pub fn single_expression(function: &HirFunction) -> Option<&HirExpr> {
    let own = match function.kind {
        FuncKind::Free => 0,
        FuncKind::InherentMethod if !function.is_static => 1,
        _ => return None,
    };
    if function.locals.len() != function.params.len() + own
        || function
            .locals
            .iter()
            .any(|local| local.needs_mutable_box || local.is_sending)
    {
        return None;
    }
    let body = function.body.as_ref()?;
    let result = match (body.stmts.as_slice(), &body.tail_expr) {
        ([], Some(tail)) => &**tail,
        ([only], None) => match &only.kind {
            HirStmtKind::Return(Some(value)) => value,
            _ => return None,
        },
        _ => return None,
    };
    // Any other result type would need a conversion on return.
    (result.ty == function.ret_ty && is_portable(result)).then_some(result)
}

/// An expression that means the same in any function: it cannot return,
/// bind a name or capture one.
fn is_portable(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Local(_)
        | HirExprKind::ModuleLet(_)
        | HirExprKind::EnumUnit { .. } => true,
        HirExprKind::InterpolatedString(parts) => parts
            .iter()
            .flat_map(HirStringPart::expressions)
            .all(|expr| is_portable(expr)),
        HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => items.iter().all(is_portable),
        HirExprKind::DictLit(entries) => entries
            .iter()
            .all(|(key, value)| is_portable(key) && is_portable(value)),
        HirExprKind::Unary { operand, .. } => is_portable(operand),
        HirExprKind::Binary { lhs, rhs, .. } => is_portable(lhs) && is_portable(rhs),
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::ComputedPropAccess { receiver, .. } => is_portable(receiver),
        HirExprKind::Index {
            receiver, index, ..
        } => is_portable(receiver) && is_portable(index),
        HirExprKind::BoxExistential { inner, .. } => is_portable(inner),
        HirExprKind::Call {
            callee: None,
            receiver,
            args,
            ..
        } => receiver.as_deref().is_none_or(is_portable) && args.iter().all(is_portable),
        _ => false,
    }
}
