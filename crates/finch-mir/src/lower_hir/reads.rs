//! Reads of a part of a value: stored fields, the properties that the compiler
//! supplies, and elements by index or key.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{BuiltinProperty, DefId, HirExpr, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::inspect::Inspected;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};
use crate::ir::{AggregateKind, BinaryOp, MirType, Operand, Place, Rvalue};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Every projection and method call evaluates its receiver exactly
    /// once. Propagation in a receiver can leave the current block.
    pub(super) fn eval_receiver(&mut self, receiver: &HirExpr) -> Option<(Operand, Ty)> {
        let value = self.lower_expr(receiver);
        self.is_live()
            .then(|| (value, self.resolve_ty(&receiver.ty)))
    }

    /// Read a property that the compiler supplies. Sema chose it for the
    /// type of the receiver.
    pub(super) fn lower_builtin_property(
        &mut self,
        property: BuiltinProperty,
        rec_op: Operand,
        rec_ty: &Ty,
        span: Span,
    ) -> Operand {
        match property {
            BuiltinProperty::Count => self.lower_size(rec_op, rec_ty, false, span),
            BuiltinProperty::IsEmpty => self.lower_size(rec_op, rec_ty, true, span),
            BuiltinProperty::Utf8
            | BuiltinProperty::Utf16
            | BuiltinProperty::Utf32
            | BuiltinProperty::Scalars => {
                let sid = self.ctx.ensure_string_view_struct();
                let value = Rvalue::Aggregate {
                    kind: AggregateKind::Struct(sid),
                    operands: vec![rec_op],
                };
                let out = self
                    .b
                    .compute_as("str_view", MirType::Struct(sid), value, span);
                Operand::move_local(out)
            }
            BuiltinProperty::Float(test) => self.lower_float64_classify(rec_op, test, span),
            BuiltinProperty::IsSome => self.lower_tag_test(rec_op, rec_ty, OPT_SOME_TAG, span),
            BuiltinProperty::IsNone => self.lower_tag_test(rec_op, rec_ty, OPT_NONE_TAG, span),
            BuiltinProperty::IsOk => self.lower_tag_test(rec_op, rec_ty, RES_OK_TAG, span),
            BuiltinProperty::IsErr => self.lower_tag_test(rec_op, rec_ty, RES_ERR_TAG, span),
            BuiltinProperty::First => self.lower_array_edge(rec_op, rec_ty, false, span),
            BuiltinProperty::Last => self.lower_array_edge(rec_op, rec_ty, true, span),
        }
    }

    /// `count` or `isEmpty` of a collection, a string or, for `isEmpty`, a
    /// range of integers.
    fn lower_size(&mut self, rec_op: Operand, rec_ty: &Ty, empty: bool, span: Span) -> Operand {
        let symbol = match rec_ty {
            Ty::Opaque { def, .. } => {
                let range = self.inspect_value(rec_op, rec_ty, span);
                let end = |index| Operand::Copy(range.place.clone().field(index));
                let out = self.b.test(
                    if *def == WellKnown::Range.def_id() {
                        BinaryOp::Ge
                    } else {
                        BinaryOp::Gt
                    },
                    end(0),
                    end(1),
                    span,
                );
                return Operand::move_local(out);
            }
            Ty::Array(_) => symbols::RT_ARRAY_LEN,
            Ty::Set(_) => symbols::RT_SET_LEN,
            Ty::Dict(..) => symbols::RT_DICT_LEN,
            _ if empty => symbols::RT_STRING_BYTE_LEN,
            _ => symbols::RT_STRING_CLUSTER_COUNT,
        };
        self.lower_size_property(rec_op, symbol, empty, span)
    }

    /// The size of a string in the unit of a view on it.
    pub(super) fn lower_view_size(
        &mut self,
        view: DefId,
        text: Operand,
        empty: bool,
        span: Span,
    ) -> Operand {
        if !empty && view == WellKnown::Utf16View.def_id() {
            return self.unicode_call(
                finch_abi::builtins::BuiltinId::rt_text_utf16_count,
                text,
                MirType::i64(),
                span,
            );
        }
        let symbol = if empty || view == WellKnown::Utf8View.def_id() {
            symbols::RT_STRING_BYTE_LEN
        } else {
            symbols::RT_STRING_SCALAR_COUNT
        };
        self.lower_size_property(text, symbol, empty, span)
    }

    /// For strings, emptiness is a byte-length check regardless of the
    /// unit that the caller's view counts.
    fn lower_size_property(
        &mut self,
        value: Operand,
        symbol: &str,
        empty: bool,
        span: Span,
    ) -> Operand {
        let len = self.b.new_temp(MirType::i64(), Some("count".into()), span);
        self.emit_runtime_call(symbol, vec![value], Some(Place::local(len)), span);
        if !empty {
            return Operand::move_local(len);
        }
        let out = self.b.test(
            BinaryOp::Eq,
            Operand::move_local(len),
            Operand::const_i64(0),
            span,
        );
        Operand::move_local(out)
    }

    /// Whether an optional or a result holds the case with this tag.
    fn lower_tag_test(&mut self, rec_op: Operand, rec_ty: &Ty, tag: u32, span: Span) -> Operand {
        let value = self.inspect_value(rec_op, rec_ty, span);
        let discr = self.b.tag(value.place.clone(), span);
        self.end_inspection(&value, span);
        let out = self.b.test(
            BinaryOp::Eq,
            Operand::move_local(discr),
            Operand::const_i64(i64::from(tag)),
            span,
        );
        Operand::move_local(out)
    }

    /// The first or the last element of an array, or `nil` for an empty one.
    fn lower_array_edge(
        &mut self,
        rec_op: Operand,
        rec_ty: &Ty,
        last: bool,
        span: Span,
    ) -> Operand {
        let Ty::Array(elem_ty) = rec_ty else {
            self.emit_internal_error("only an array has a first and a last element", span);
            return Operand::const_void();
        };
        let array = match rec_op {
            Operand::Copy(place) if !place.is_local() => Inspected::stored(place),
            _ => {
                let ty = self.ctx.lower_ty(rec_ty);
                self.hold_value(rec_op, ty, None, span)
            }
        };
        let index = if last {
            let len = self.b.array_length(array.place.clone(), span);
            let len = Operand::move_local(len);
            let before = Rvalue::binary(BinaryOp::Sub, len, Operand::const_i64(1));
            self.b.compute(MirType::i64(), before, span)
        } else {
            self.b.save(Operand::const_i64(0), MirType::i64(), span)
        };
        // An empty array has neither element 0 nor element -1.
        let optional = self.ctx.ensure_optional_enum(elem_ty);
        let element = self.ctx.lower_ty(elem_ty);
        let place = array.place.clone();
        let out = self.array_element(place, index, element, optional, span);
        // The selected value has its own reference. A temporary
        // array must not keep its other elements alive.
        self.end_inspection(&array, span);
        Operand::move_local(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_stored_field(
        &mut self,
        rec_op: Operand,
        rec_ty: &Ty,
        field_index: usize,
        is_class_field: bool,
        is_weak: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let rec_mty = self.ctx.lower_ty(rec_ty);
        let rec_tmp = self.b.save(rec_op, rec_mty.clone(), span);
        let place = if is_class_field {
            Place::local(rec_tmp).class_field(field_index)
        } else {
            Place::local(rec_tmp).field(field_index)
        };
        let out_mty = self.lower_ty(expr_ty);
        let out = if is_weak {
            self.b.compute(out_mty, Rvalue::WeakLoad(place), span)
        } else {
            self.read_projected_place(place, out_mty, None, span)
        };
        self.release_snapshot(rec_tmp, &rec_mty, span);
        Operand::move_local(out)
    }

    pub(super) fn lower_index_expr(
        &mut self,
        receiver: &HirExpr,
        index: &HirExpr,
        is_dict: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let rec_ty = self.resolve_ty(&receiver.ty);
        let is_bytes = rec_ty.is_well_known(WellKnown::Utf8View);
        // The subscript expression may rebind the receiver. Always find the
        // container first, and hold it until the read finishes unless the
        // subscript cannot change where it is stored.
        let base = match self.index_in_place(receiver, &rec_ty, index) {
            Some(stored) => stored,
            None => {
                let Some(value) = self.eval(receiver) else {
                    return Operand::const_void();
                };
                let ty = self.ctx.lower_ty(&rec_ty);
                let held = self.hold_value(value, ty, None, receiver.span);
                if is_bytes { held.field(0) } else { held }
            }
        };
        let Some(position) = self.eval(index) else {
            return Operand::const_void();
        };
        let out_mty = self.lower_ty(expr_ty);

        if is_dict {
            // The lookup returns `V?`. It can run user code to hash or compare
            // the key, and then it owns the dictionary that it reads.
            let out = self.b.new_temp(out_mty, Some("dict_get".into()), span);
            self.emit_runtime_call(
                symbols::RT_DICT_GET,
                vec![base.into_operand(), position],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }

        let out = if is_bytes {
            // Keep the string alive for the entire checked access, without
            // manufacturing a pointer whose lifetime can outlast the owner.
            let args = vec![Operand::Copy(base.place.clone()), position];
            self.b
                .runtime_value(symbols::RT_STRING_BYTE_AT, args, out_mty, span)
        } else {
            // Array indexing via `Place::index` (bounds-checked by Cranelift lowering!).
            let ty = self.lower_ty(&index.ty);
            let at = self.b.save_as("arr_idx", position, ty, span);
            let element = Operand::Copy(base.place.clone().index(at));
            self.b.save_as("arr_elem", element, out_mty, span)
        };
        // The element has its own claim. A lingering one on the receiver
        // would force the next append to copy the entire array.
        self.end_inspection(&base, span);
        Operand::move_local(out)
    }
}
