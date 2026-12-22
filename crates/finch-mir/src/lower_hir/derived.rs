//! Structural synthesis. Equality, hashing, debugging and encoding all
//! enter an enum arm only after inspecting the tag of the active case.

use finch_diagnostics::Span;
use finch_sema::Ty;
use finch_sema::hir::{HirEnumCase, HirField};

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::{BlockId, LocalId, MirConst, MirType, Operand, Place, Rvalue, TerminatorKind};

pub(super) struct CaseArm<'pkg> {
    pub block: BlockId,
    pub case: &'pkg HirEnumCase,
    pub payload: Vec<Ty>,
}

impl<'pkg> LowerCtx<'pkg> {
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
        let value = Place::local(LocalId::new(1));
        let hasher = LocalId::new(2);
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
                self.emit_hash_value(b, hasher, Operand::Copy(value), ty, None, span);
            }
            Ty::Struct { .. } => {
                for (index, (_, field)) in self.record_fields(ty, span).into_iter().enumerate() {
                    self.emit_hash_value(
                        b,
                        hasher,
                        Operand::Copy(value.clone().field(index)),
                        &field,
                        None,
                        span,
                    );
                }
            }
            Ty::Enum { .. } => {
                let tag = b.new_temp(MirType::i64(), None, span);
                b.assign(tag, Rvalue::Discriminant(value.clone()), span);
                let done = b.new_block();
                for arm in self.case_arms(b, ty, tag, span) {
                    b.switch_to_block(arm.block);
                    self.emit_hasher_mix_u64(
                        b,
                        hasher,
                        Operand::Const(MirConst::Int {
                            value: i128::from(arm.case.tag),
                            bits: 64,
                            signed: false,
                        }),
                        span,
                    );
                    for (index, field) in arm.payload.iter().enumerate() {
                        let payload = value.clone().variant_payload(arm.case.tag, index);
                        self.emit_hash_value(b, hasher, Operand::Copy(payload), field, None, span);
                    }
                    b.goto(done, span);
                }
                b.switch_to_block(done);
            }
            _ => self.emit_internal_error("unsupported type for Hashable synthesis", span),
        }
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_void()),
            span,
        );
        b.ret(span);
    }

    pub(super) fn emit_synth_debug(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let value = Place::local(LocalId::new(1));
        let acc = b.new_local(MirType::String, true, Some("dbg".into()), span);
        match ty {
            Ty::Struct { def, .. } => {
                let name = self.package.def_name(*def);
                b.assign(
                    acc,
                    Rvalue::Use(Operand::const_str(format!("{name}("))),
                    span,
                );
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
                let tag = b.new_temp(MirType::i64(), None, span);
                b.assign(tag, Rvalue::Discriminant(value.clone()), span);
                let done = b.new_block();
                for arm in self.case_arms(b, ty, tag, span) {
                    b.switch_to_block(arm.block);
                    let open = if arm.payload.is_empty() { "" } else { "(" };
                    let prefix = format!("{name}.{}{open}", arm.case.name);
                    b.assign(acc, Rvalue::Use(Operand::const_str(prefix)), span);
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
        b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(acc)),
            span,
        );
        b.ret(span);
    }

    /// The text of an `IOError`, and the only place that chooses it. A case
    /// that carries a message shows that message.
    pub(super) fn emit_io_error_description(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let value = Place::local(LocalId::new(1));
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(value.clone()), span);
        for arm in self.case_arms(b, ty, tag, span) {
            b.switch_to_block(arm.block);
            let text = match arm.case.name.as_str() {
                "closed" => Operand::const_str("stream closed"),
                "unsupported" => Operand::const_str("unsupported I/O operation"),
                "limitExceeded" => Operand::const_str("byte limit exceeded"),
                "notFound" => Operand::const_str("not found"),
                "other" => Operand::Copy(value.clone().variant_payload(arm.case.tag, 0)),
                _ => {
                    self.emit_internal_error("missing text for an `IOError` case", span);
                    Operand::const_str("")
                }
            };
            b.assign(LocalId::RETURN_PLACE, Rvalue::Use(text), span);
            b.ret(span);
        }
    }
}
