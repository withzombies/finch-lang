//! What an assignment changes and what a call gets, for [`super::handed`].

use finch_sema::hir::{CallTarget, HirAssignTarget, UnaryOp};
use finch_sema::operators;
use finch_sema::visit::visit_expr;
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use super::super::types::OPT_SOME_TAG;
use super::MAX_COLLECTIONS;
use crate::ir::{MirType, Projection};

/// What an assignment changes, wholly or in part.
pub(in super::super) enum Root<'e> {
    Local(SemaLocalId),
    /// A field of any object of this class, since two names can mean one.
    Field {
        class: &'e Ty,
        index: usize,
    },
}

impl<'e> Root<'e> {
    /// The variable, or the field of the object closest to the value. The
    /// front end's `finch_sema::hir::assigned_local` also looks through `!`
    /// and a checked receiver. Those are left out here: a hand-over is only
    /// proven for a target that is stored inside the variable or the object.
    pub(super) fn of(target: &'e HirAssignTarget) -> Option<Self> {
        let mut at = match target {
            HirAssignTarget::Local(id) => return Some(Self::Local(*id)),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field: true,
                ..
            } => return Some(Self::field(receiver, *field_index)),
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                receiver.as_ref()
            }
            HirAssignTarget::Tuple(_) | HirAssignTarget::Wildcard => return None,
        };
        loop {
            at = match &at.kind {
                HirExprKind::Local(id) => return Some(Self::Local(*id)),
                HirExprKind::FieldAccess {
                    receiver,
                    field_index,
                    is_class_field: true,
                    ..
                } => return Some(Self::field(receiver, *field_index)),
                HirExprKind::FieldAccess { receiver, .. }
                | HirExprKind::TupleIndex { receiver, .. }
                | HirExprKind::Index { receiver, .. } => receiver,
                _ => return None,
            };
        }
    }

    fn field(object: &'e HirExpr, index: usize) -> Self {
        Self::Field {
            class: &object.ty,
            index,
        }
    }

    /// How often the text of `expr` reads it.
    pub(in super::super) fn mentions(&self, expr: &HirExpr) -> usize {
        let mut count = 0;
        visit_expr(expr, &mut |expr: &HirExpr| {
            count += usize::from(match (self, &expr.kind) {
                (Self::Local(local), HirExprKind::Local(id)) => id == local,
                (
                    Self::Field { class, index },
                    HirExprKind::FieldAccess {
                        receiver,
                        field_index,
                        is_class_field: true,
                        ..
                    },
                ) => field_index == index && receiver.ty == **class,
                _ => false,
            });
            true
        });
        count
    }
}

impl FnLowerer<'_, '_> {
    pub(in super::super) fn payload_of_optional(&self, ty: &MirType) -> Option<&MirType> {
        let MirType::Enum(id) = ty else { return None };
        self.ctx.module.optional_payload(*id)
    }

    /// The way to every collection and text inside a value, without objects.
    pub(super) fn collections(
        &self,
        ty: &MirType,
        path: &mut Vec<Projection>,
        out: &mut Vec<Vec<Projection>>,
    ) {
        // One more than the limit is enough to know.
        if out.len() > MAX_COLLECTIONS {
            return;
        }
        let mut visit = |step, ty: &MirType| {
            path.push(step);
            self.collections(ty, path, out);
            path.pop();
        };
        match ty {
            MirType::String | MirType::Array(_) | MirType::Dict(..) | MirType::Set(_) => {
                out.push(path.clone());
            }
            MirType::Struct(id) => {
                let fields = self.ctx.module.struct_def(*id).map(|def| &def.fields);
                for (index, field) in fields.into_iter().flatten().enumerate() {
                    visit(Projection::Field(index), &field.ty);
                }
            }
            MirType::Tuple(items) => {
                for (index, item) in items.iter().enumerate() {
                    visit(Projection::Field(index), item);
                }
            }
            MirType::Enum(_) => {
                if let Some(item) = self.payload_of_optional(ty) {
                    let step = Projection::VariantPayload {
                        tag: OPT_SOME_TAG,
                        field: 0,
                    };
                    visit(step, item);
                }
            }
            _ => {}
        }
    }

    /// What a call or an operator evaluates before it runs, in order, and
    /// whether it calls a function of the program that can take over a value.
    pub(in super::super) fn operands<'e>(
        &self,
        expr: &'e HirExpr,
    ) -> Option<(Vec<&'e HirExpr>, bool)> {
        // An operator on a type of a program is a call of a trait method.
        let calls =
            |required, side: &HirExpr| !operators::builtin(required, &self.resolve_ty(&side.ty));
        match &expr.kind {
            HirExprKind::Binary { op, lhs, rhs } => {
                let (required, _) = operators::binary(*op)?;
                return calls(required, lhs).then(|| (vec![&**lhs, &**rhs], true));
            }
            HirExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => {
                return calls(operators::NEGATION.0, operand).then(|| (vec![&**operand], true));
            }
            _ => {}
        }
        let HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
            ..
        } = &expr.kind
        else {
            return None;
        };
        let takes = match target {
            CallTarget::Direct { def_id, .. } => {
                WellKnown::from_def_id(*def_id).is_none() || maps_optional(expr)
            }
            CallTarget::TraitConformance { .. }
            | CallTarget::GenericTrait { .. }
            | CallTarget::Indirect => true,
            // Each part of a new value has its own storage.
            CallTarget::StructInit { .. }
            | CallTarget::StructCopy { .. }
            | CallTarget::EnumVariant { .. }
            | CallTarget::ClassInit { .. } => return None,
            _ => false,
        };
        let first = callee.as_deref().into_iter().chain(receiver.as_deref());
        Some((first.chain(args).collect(), takes))
    }
}

/// Whether this is `map` or `andThen` of an optional. They look at the
/// optional first and then call the closure with what is inside.
pub(super) fn maps_optional(call: &HirExpr) -> bool {
    let HirExprKind::Call {
        target: CallTarget::Direct { def_id, .. },
        ..
    } = &call.kind
    else {
        return false;
    };
    matches!(
        WellKnown::from_def_id(*def_id),
        Some(WellKnown::OptionalMapMethod | WellKnown::OptionalAndThenMethod)
    )
}
