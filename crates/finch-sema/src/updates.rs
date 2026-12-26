//! Expressions that turn an old value into its replacement.
//!
//! `items.appending(x)` updates a collection. `order.copy(items: ...)`,
//! `Order(id: order.id, items: ...)`, `(count, items)` and `.some(items)`
//! rebuild the value around it. The compiler reuses the old storage for these
//! shapes and `finch lint` reports the ones for which it cannot, so both
//! read them from here.

use finch_diagnostics::Span;

use crate::hir::{BinaryOp, CallTarget, HirExpr, HirExprKind, HirStmt, HirStmtKind, HirStringPart};
use crate::visit::{Visitor, visit_expr};
use crate::{LocalId, Ty, WellKnown};

mod calls;
mod storage;

pub use calls::{Expansion, call_inputs, expansion, input_names, single_expression};
pub use storage::{Declarations, KeepsOld, foreign_key, keeps_old};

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
    /// A merge with a closure for the keys on both sides.
    DictCombine,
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
            WellKnown::DictMergingCombineMethod => Self::DictCombine,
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
            | Self::DictCombine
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

/// The longest array literal whose elements `+` appends one by one.
const SHORT_LITERAL: usize = 4;

/// The updates that `+` and `+=` make to an array, in order. A short literal
/// on the right is never built, so `items += [x]` costs as much as
/// `items.appending(x)`.
pub fn additions(more: &HirExpr) -> Vec<(UpdateKind, &HirExpr)> {
    match &more.kind {
        HirExprKind::ArrayLit(items) if (1..=SHORT_LITERAL).contains(&items.len()) => items
            .iter()
            .map(|item| (UpdateKind::ArrayAppend, item))
            .collect(),
        _ => vec![(UpdateKind::ArrayAppendAll, more)],
    }
}

/// `array + more` as the calls that it stands for, so that every later check
/// treats both spellings the same.
pub(crate) fn join_arrays(array: HirExpr, more: &HirExpr, span: Span) -> HirExpr {
    additions(more)
        .into_iter()
        .fold(array, |array, (kind, value)| {
            let method = match kind {
                UpdateKind::ArrayAppend => WellKnown::ArrayAppendingMethod,
                _ => WellKnown::ArrayAppendingContentsOfMethod,
            };
            HirExpr {
                ty: array.ty.clone(),
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: Some(Box::new(array)),
                    target: CallTarget::direct(method.def_id(), vec![]),
                    args: vec![value.clone()],
                },
                span,
            }
        })
}

/// How a rebuilt value holds its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Struct,
    Tuple,
    /// An enum case. `.some(value)` is the most common one.
    Case(u32),
}

/// A value put together from parts. The empty tuple has none.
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
        HirExprKind::Tuple(items) if !items.is_empty() => {
            (Shape::Tuple, None, items.iter().enumerate().collect())
        }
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

/// A local variable, or a part of the value in one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub local: LocalId,
    /// Fields and tuple indices, outermost first.
    pub path: Vec<usize>,
    /// The path crosses a reference, so other variables can reach the part.
    pub in_class: bool,
}

impl Source {
    pub fn local(local: LocalId) -> Self {
        Self {
            local,
            path: Vec::new(),
            in_class: false,
        }
    }

    #[must_use]
    pub fn part(mut self, index: usize, in_class: bool) -> Self {
        self.path.push(index);
        self.in_class |= in_class;
        self
    }
}

/// The part of a local variable that `expr` reads by name.
pub fn place(expr: &HirExpr) -> Option<Source> {
    match &expr.kind {
        HirExprKind::Local(local) => Some(Source::local(*local)),
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            is_class_field,
            is_weak: false,
            ..
        } if matches!(receiver.ty, Ty::Struct { .. } | Ty::Class { .. }) => {
            Some(place(receiver)?.part(*field_index, *is_class_field))
        }
        HirExprKind::TupleIndex { receiver, index } => {
            Some(place(receiver)?.part(*index as usize, false))
        }
        _ => None,
    }
}

/// As [`place`], but only for a part that the variable holds itself.
pub fn source(expr: &HirExpr) -> Option<Source> {
    place(expr).filter(|found| !found.in_class)
}

/// Whether evaluating `expr` can assign a local variable or move one away.
pub fn assigns_locals(expr: &HirExpr) -> bool {
    struct Assignments(bool);
    impl Visitor<'_> for Assignments {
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
