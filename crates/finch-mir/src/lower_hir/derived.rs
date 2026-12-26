//! Structural synthesis. Equality, hashing, debugging and encoding all
//! enter an enum arm only after inspecting the tag of the active case.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{HirEnumCase, HirField};
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::hashing::hasher_state;
use crate::builder::MirBuilder;
use crate::ir::{BlockId, LocalId, MirCallee, MirType, Operand, Place, TerminatorKind};

pub(super) struct CaseArm<'pkg> {
    pub block: BlockId,
    pub case: &'pkg HirEnumCase,
    pub payload: Vec<Ty>,
}

impl<'pkg> LowerCtx<'pkg> {
    /// The implementation of a trait method for a concrete type.
    pub(super) fn witness(
        &mut self,
        (conformance, method): (WellKnown, WellKnown),
        ty: &Ty,
        type_args: &[Ty],
    ) -> Option<MirCallee> {
        self.resolve_trait_method_func(conformance.def_id(), method.def_id(), ty, type_args)
            .map(MirCallee::Direct)
    }

    /// The elements of a collection as an array. A dictionary has an array of
    /// keys and one of values. Both follow the slots of the same immutable
    /// value, so an index means the same entry in each.
    pub(super) fn snapshot(
        &mut self,
        b: &mut MirBuilder,
        source: Place,
        ty: &Ty,
        span: Span,
    ) -> (Place, Option<Place>) {
        let mut array = |symbol, element| {
            let ty = MirType::array(self.lower_ty(element));
            let source = vec![Operand::Copy(source.clone())];
            Place::local(b.runtime_value(symbol, source, ty, span))
        };
        match ty {
            Ty::Set(element) => (array(symbols::RT_SET_TO_ARRAY, element), None),
            Ty::Dict(key, value) => (
                array(symbols::RT_DICT_KEYS_ARRAY, key),
                Some(array(symbols::RT_DICT_VALUES_ARRAY, value)),
            ),
            _ => (source, None),
        }
    }

    pub(super) fn record_fields(&mut self, ty: &Ty, span: Span) -> Vec<(&'pkg HirField, Ty)> {
        let Ty::Struct { def, .. } = ty else {
            self.emit_internal_error("expected a struct for field synthesis", span);
            return Vec::new();
        };
        let Some(record) = self.structs.get(def).copied() else {
            self.emit_internal_error("missing struct for field synthesis", span);
            return Vec::new();
        };
        let subst = self.build_owner_subst(ty);
        record
            .fields
            .iter()
            .map(|field| (field, self.resolve_ty(&field.ty, &subst, Some(ty))))
            .collect()
    }

    /// Create one block per declared case, with the concrete payload types
    /// visible in that block. The two built-in shorthands use the same cases.
    pub(super) fn case_arms(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        tag: LocalId,
        span: Span,
    ) -> Vec<CaseArm<'pkg>> {
        let Some(record) = ty.nominal_def().and_then(|id| self.enums.get(&id).copied()) else {
            self.emit_internal_error("missing enum for case synthesis", span);
            return Vec::new();
        };
        let subst = self.build_owner_subst(ty);
        let mut arms = Vec::with_capacity(record.cases.len());
        let mut branches = Vec::with_capacity(record.cases.len());
        for case in &record.cases {
            let block = b.new_block();
            branches.push((i128::from(case.tag), block));
            let payload = case
                .payload
                .iter()
                .map(|field| self.resolve_ty(field, &subst, Some(ty)))
                .collect();
            arms.push(CaseArm {
                block,
                case,
                payload,
            });
        }
        let invalid = b.new_block();
        b.switch_int(Operand::move_local(tag), branches, invalid, span);
        b.switch_to_block(invalid);
        b.terminate(TerminatorKind::Unreachable, span);
        arms
    }

    pub(super) fn emit_synth_hashable(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let (value, hasher) = (LocalId::new(1), LocalId::new(2));
        self.emit_hash_fields(b, &hasher_state(hasher), value.into(), ty, span);
        b.return_value(Operand::const_void(), span);
    }

    /// Hash a struct or an enum, field by field, into `state`.
    pub(super) fn emit_hash_fields(
        &mut self,
        b: &mut MirBuilder,
        state: &Place,
        value: Place,
        ty: &Ty,
        span: Span,
    ) {
        match ty {
            // A boxed built-in must hash identically to a direct call.
            Ty::Void
            | Ty::Never
            | Ty::Bool
            | Ty::Int(_)
            | Ty::String
            | Ty::Array(_)
            | Ty::Set(_)
            | Ty::Optional(_) => {
                self.emit_hash_value(b, state, Operand::Copy(value), ty, None, span);
            }
            Ty::Struct { .. } => {
                for (index, (_, field)) in self.record_fields(ty, span).into_iter().enumerate() {
                    self.emit_hash_value(
                        b,
                        state,
                        Operand::Copy(value.clone().field(index)),
                        &field,
                        None,
                        span,
                    );
                }
            }
            Ty::Enum { .. } => {
                let tag = b.tag(value.clone(), span);
                let done = b.new_block();
                for arm in self.case_arms(b, ty, tag, span) {
                    b.switch_to_block(arm.block);
                    let tag = Operand::const_u64(u64::from(arm.case.tag));
                    self.hash_word(b, state, tag, span);
                    for (index, field) in arm.payload.iter().enumerate() {
                        let payload = value.clone().variant_payload(arm.case.tag, index);
                        self.emit_hash_value(b, state, Operand::Copy(payload), field, None, span);
                    }
                    b.goto(done, span);
                }
                b.switch_to_block(done);
            }
            _ => self.emit_internal_error("unsupported type for Hashable synthesis", span),
        }
    }

    pub(super) fn emit_synth_debug(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let value = Place::local(LocalId::new(1));
        let acc = b.new_local(MirType::String, true, Some("dbg".into()), span);
        match ty {
            Ty::Struct { def, .. } => {
                let name = self.package.def_name(*def);
                b.set(acc, Operand::const_str(format!("{name}(")), span);
                for (index, (field, field_ty)) in
                    self.record_fields(ty, span).into_iter().enumerate()
                {
                    let sep = if index == 0 { "" } else { ", " };
                    self.append_str_const(b, acc, format!("{sep}{}: ", field.name), span);
                    let op = Operand::Copy(value.clone().field(index));
                    let text = self.emit_debug_with_cancel(b, op, &field_ty, None, span);
                    self.append_str_local(b, acc, text, span);
                }
                self.append_str_const(b, acc, ")".into(), span);
            }
            Ty::Enum { def, .. } => {
                let name = self.package.def_name(*def);
                let tag = b.tag(value.clone(), span);
                let done = b.new_block();
                for arm in self.case_arms(b, ty, tag, span) {
                    b.switch_to_block(arm.block);
                    let open = if arm.payload.is_empty() { "" } else { "(" };
                    let prefix = format!("{name}.{}{open}", arm.case.name);
                    b.set(acc, Operand::const_str(prefix), span);
                    for (index, field) in arm.payload.iter().enumerate() {
                        if index > 0 {
                            self.append_str_const(b, acc, ", ".into(), span);
                        }
                        let op = Operand::Copy(value.clone().variant_payload(arm.case.tag, index));
                        let text = self.emit_debug_with_cancel(b, op, field, None, span);
                        self.append_str_local(b, acc, text, span);
                    }
                    if !arm.payload.is_empty() {
                        self.append_str_const(b, acc, ")".into(), span);
                    }
                    b.goto(done, span);
                }
                b.switch_to_block(done);
            }
            _ => self.emit_internal_error("unsupported type for Debug synthesis", span),
        }
        b.return_value(Operand::move_local(acc), span);
    }
}
