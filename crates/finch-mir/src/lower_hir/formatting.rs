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
    BinaryOp, BlockId, FuncId, LocalId, MirCallee, MirType, Operand, Place, Rvalue, TrapReason,
    UnaryOp,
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
                    let tmp = builder.new_temp(MirType::i64(), None, span);
                    builder.assign(
                        tmp,
                        Rvalue::UnaryOp {
                            op: UnaryOp::IntCast {
                                to_bits: 64,
                                to_signed: true,
                            },
                            operand: value,
                        },
                        span,
                    );
                    Operand::move_local(tmp)
                };
                (BuiltinId::rt_format_int, widened)
            }
            Ty::Float64 => (BuiltinId::rt_format_float, value),
            _ => (BuiltinId::rt_format_text, value),
        };
        let output = builder.new_temp(MirType::String, Some("formatted".into()), span);
        let next = builder.new_block();
        builder.call(
            MirCallee::Builtin(id),
            vec![
                operand,
                Operand::const_i64(self.flags.encode()),
                Operand::const_str(self.fill),
                self.width,
                self.precision,
            ],
            Some(Place::local(output)),
            next,
            None,
            None,
            false,
            span,
        );
        builder.switch_to_block(next);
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
        let local = self.b.new_temp(ty, None, expr.span);
        self.b.assign(local, Rvalue::Use(value), expr.span);
        Some(Operand::move_local(local))
    }

    fn check_dimension(&mut self, value: &Operand, name: &str, span: Span) {
        let Some(place) = value.place() else { return };
        let valid = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            valid,
            Rvalue::BinaryOp {
                op: BinaryOp::Ge,
                lhs: Operand::Copy(place.clone()),
                rhs: Operand::const_i64(0),
            },
            span,
        );
        let ok = self.b.new_block();
        let fail = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(valid), vec![(1, ok)], fail, span);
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
        let cancel = if self.cleanup_stack.is_empty() {
            None
        } else {
            Some(self.make_cancel_block(span))
        };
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
            Ty::Array(element) | Ty::Set(element) => {
                self.debug_collection(b, op, ty, element, None, cancel, span)
            }
            Ty::Dict(key, value) => {
                self.debug_collection(b, op, ty, key, Some(value), cancel, span)
            }
            Ty::Optional(_) | Ty::Result { .. } => self.debug_variant(b, op, ty, cancel, span),
            Ty::Void => {
                let result = b.new_temp(MirType::String, None, span);
                b.assign(result, Rvalue::Use(Operand::const_str("()")), span);
                result
            }
            _ => {
                if let Some(fid) =
                    self.text_method(WellKnown::Debug, WellKnown::DebugDescriptionMethod, ty)
                {
                    Self::call_description(b, fid, op, cancel, span)
                } else {
                    self.emit_report_with_cancel(b, op, ty, cancel, span)
                }
            }
        }
    }

    /// A failed expectation and an error from `main` accept any type, so the
    /// checker has not proved this bound. `BodyError<E>` prints only when `E`
    /// does.
    fn text_method(&mut self, wanted: WellKnown, method: WellKnown, ty: &Ty) -> Option<FuncId> {
        if !matches!(ty, Ty::Existential { .. }) && !self.concrete_bound(ty, wanted.def_id()) {
            return None;
        }
        self.resolve_trait_method_func(wanted.def_id(), method.def_id(), ty, &[])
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
                for (trait_def, method) in methods {
                    if let Some(description) = self.text_method(trait_def, method, ty) {
                        return Self::call_description(b, description, op, cancel, span);
                    }
                }
                let name = Operand::const_str(self.package.display_ty(ty));
                let out = b.new_temp(MirType::String, None, span);
                b.assign(out, Rvalue::Use(name), span);
                out
            }
        }
    }

    pub(super) fn call_description(
        b: &mut MirBuilder,
        description: FuncId,
        value: Operand,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let out = b.new_temp(MirType::String, None, span);
        let next = b.new_block();
        let cancelled = cancel.unwrap_or_else(|| b.propagate_cancel_block(span));
        b.call(
            MirCallee::Direct(description),
            vec![value],
            Some(Place::local(out)),
            next,
            None,
            Some(cancelled),
            false,
            span,
        );
        b.switch_to_block(next);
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
        let source = b.new_temp(self.lower_ty(ty), None, span);
        b.assign(source, Rvalue::Use(op), span);
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(Place::local(source)), span);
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
            b.assign(result, Rvalue::Use(Operand::const_str(name)), span);
            if let Some(inner) = inner {
                self.append_str_const(b, result, "(".into(), span);
                let value = Operand::Copy(Place::local(source).variant_payload(tag, 0));
                let rendered = self.emit_debug_with_cancel(b, value, inner, cancel, span);
                self.append_str_local(b, result, rendered, span);
                self.append_str_const(b, result, ")".into(), span);
            }
            b.goto(done, span);
        }
        b.switch_to_block(done);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn debug_collection(
        &mut self,
        b: &mut MirBuilder,
        op: Operand,
        ty: &Ty,
        item: &Ty,
        dict_value: Option<&Ty>,
        cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let source = b.new_temp(self.lower_ty(ty), None, span);
        b.assign(source, Rvalue::Use(op), span);
        let mut snapshot = |symbol: &str, item: &Ty| {
            let array = b.new_temp(MirType::array(self.lower_ty(item)), None, span);
            let next = b.new_block();
            b.call(
                MirCallee::runtime(symbol),
                vec![Operand::copy_local(source)],
                Some(Place::local(array)),
                next,
                None,
                None,
                false,
                span,
            );
            b.switch_to_block(next);
            array
        };
        // Keys and values walk the same immutable dictionary in slot order.
        let (items, values) = match ty {
            Ty::Set(_) => (snapshot("rt_set_to_array", item), None),
            Ty::Dict(_, _) => (
                snapshot("rt_dict_keys_array", item),
                dict_value.map(|value| (snapshot("rt_dict_values_array", value), value)),
            ),
            _ => (source, None),
        };
        let result = b.new_local(MirType::String, true, None, span);
        b.assign(result, Rvalue::Use(Operand::const_str("[")), span);
        let len = b.new_temp(MirType::i64(), None, span);
        let start = b.new_block();
        b.call(
            MirCallee::runtime(symbols::RT_ARRAY_LEN),
            vec![Operand::copy_local(items)],
            Some(Place::local(len)),
            start,
            None,
            None,
            false,
            span,
        );
        b.switch_to_block(start);
        let index = b.new_local(MirType::i64(), true, None, span);
        b.assign(index, Rvalue::Use(Operand::const_i64(0)), span);
        let head = b.new_block();
        let body = b.new_block();
        let comma = b.new_block();
        let element = b.new_block();
        let done = b.new_block();
        b.goto(head, span);
        b.switch_to_block(head);
        let has_next = b.new_temp(MirType::Bool, None, span);
        b.assign(
            has_next,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(index),
                rhs: Operand::copy_local(len),
            },
            span,
        );
        b.switch_int(Operand::move_local(has_next), vec![(1, body)], done, span);
        b.switch_to_block(body);
        b.switch_int(Operand::copy_local(index), vec![(0, element)], comma, span);
        b.switch_to_block(comma);
        self.append_str_const(b, result, ", ".to_owned(), span);
        b.goto(element, span);
        b.switch_to_block(element);
        let rendered = self.emit_debug_with_cancel(
            b,
            Operand::Copy(Place::local(items).index(index)),
            item,
            cancel,
            span,
        );
        self.append_str_local(b, result, rendered, span);
        if let Some((values, value_ty)) = values {
            self.append_str_const(b, result, ": ".to_owned(), span);
            let value = self.emit_debug_with_cancel(
                b,
                Operand::Copy(Place::local(values).index(index)),
                value_ty,
                cancel,
                span,
            );
            self.append_str_local(b, result, value, span);
        }
        b.assign(
            index,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(index),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        b.poll_or_cancel(head, cancel, span);
        b.switch_to_block(done);
        self.append_str_const(b, result, "]".to_owned(), span);
        result
    }
}
