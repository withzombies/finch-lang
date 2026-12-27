//! Look into a value without taking another claim on it.
//!
//! A read of `cart.items.count` or `user.name ?? "none"` runs no other code
//! between finding the value and reading the part, so the field that stores
//! the value can keep the only claim.

use finch_diagnostics::Span;
use finch_sema::updates;
use finch_sema::{BuiltinProperty, HirExpr, HirExprKind, Ty, WellKnown};

use super::fn_lower::{FnLowerer, LocalBinding};
use crate::ir::{LocalId, MirType, Operand, Place};

/// Whether evaluating `expr` only reads variables and calculates an integer.
/// It can trap, but it cannot change what a place holds.
fn only_reads(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::IntLit { .. } | HirExprKind::StringLit(_) => true,
        HirExprKind::Unary { operand, .. } => only_reads(operand),
        HirExprKind::Binary { lhs, rhs, .. } => {
            matches!(lhs.ty, Ty::Int(_)) && only_reads(lhs) && only_reads(rhs)
        }
        HirExprKind::FieldAccess {
            receiver,
            builtin: Some(BuiltinProperty::Count),
            ..
        } => updates::place(receiver).is_some(),
        _ => updates::place(expr).is_some(),
    }
}

/// An optional, a result or a collection to look into. No other code runs
/// until the last read, so a stored one stays where it is.
pub(super) struct Inspected {
    pub place: Place,
    /// The slot of a value that is not stored, and its type.
    owned: Option<(LocalId, MirType)>,
}

impl Inspected {
    pub fn stored(place: Place) -> Self {
        Self { place, owned: None }
    }

    /// Look only at one field, and still end the inspection of the whole.
    pub fn field(self, index: usize) -> Self {
        Self {
            place: self.place.field(index),
            owned: self.owned,
        }
    }

    /// Pass the whole value to a call, which takes over the claim of a slot
    /// and borrows a stored value.
    pub fn into_operand(self) -> Operand {
        match self.owned {
            Some((slot, _)) => Operand::move_local(slot),
            None => Operand::Copy(self.place),
        }
    }
}

impl FnLowerer<'_, '_> {
    /// The storage of a variable, or of a field inside it. Reading through
    /// this place takes no claims on the values around it. The caller must
    /// read it before other code can run.
    pub(super) fn stored_place(&mut self, expr: &HirExpr) -> Option<Place> {
        match &expr.kind {
            HirExprKind::Local(id) => match self.ensure_local(*id, expr.span) {
                LocalBinding::ParLet { .. } | LocalBinding::InitSelf { .. } => None,
                _ => Some(self.local_place(*id, expr.span)),
            },
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                is_class_field,
                is_weak: false,
                ..
            } if matches!(
                self.resolve_ty(&receiver.ty),
                Ty::Struct { .. } | Ty::Class { .. }
            ) =>
            {
                let owner = self.stored_place(receiver)?;
                Some(if *is_class_field {
                    owner.class_field(*field_index)
                } else {
                    owner.field(*field_index)
                })
            }
            HirExprKind::TupleIndex { receiver, index } => {
                Some(self.stored_place(receiver)?.field(*index as usize))
            }
            _ => None,
        }
    }

    /// The stored string behind a view such as `text.utf8`.
    pub(super) fn viewed_text(&mut self, view: &HirExpr) -> Option<Place> {
        match &view.kind {
            HirExprKind::FieldAccess { receiver, .. }
                if self.resolve_ty(&receiver.ty) == Ty::String =>
            {
                self.stored_place(receiver)
            }
            _ => Some(self.stored_place(view)?.field(0)),
        }
    }

    /// Evaluate `expr` to take its payload. A variable gives its value up if
    /// this is the last use, so that the payload has no second owner. A field
    /// keeps it either way.
    pub(super) fn inspect(&mut self, expr: &HirExpr, name: &str) -> Option<Inspected> {
        if let Some(place) = self.stored_place(expr)
            && !place.is_local()
        {
            return Some(Inspected::stored(place));
        }
        let value = self.eval(expr)?;
        let ty = self.lower_ty(&expr.ty);
        Some(self.hold_value(value, ty, Some(name), expr.span))
    }

    /// Look into a value that is already evaluated, without taking a part of
    /// it. A last use still releases a variable early if that can run a user
    /// method.
    pub(super) fn inspect_value(&mut self, value: Operand, ty: &Ty, span: Span) -> Inspected {
        let ty = self.ctx.lower_ty(ty);
        match value {
            Operand::Copy(place)
                if !place.is_local() || !ty.release_is_observable(&self.ctx.module) =>
            {
                Inspected::stored(place)
            }
            value => self.hold_value(value, ty, None, span),
        }
    }

    pub(super) fn hold_value(
        &mut self,
        value: Operand,
        ty: MirType,
        name: Option<&str>,
        span: Span,
    ) -> Inspected {
        let slot = self.b.new_temp(ty.clone(), name.map(str::to_owned), span);
        self.b.set(slot, value, span);
        Inspected {
            place: Place::local(slot),
            owned: Some((slot, ty)),
        }
    }

    pub(super) fn owns_claim(&self, value: &Inspected) -> bool {
        let owned = value.owned.as_ref();
        owned.is_some_and(|(_, ty)| ty.needs_arc(&self.ctx.module))
    }

    pub(super) fn end_inspection(&mut self, value: &Inspected, span: Span) {
        if let Some((slot, ty)) = &value.owned {
            self.release_snapshot(*slot, ty, span);
        }
    }

    pub(super) fn forget(&mut self, value: &Inspected, span: Span) {
        if let Some((slot, _)) = value.owned {
            self.b.storage_dead(slot, span);
        }
    }

    pub(super) fn read_payload(
        &mut self,
        value: &Place,
        tag: u32,
        ty: MirType,
        span: Span,
    ) -> Operand {
        if ty.is_void() {
            return Operand::const_void();
        }
        let place = value.clone().variant_payload(tag, 0);
        Operand::move_local(self.read_projected_place(place, ty, None, span))
    }

    pub(super) fn take_inspected(
        &mut self,
        value: &Inspected,
        tag: u32,
        ty: MirType,
        span: Span,
    ) -> Operand {
        let payload = self.read_payload(&value.place, tag, ty, span);
        self.forget(value, span);
        payload
    }

    /// The stored collection that `receiver[index]` can read without another
    /// claim on it, or the stored string of a UTF-8 view. The index cannot
    /// change it and neither can the lookup.
    pub(super) fn index_in_place(
        &mut self,
        receiver: &HirExpr,
        ty: &Ty,
        index: &HirExpr,
    ) -> Option<Inspected> {
        if !only_reads(index) {
            return None;
        }
        let base = match ty {
            Ty::Array(_) => self.stored_place(receiver)?,
            Ty::Dict(..) => {
                let mty = self.ctx.lower_ty(ty);
                if !self.ctx.has_quiet_keys(&mty) {
                    return None;
                }
                let dict = self.stored_place(receiver)?;
                if dict.is_local() && mty.release_is_observable(&self.ctx.module) {
                    return None;
                }
                dict
            }
            _ if ty.is_well_known(WellKnown::Utf8View) => self.viewed_text(receiver)?,
            _ => return None,
        };
        Some(Inspected::stored(base))
    }
}
