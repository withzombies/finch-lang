//! `self` in an explicit `init`. Each field has a slot of its own until the
//! front end says that the value is complete.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty};

use super::fn_lower::{FnLowerer, LocalBinding};
use crate::ir::{AggregateKind, LocalId, MirType, Operand, Place, Rvalue, StatementKind};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// A default is a checked expression in its declaring type. The constant
    /// table alone cannot represent constructor calls or optional payloads.
    pub(super) fn declared_default(
        &mut self,
        field: &finch_sema::hir::HirField,
    ) -> Option<Operand> {
        if let Some(expr) = &field.default_expr {
            Some(self.lower_expr(expr))
        } else {
            field.default_const.as_ref().map(|value| {
                let ty = self.resolve_ty(&field.ty);
                self.lower_expr(&HirExpr::from_const(value, ty, field.span))
            })
        }
    }

    /// Explicit initializers see every declaration default before their body.
    /// The same slot setup applies to value types, classes and actors.
    pub(super) fn setup_init_self(
        &mut self,
        self_id: SemaLocalId,
        owner_ty: Option<&Ty>,
        span: Span,
    ) {
        let Some(owner) = owner_ty else { return };
        let (ty, fields) = match owner {
            Ty::Struct { def, args } => (
                MirType::Struct(self.ctx.ensure_struct(*def, args)),
                self.ctx.structs.get(def).copied().map(|s| &s.fields),
            ),
            Ty::Class { def, args } => (
                MirType::Class(self.ctx.ensure_class(*def, args)),
                self.ctx.classes.get(def).copied().map(|c| &c.fields),
            ),
            _ => {
                let ty = self.ctx.lower_ty(owner);
                let lid = self.b.new_local(ty, true, Some("self".into()), span);
                self.locals.insert(self_id, LocalBinding::Direct(lid));
                return;
            }
        };
        let Some(fields) = fields else {
            self.emit_internal_error("missing field declarations for initializer", span);
            return;
        };
        let mut field_locals = Vec::with_capacity(fields.len());
        for field in fields {
            let field_ty = self.lower_ty(&field.ty);
            let local = self.b.new_local(
                field_ty,
                true,
                Some(format!("self_{}", field.name)),
                field.span,
            );
            if field.is_weak {
                self.b.func_mut().locals[local.index()].is_weak = true;
            }
            if let Some(op) = self.declared_default(field) {
                if !self.is_live() {
                    return;
                }
                if field.is_weak {
                    self.b.emit(
                        StatementKind::WeakStore {
                            dest: Place::local(local),
                            value: op,
                        },
                        field.span,
                    );
                } else {
                    self.b.set(local, op, field.span);
                }
            }
            field_locals.push(local);
        }
        self.locals.insert(
            self_id,
            LocalBinding::InitSelf {
                whole: self.b.new_local(ty, true, Some("self".into()), span),
                field_locals,
                built: false,
            },
        );
        self.build_self_at(span);
    }

    /// Until an initializer has built the whole value, each field lives in
    /// its own slot. Accessing one cannot force a read of uninitialized siblings.
    pub(super) fn init_field_slot(&self, receiver: &HirExpr, index: usize) -> Option<LocalId> {
        let HirExprKind::Local(id) = receiver.kind else {
            return None;
        };
        let LocalBinding::InitSelf {
            field_locals,
            built: false,
            ..
        } = self.locals.get(&id)?
        else {
            return None;
        };
        field_locals.get(index).copied()
    }

    /// The front end has found the statements after which `self` has to be
    /// one value. They also come before every loop and branch that uses it.
    pub(super) fn build_self_at(&mut self, completion: Span) {
        if self.is_init
            && self.is_live()
            && let Some(id) = self.self_sema_local
            && !self.self_is_built()
            && let Some(meta) = self.hir_locals_meta.get(&id)
            && meta.first_stores.iter().any(|s| s.span == completion)
            && let Some(LocalBinding::InitSelf { whole, .. }) = self.locals.get(&id)
        {
            let whole = *whole;
            self.assemble_self(whole, completion);
            self.set_self_built(true);
        }
    }

    /// Put the fields of an initializer together in `whole`.
    pub(super) fn assemble_self(&mut self, whole: LocalId, span: Span) {
        let Some(LocalBinding::InitSelf { field_locals, .. }) =
            self.self_sema_local.and_then(|id| self.locals.get(&id))
        else {
            return;
        };
        let field_locals = field_locals.clone();
        let mut fields = Vec::with_capacity(field_locals.len());
        for slot in field_locals {
            let decl = &self.b.func().locals[slot.index()];
            if decl.is_weak {
                let field_ty = decl.ty.clone();
                let loaded = self
                    .b
                    .compute(field_ty, Rvalue::WeakLoad(Place::local(slot)), span);
                fields.push(Operand::move_local(loaded));
            } else {
                fields.push(Operand::copy_local(slot));
            }
        }
        let value = match self.b.func().locals[whole.index()].ty {
            MirType::Class(class_id) => Rvalue::AllocClass { class_id, fields },
            MirType::Struct(id) => Rvalue::Aggregate {
                kind: AggregateKind::Struct(id),
                operands: fields,
            },
            _ => {
                self.emit_internal_error("an initializer needs a struct or a class", span);
                return;
            }
        };
        self.b.assign(whole, value, span);
    }

    pub(super) fn self_is_built(&self) -> bool {
        self.self_sema_local
            .and_then(|id| self.locals.get(&id))
            .is_some_and(|binding| matches!(binding, LocalBinding::InitSelf { built: true, .. }))
    }

    /// Code is lowered in source order. A branch starts with the state
    /// before it, not with the one that the previous branch left.
    pub(super) fn set_self_built(&mut self, value: bool) {
        if let Some(LocalBinding::InitSelf { built, .. }) =
            self.self_sema_local.and_then(|id| self.locals.get_mut(&id))
        {
            *built = value;
        }
    }
}
