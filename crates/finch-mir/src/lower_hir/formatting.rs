//! Value, width, precision and then conversion, each evaluated exactly once.
//! Locals holding partial values are ordinary MIR temporaries, so the standard
//! ARC and cancellation passes release them on early returns.

use finch_abi::{builtins::BuiltinId, formatting::FormatFlags, symbols};
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown, hir::HirFormatField};

use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};
use super::{LowerCtx, fn_lower::FnLowerer};
use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, LocalId, MirCallee, MirType, Operand, Place, Rvalue,
    TrapReason,
};

pub(super) struct FieldOptions {
    flags: FormatFlags,
    fill: String,
    width: Operand,
    precision: Operand,
}

impl Default for FieldOptions {
    fn default() -> Self {
        Self {
            flags: FormatFlags::default(),
            fill: " ".to_owned(),
            width: Operand::const_i64(0),
            precision: Operand::const_i64(-1),
        }
    }
}

impl FieldOptions {
    /// Integers cross the ABI in a 64-bit slot. Widen with the *source*
    /// signedness and communicate the interpretation of the bits separately.
    pub(super) fn emit(
        mut self,
        builder: &mut MirBuilder,
        value: Operand,
        ty: &Ty,
        span: Span,
    ) -> LocalId {
        let (id, operand) = match ty {
            Ty::Int(kind) => {
                self.flags.unsigned = !kind.is_signed();
                let widened = if kind.bits() == 64 && kind.is_signed() {
                    value
                } else {
                    let tmp =
                        builder.compute(MirType::i64(), Rvalue::int_cast(64, true, value), span);
                    Operand::move_local(tmp)
                };
                (BuiltinId::rt_format_int, widened)
            }
            Ty::Float64 => (BuiltinId::rt_format_float, value),
            _ => (BuiltinId::rt_format_text, value),
        };
        let fill = builder.save(Operand::const_str(self.fill), MirType::String, span);
        let output = builder.new_temp(MirType::String, Some("formatted".into()), span);
        builder.call_next(
            MirCallee::Builtin(id),
            vec![
                operand,
                Operand::const_i64(self.flags.encode()),
                Operand::move_local(fill),
                self.width,
                self.precision,
            ],
            Some(Place::local(output)),
            span,
        );
        output
    }
}

impl FnLowerer<'_, '_> {
    /// Snapshot a field operand before any later expression can mutate the binding.
    fn field_operand(&mut self, expr: &HirExpr) -> Option<Operand> {
        let value = self.lower_expr(expr);
        if !self.is_live() {
            return None;
        }
        if matches!(value, Operand::Const(_)) {
            return Some(value);
        }
        let ty = self.lower_ty(&expr.ty);
        let local = self.b.save(value, ty, expr.span);
        Some(Operand::move_local(local))
    }

    fn check_dimension(&mut self, value: &Operand, name: &str, span: Span) {
        let Some(place) = value.place() else { return };
        let valid = self.b.test(
            BinaryOp::Ge,
            Operand::Copy(place.clone()),
            Operand::const_i64(0),
            span,
        );
        let ok = self.b.new_block();
        let fail = self.b.new_block();
        self.b.branch(Operand::move_local(valid), ok, fail, span);
        self.b.switch_to_block(fail);
        self.emit_assert_fail_call(
            symbols::RT_PRECONDITION_FAIL,
            format!("f-string {name} must be nonnegative"),
            span,
        );
        self.b.trap(TrapReason::PreconditionFailed, span);
        self.b.switch_to_block(ok);
    }

    pub(super) fn lower_format_field(&mut self, field: &HirFormatField) -> Option<LocalId> {
        let value = self.field_operand(&field.value)?;
        let spec = &field.spec;
        let mut options = FieldOptions {
            flags: FormatFlags {
                align: spec.align.map_or(0, |(c, _)| c as u8),
                sign: spec.sign.map_or(0, |(c, _)| c as u8),
                kind: spec.kind.map_or(0, |(c, _)| c as u8),
                group: spec.group.map_or(0, |(c, _)| c as u8),
                alternate: spec.alternate.is_some(),
                zero: spec.zero.is_some(),
                ..FormatFlags::default()
            },
            ..FieldOptions::default()
        };
        if let Some((fill, _)) = &spec.fill {
            options.fill = fill.clone();
        } else if options.flags.zero {
            options.fill = "0".to_owned();
        }
        if let Some(width) = &field.width {
            options.width = self.field_operand(width)?;
        }
        if let Some(precision) = &field.precision {
            options.precision = self.field_operand(precision)?;
        }
        if let Some(width) = &field.width {
            self.check_dimension(&options.width, "width", width.span);
        }
        if let Some(precision) = &field.precision {
            self.check_dimension(&options.precision, "precision", precision.span);
        }
        let ty = self.resolve_ty(&field.value.ty);
        // A generic Display bound only promises text, even when instantiated
        // with an integer. Use the statically checked presentation category.
        // A field without a format takes the shorter conversion below.
        if spec.colon.is_some()
            && field.conversion.is_none()
            && matches!(field.value.ty, Ty::Int(_) | Ty::Float64)
        {
            return Some(options.emit(&mut self.b, value, &ty, field.span));
        }
        let text = if field.uses_debug() {
            self.emit_debug_string(value, &ty, field.value.span)
        } else {
            self.emit_to_string(value, &ty, field.value.span)
        };
        if spec.colon.is_none() {
            return Some(text);
        }
        Some(options.emit(
            &mut self.b,
            Operand::move_local(text),
            &Ty::String,
            field.span,
        ))
    }

    pub(super) fn emit_debug_string(&mut self, value: Operand, ty: &Ty, span: Span) -> LocalId {
        let cancel = self.cleanup_edge(span);
        self.ctx
            .emit_debug_with_cancel(&mut self.b, value, ty, cancel, span)
    }

    pub(super) fn diagnostic_value(&mut self, value: Operand, ty: &Ty, span: Span) -> LocalId {
        let text = self.emit_debug_string(value, ty, span);
        let mut options = FieldOptions::default();
        options.flags.diagnostic = true;
        options.emit(&mut self.b, Operand::move_local(text), &Ty::String, span)
    }
}

impl LowerCtx<'_> {
    /// Shared by synthesized Debug, explicit debugDescription calls, generic
    /// trait dispatch, and the !r and label conversions of formatted fields.
    pub(super) fn emit_debug_with_cancel(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        match ty {
            Ty::String => {
                let mut options = FieldOptions::default();
                options.flags.quote = true;
                options.emit(b, op, ty, span)
            }
            _ if ty.is_unicode_scalar() => {
                let text = self.emit_to_string_with_cancel(b, op, ty, cancel, span);
                self.emit_debug_with_cancel(b, Operand::move_local(text), &Ty::String, cancel, span)
            }
            Ty::Array(_) | Ty::Set(_) | Ty::Dict(..) => {
                self.debug_collection(b, op, ty, cancel, span)
            }
            Ty::Optional(_) | Ty::Result { .. } => self.debug_variant(b, op, ty, cancel, span),
            Ty::Void => b.save(Operand::const_str("()"), MirType::String, span),
            _ => {
                let method = (WellKnown::Debug, WellKnown::DebugDescriptionMethod);
                if let Some(describe) = self.text_method(method, ty) {
                    Self::call_description(b, describe, op, cancel, span)
                } else {
                    self.emit_report_with_cancel(b, op, ty, cancel, span)
                }
            }
        }
    }

    /// A failed expectation and an error from `main` accept any type, so the
    /// checker has not proved this bound. `BodyError<E>` prints only when `E`
    /// does.
    fn text_method(&mut self, method: (WellKnown, WellKnown), ty: &Ty) -> Option<MirCallee> {
        if !matches!(ty, Ty::Existential { .. }) && !self.concrete_bound(ty, method.0.def_id()) {
            return None;
        }
        self.witness(method, ty, &[])
    }

    /// Text for an error that leaves `main` or an operand of `#expect`. Both
    /// accept any type, so one with neither `Display` nor `Debug` shows its
    /// name. A field of an f-string never gets here without one of them.
    pub(super) fn emit_report_with_cancel(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        match ty {
            Ty::String | Ty::Bool | Ty::Int(_) | Ty::Float64 => {
                self.emit_to_string_with_cancel(b, op, ty, cancel, span)
            }
            _ if ty.is_unicode_scalar() => self.emit_to_string_with_cancel(b, op, ty, cancel, span),
            Ty::Array(_)
            | Ty::Set(_)
            | Ty::Dict(..)
            | Ty::Optional(_)
            | Ty::Result { .. }
            | Ty::Void => self.emit_debug_with_cancel(b, op, ty, cancel, span),
            _ => {
                let methods = [
                    (WellKnown::Display, WellKnown::DisplayDescriptionMethod),
                    (WellKnown::Debug, WellKnown::DebugDescriptionMethod),
                ];
                for method in methods {
                    if let Some(describe) = self.text_method(method, ty) {
                        return Self::call_description(b, describe, op, cancel, span);
                    }
                }
                let name = Operand::const_str(self.package.display_ty(ty));
                b.save(name, MirType::String, span)
            }
        }
    }

    fn call_description(
        b: &mut MirBuilder,
        describe: MirCallee,
        value: Operand,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let out = b.new_temp(MirType::String, None, span);
        b.call_finch(describe, vec![value], Some(out.into()), cancel, span);
        out
    }

    fn debug_variant(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let (first, second) = match ty {
            Ty::Optional(value) => (
                (OPT_NONE_TAG, "nil", None),
                (OPT_SOME_TAG, "some", Some(value.as_ref())),
            ),
            Ty::Result { ok, err } => (
                (RES_OK_TAG, "ok", Some(ok.as_ref())),
                (RES_ERR_TAG, "err", Some(err.as_ref())),
            ),
            _ => return self.emit_report_with_cancel(b, op, ty, cancel, span),
        };
        let source = b.save(op, self.lower_ty(ty), span);
        let tag = b.tag(source, span);
        let result = b.new_local(MirType::String, true, None, span);
        let left = b.new_block();
        let right = b.new_block();
        let done = b.new_block();
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(first.0), left)],
            right,
            span,
        );
        for (block, (tag, name, inner)) in [(left, first), (right, second)] {
            b.switch_to_block(block);
            b.set(result, Operand::const_str(name), span);
            if let Some(inner) = inner {
                self.append_str_const(b, result, "(".into(), span);
                let value = Operand::payload(source, tag);
                let rendered = self.emit_debug_with_cancel(b, value, inner, cancel, span);
                self.append_str_local(b, result, rendered, span);
                self.append_str_const(b, result, ")".into(), span);
            }
            b.goto(done, span);
        }
        b.switch_to_block(done);
        result
    }

    fn debug_collection(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let (Ty::Array(item) | Ty::Set(item) | Ty::Dict(item, _)) = ty else {
            return self.emit_to_string_with_cancel(b, op, ty, cancel, span);
        };
        let source = b.save(op, self.lower_ty(ty), span);
        let (items, values) = self.snapshot(b, source.into(), ty, span);
        let result = b.new_local(MirType::String, true, None, span);
        let count = b.array_length(items.clone(), span);
        let empty_bb = b.new_block();
        let non_empty_bb = b.new_block();
        let done_bb = b.new_block();
        b.switch_int(
            Operand::copy_local(count),
            vec![(0, empty_bb)],
            non_empty_bb,
            span,
        );

        b.switch_to_block(empty_bb);
        b.set(result, Operand::const_str("[]"), span);
        b.goto(done_bb, span);

        b.switch_to_block(non_empty_bb);
        let parts_ty = MirType::array(MirType::String);
        let parts = b.new_local(parts_ty.clone(), true, None, span);
        let init_parts = b.runtime_value(
            symbols::RT_ARRAY_NEW,
            vec![Operand::copy_local(count)],
            parts_ty.clone(),
            span,
        );
        b.set(parts, Operand::move_local(init_parts), span);
        let colon = matches!(ty, Ty::Dict(..))
            .then(|| b.save(Operand::const_str(": "), MirType::String, span));

        let scan = b.count(Operand::const_i64(0), count, span);
        let item_value = Operand::Copy(items.index(scan.index));
        let mut entry = self.emit_debug_with_cancel(b, item_value, item, cancel, span);
        if let (Some(values), Some(colon), Ty::Dict(_, value_ty)) = (values, colon, ty) {
            let with_colon = b.runtime_value(
                symbols::RT_STRING_CONCAT,
                vec![Operand::move_local(entry), Operand::copy_local(colon)],
                MirType::String,
                span,
            );
            let value = Operand::Copy(values.index(scan.index));
            let rendered_val = self.emit_debug_with_cancel(b, value, value_ty, cancel, span);
            entry = b.runtime_value(
                symbols::RT_STRING_CONCAT,
                vec![
                    Operand::move_local(with_colon),
                    Operand::move_local(rendered_val),
                ],
                MirType::String,
                span,
            );
        }
        let pushed = b.runtime_value(
            symbols::RT_ARRAY_PUSH,
            vec![
                Operand::move_local(parts),
                Operand::move_local(entry),
                Operand::NULL,
            ],
            parts_ty,
            span,
        );
        b.set(parts, Operand::move_local(pushed), span);
        b.advance(&scan, span);
        b.poll_or_cancel(scan.header, cancel, span);

        b.switch_to_block(scan.done);
        let sep = b.save(Operand::const_str(", "), MirType::String, span);
        let body = b.runtime_value(
            symbols::RT_ARRAY_JOIN_STRINGS,
            vec![Operand::move_local(parts), Operand::move_local(sep)],
            MirType::String,
            span,
        );
        b.set(result, Operand::const_str("["), span);
        self.append_str_local(b, result, body, span);
        self.append_str_const(b, result, "]".to_owned(), span);
        b.goto(done_bb, span);

        b.switch_to_block(done_bb);
        result
    }

    pub(super) fn append_str_const(
        &self,
        b: &mut MirBuilder,
        text: LocalId,
        more: String,
        span: Span,
    ) {
        let more = b.save(Operand::const_str(more), MirType::String, span);
        self.append_str_local(b, text, more, span);
    }

    pub(super) fn append_str_local(
        &self,
        b: &mut MirBuilder,
        text: LocalId,
        more: LocalId,
        span: Span,
    ) {
        let args = vec![Operand::move_local(text), Operand::move_local(more)];
        let joined = b.runtime_value(symbols::RT_STRING_CONCAT, args, MirType::String, span);
        b.set(text, Operand::move_local(joined), span);
    }

    /// The text of a type that has `Display`.
    pub(super) fn emit_to_string_with_cancel(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let string = MirType::String;
        match ty {
            Ty::String => b.save(op, string, span),
            Ty::Int(kind) if kind.is_signed() => {
                let value = if kind.bits() == 64 {
                    op
                } else {
                    let wide = Rvalue::int_cast(64, true, op);
                    Operand::move_local(b.compute(MirType::i64(), wide, span))
                };
                b.runtime_value(symbols::RT_STRING_FROM_I64, vec![value], string, span)
            }
            Ty::Int(_) | Ty::Float64 => FieldOptions::default().emit(b, op, ty, span),
            Ty::Bool => b.runtime_value(symbols::RT_STRING_FROM_BOOL, vec![op], string, span),
            // No value of this type exists, so no path prints this.
            Ty::Never => b.save(Operand::const_str(""), string, span),
            _ if ty.is_unicode_scalar() => {
                let scalars = Rvalue::Aggregate {
                    kind: AggregateKind::Array(MirType::u32()),
                    operands: vec![op],
                };
                let array = self.lower_ty(&Ty::array(ty.clone()));
                let scalars = b.compute(array, scalars, span);
                let make = MirCallee::Builtin(BuiltinId::rt_text_from_scalars);
                b.call_value(make, vec![Operand::move_local(scalars)], string, span)
            }
            _ => {
                let display = (WellKnown::Display, WellKnown::DisplayDescriptionMethod);
                if let Some(describe) = self.witness(display, ty, &[]) {
                    return Self::call_description(b, describe, op, cancel, span);
                }
                self.diagnostics.emit(
                    finch_diagnostics::Diagnostic::error(format!(
                        "`{}` has no text form",
                        self.package.display_ty(ty)
                    ))
                    .with_code("E9001")
                    .with_primary_label(span, "expected a `Display` implementation"),
                );
                b.new_temp(string, None, span)
            }
        }
    }
}
