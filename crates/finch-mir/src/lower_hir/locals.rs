//! The storage of source variables: slots, the cells that closures share,
//! captures and the results of `par let`.

use finch_diagnostics::Span;
use finch_sema::{HirParam, LocalId as SemaLocalId, Ty};

use super::fn_lower::{FnLowerer, LocalBinding};
use crate::ir::{LocalId, MirType, Operand, Place, Rvalue};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Allocates MIR storage for a semantic local if not already bound.
    pub fn ensure_local(&mut self, sema_id: SemaLocalId, span: Span) -> LocalBinding {
        if let Some(existing) = self.locals.get(&sema_id).cloned() {
            return existing;
        }
        let meta = self.hir_locals_meta.get(&sema_id).cloned();
        let ty = self
            .local_tys
            .get(&sema_id)
            .cloned()
            .or_else(|| meta.as_ref().map(|m| self.resolve_ty(&m.ty)))
            .unwrap_or(Ty::Void);
        let mty = self.ctx.lower_ty(&ty);
        let needs_box = meta.as_ref().is_some_and(|m| m.needs_mutable_box);
        let name = meta.as_ref().map(|m| m.name.clone());

        let binding = if meta.as_ref().is_some_and(|m| m.is_temporary) {
            LocalBinding::Direct(self.b.new_temp(mty, name, span))
        } else if needs_box {
            let box_class = self.ctx.ensure_mutable_box_class(mty);
            let box_local = self
                .b
                .new_local(MirType::Class(box_class), false, name, span);
            LocalBinding::MutableBox {
                box_local,
                box_class,
            }
        } else {
            let lid = self.b.new_local(mty, true, name, span);
            LocalBinding::Direct(lid)
        };
        if let LocalBinding::Direct(slot)
        | LocalBinding::MutableBox {
            box_local: slot, ..
        } = binding
        {
            self.track_binding(slot);
        }
        self.locals.insert(sema_id, binding.clone());
        self.local_tys.insert(sema_id, ty);
        binding
    }

    /// Initializes a semantic local binding with an evaluated operand.
    pub fn init_local(&mut self, sema_id: SemaLocalId, val: Operand, span: Span) {
        let binding = self.ensure_local(sema_id, span);
        match binding {
            LocalBinding::Direct(lid) => {
                self.b.set(lid, val, span);
            }
            LocalBinding::MutableBox {
                box_local,
                box_class,
                ..
            } => {
                self.b.assign(
                    box_local,
                    Rvalue::AllocClass {
                        class_id: box_class,
                        fields: vec![val],
                    },
                    span,
                );
            }
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
            } => {
                let place = self.capture_place(env_local, field_idx, is_boxed, span);
                self.b.set(place, val, span);
            }
            LocalBinding::ParLet { slot } => {
                self.b.set(slot.value_local, val, span);
            }
            LocalBinding::InitSelf { .. } => {}
        }
    }

    /// Functions and closures use the same storage for a captured parameter.
    pub(super) fn bind_parameter(&mut self, param: &HirParam, source: LocalId) {
        if self
            .hir_locals_meta
            .get(&param.local_id)
            .is_some_and(|m| m.needs_mutable_box)
        {
            self.init_local(param.local_id, Operand::copy_local(source), param.span);
        } else {
            self.locals
                .insert(param.local_id, LocalBinding::Direct(source));
        }
    }

    fn capture_place(&mut self, env: LocalId, field: usize, boxed: bool, span: Span) -> Place {
        let capture = Place::local(env).class_field(field);
        if !boxed {
            return capture;
        }
        // The environment owns this immutable link for the entire call.
        // Read and write a plain value through it without acquiring another
        // claim on the cell at every access, including across a suspended RHS.
        let value = capture.class_field(0);
        if self
            .ctx
            .module
            .place_ty_ref(self.b.func(), &value)
            .is_some_and(MirType::is_plain_scalar)
        {
            return value;
        }
        Place::local(self.load_captured_box(env, field, span)).class_field(0)
    }

    /// Resolve storage once for reads, writes and compound updates.
    pub(super) fn local_place(&mut self, id: SemaLocalId, span: Span) -> Place {
        match self.ensure_local(id, span) {
            LocalBinding::Direct(local) => Place::local(local),
            LocalBinding::MutableBox { box_local, .. } => Place::local(box_local).class_field(0),
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
            } => self.capture_place(env_local, field_idx, is_boxed, span),
            LocalBinding::ParLet { slot } => {
                let interrupted =
                    if self.b.func().is_cancellable || self.result_return_err_info().is_some() {
                        Some(self.make_cancel_block(span))
                    } else {
                        None
                    };
                Place::local(
                    self.b
                        .emit_par_let_read(&slot, interrupted, interrupted, span),
                )
            }
            LocalBinding::InitSelf { whole, built, .. } => {
                if !built && self.is_live() {
                    self.emit_internal_error("`self` is used before it is built", span);
                }
                Place::local(whole)
            }
        }
    }

    pub fn read_local(&mut self, id: SemaLocalId, span: Span) -> Operand {
        let place = self.local_place(id, span);
        if place.is_local() {
            return Operand::Copy(place);
        }
        let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
            self.emit_internal_error("missing type for captured local", span);
            return Operand::const_void();
        };
        Operand::move_local(self.read_projected_place(place, ty, None, span))
    }

    /// Transfer the claim before ARC plans cleanup. A `par let` must first
    /// join its child, then move the resolved slot just like an ordinary let.
    /// Reads through a box or capture already produce an owned temporary.
    pub(super) fn take_local(&mut self, id: SemaLocalId, span: Span) -> Operand {
        let value = self.read_local(id, span);
        // A projected read owns a copy. The old mutable capture cell is
        // itself a sender alias. Sema also invalidates all closures still
        // holding that cell and marks subsequent assignments as fresh.
        if let Some(LocalBinding::MutableBox { box_local, .. }) = self.locals.get(&id)
            && self
                .hir_locals_meta
                .get(&id)
                .is_some_and(|local| local.cell_rebindings.is_some())
        {
            self.b.storage_dead(*box_local, span);
        }
        match value {
            Operand::Copy(place) if place.is_local() => Operand::Move(place),
            owned => owned,
        }
    }

    pub fn load_captured_box(
        &mut self,
        env_local: LocalId,
        field_idx: usize,
        span: Span,
    ) -> LocalId {
        let box_place = Place::local(env_local).class_field(field_idx);
        let box_ty = self
            .ctx
            .module
            .place_ty(self.b.func(), &box_place)
            .unwrap_or(MirType::RawPtr);
        self.read_projected_place(box_place, box_ty, Some("cap_box".into()), span)
    }
}
