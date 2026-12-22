//! Apply an update to a collection or string.
//!
//! The runtime consumes the old handle. It edits that storage if nothing else
//! holds it and copies it otherwise. Every caller shares the lowering in
//! [`FnLowerer::apply_update`]. An ordinary call only has to give up its own
//! claim, while [`super::rebuild`] also clears the variable being assigned.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::Ty;
use finch_sema::hir::HirStringPart;
use finch_sema::updates::{Operands, UpdateKind};

use super::builtins::IndexedLoop;
use super::fn_lower::FnLowerer;
use super::keys::uses_runtime_key_ops;
use crate::ir::{BinaryOp, LocalId, MirConst, MirType, Operand, Place, Rvalue};

impl FnLowerer<'_, '_> {
    /// Update a receiver that is already evaluated.
    pub(super) fn lower_update(
        &mut self,
        kind: UpdateKind,
        receiver: Operand,
        ty: &Ty,
        operands: &Operands<'_>,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(ty);
        let Some((old, args)) = self.save_update_inputs(receiver, ty, operands, span) else {
            return Operand::const_void();
        };
        Operand::move_local(self.apply_update(kind, old, &args, span))
    }

    /// Save the receiver and then the operands. If the receiver is a plain
    /// local and no operand assigns one, the order cannot be observed. Read
    /// it last in that case, as in `x.removing(at: x.count - 1)`, so that this
    /// can be its last use and take its claim.
    pub(super) fn save_update_inputs(
        &mut self,
        receiver: Operand,
        ty: MirType,
        operands: &Operands<'_>,
        span: Span,
    ) -> Option<(LocalId, Vec<LocalId>)> {
        let last = matches!(&receiver, Operand::Copy(place) if place.is_local())
            && !operands.assign_locals();
        if last {
            let args = self.save_operands(operands, span)?;
            return Some((self.save_operand(receiver, ty, span), args));
        }
        let old = self.save_operand(receiver, ty, span);
        Some((old, self.save_operands(operands, span)?))
    }

    pub(super) fn save_operand(&mut self, value: Operand, ty: MirType, span: Span) -> LocalId {
        let saved = self.b.new_temp(ty, None, span);
        self.b.assign(saved, Rvalue::Use(value), span);
        saved
    }

    /// Evaluate operands in source order. `None` means that one diverged.
    pub(super) fn save_operands(
        &mut self,
        operands: &Operands<'_>,
        span: Span,
    ) -> Option<Vec<LocalId>> {
        let mut saved = Vec::new();
        match operands {
            Operands::Values(values) => {
                for value in *values {
                    saved.push(self.save_expr(value)?);
                }
            }
            Operands::Text(parts) => {
                for part in *parts {
                    self.save_text(part, &mut saved, span)?;
                }
            }
        }
        Some(saved)
    }

    /// The strings that one part of an f-string contributes.
    fn save_text(
        &mut self,
        part: &HirStringPart,
        out: &mut Vec<LocalId>,
        span: Span,
    ) -> Option<()> {
        let literal = |fl: &mut Self, text: &str, span| {
            fl.save_operand(Operand::const_str(text), MirType::String, span)
        };
        match part {
            HirStringPart::Literal(text) => {
                if !text.is_empty() {
                    out.push(literal(self, text, span));
                }
            }
            HirStringPart::Formatted(field) => {
                let value = self.lower_format_field(field)?;
                if let Some((text, span)) = &field.label {
                    out.push(literal(self, text, *span));
                }
                out.push(value);
            }
            HirStringPart::Expr(expr) => {
                let value = self.lower_expr(expr);
                if !self.is_live() {
                    return None;
                }
                let ty = self.resolve_ty(&expr.ty);
                out.push(self.emit_to_string(value, &ty, expr.span));
            }
        }
        Some(())
    }

    /// An f-string that starts with anything but a string.
    pub(super) fn lower_interpolated_string(
        &mut self,
        parts: &[HirStringPart],
        span: Span,
    ) -> Operand {
        let empty = Operand::Const(MirConst::EmptyBuffer(MirType::String));
        let mut text = self.save_operand(empty, MirType::String, span);
        let mut pieces = Vec::new();
        for part in parts {
            if self.save_text(part, &mut pieces, span).is_none() {
                return Operand::const_void();
            }
            text = self.join_text(text, pieces.drain(..), span);
        }
        Operand::move_local(text)
    }

    fn join_text(
        &mut self,
        text: LocalId,
        pieces: impl IntoIterator<Item = LocalId>,
        span: Span,
    ) -> LocalId {
        pieces.into_iter().fold(text, |text, piece| {
            let more = vec![Operand::move_local(piece)];
            self.call_update(symbols::RT_STRING_CONCAT, text, more, span)
        })
    }

    /// Consume `old` and `args` and return the updated value. No user code
    /// runs here except for the hashing and equality of keys, and nothing
    /// can leave the function.
    pub(super) fn apply_update(
        &mut self,
        kind: UpdateKind,
        old: LocalId,
        args: &[LocalId],
        span: Span,
    ) -> LocalId {
        let taken = Operand::move_local;
        // Codegen supplies the descriptor of the elements.
        let descriptor = Operand::Const(MirConst::NullPtr);
        let (symbol, inputs) = match (kind, args) {
            (UpdateKind::ArrayAppend, &[element]) => {
                (symbols::RT_ARRAY_PUSH, vec![taken(element), descriptor])
            }
            (UpdateKind::ArrayAppendAll, &[more]) => {
                let result = self.reopen(old, span);
                if let Some(scan) = self.begin_append(result, more, span) {
                    // Do not check for cancellation. The variable that held
                    // the array can be empty until the result is stored, and
                    // leaving early would lose its elements.
                    self.advance_indexed_loop(&scan, span);
                    self.b.goto(scan.header, span);
                    self.b.switch_to_block(scan.done);
                }
                return result;
            }
            (UpdateKind::ArrayReplace, &[at, element]) => {
                let result = self.reopen(old, span);
                let value = Rvalue::Use(taken(element));
                self.b.assign(Place::local(result).index(at), value, span);
                return result;
            }
            (UpdateKind::ArrayInsert, &[element, at]) => {
                (symbols::RT_ARRAY_INSERT, vec![taken(element), taken(at)])
            }
            (UpdateKind::ArrayRemove, &[at]) => (symbols::RT_ARRAY_REMOVE, vec![taken(at)]),
            (UpdateKind::ArrayRemoveFirst | UpdateKind::ArrayRemoveLast, []) => {
                let at = self.end_index(kind, old, span);
                (symbols::RT_ARRAY_REMOVE, vec![taken(at)])
            }
            (UpdateKind::DictInsert, &[value, key]) => (
                symbols::RT_DICT_INSERT,
                vec![taken(key), taken(value), descriptor],
            ),
            (UpdateKind::DictRemove, &[key]) => (symbols::RT_DICT_REMOVE, vec![taken(key)]),
            (UpdateKind::DictMerge, &[more]) => ("rt_dict_merge", vec![taken(more)]),
            (UpdateKind::SetInsert, &[element]) => {
                (symbols::RT_SET_INSERT, vec![taken(element), descriptor])
            }
            (UpdateKind::SetRemove, &[element]) => (symbols::RT_SET_REMOVE, vec![taken(element)]),
            (UpdateKind::SetUnion, &[other]) => ("rt_set_union", vec![taken(other)]),
            (UpdateKind::SetSubtract, &[other]) => ("rt_set_subtracting", vec![taken(other)]),
            (UpdateKind::SetSymmetricDifference, &[other]) => {
                ("rt_set_symmetric_difference", vec![taken(other)])
            }
            (UpdateKind::StringJoin, pieces) => {
                return self.join_text(old, pieces.iter().copied(), span);
            }
            _ => {
                self.emit_internal_error("wrong number of operands for an update", span);
                return old;
            }
        };
        self.call_update(symbol, old, inputs, span)
    }

    fn call_update(
        &mut self,
        symbol: &str,
        old: LocalId,
        mut inputs: Vec<Operand>,
        span: Span,
    ) -> LocalId {
        let ty = self.b.func().locals[old.index()].ty.clone();
        let updated = self.b.new_temp(ty, None, span);
        inputs.insert(0, Operand::move_local(old));
        self.emit_runtime_call(symbol, inputs, Some(Place::local(updated)), span);
        updated
    }

    /// Move a value into a slot that several statements can change.
    fn reopen(&mut self, old: LocalId, span: Span) -> LocalId {
        let ty = self.b.func().locals[old.index()].ty.clone();
        let result = self.b.new_local(ty, true, None, span);
        self.b
            .assign(result, Rvalue::Use(Operand::move_local(old)), span);
        result
    }

    /// Open a loop that appends each element of `source` to `dest`. The
    /// caller closes it.
    pub(super) fn begin_append(
        &mut self,
        dest: LocalId,
        source: LocalId,
        span: Span,
    ) -> Option<IndexedLoop> {
        let MirType::Array(element) = &self.b.func().locals[source.index()].ty else {
            self.emit_internal_error("expected an array to append", span);
            return None;
        };
        let element = (**element).clone();
        let scan = self.begin_array_loop(source, span);
        let item = self.array_item(source, scan.index, element, span);
        self.push_array_item(dest, Operand::move_local(item), span);
        Some(scan)
    }

    /// The index of the first or the last element. The runtime ignores the
    /// -1 that this returns for the last element of an empty array.
    fn end_index(&mut self, kind: UpdateKind, array: LocalId, span: Span) -> LocalId {
        let index = self.b.new_temp(MirType::i64(), None, span);
        let value = if kind == UpdateKind::ArrayRemoveFirst {
            Rvalue::Use(Operand::const_i64(0))
        } else {
            Rvalue::BinaryOp {
                op: BinaryOp::WrapSub,
                lhs: Operand::move_local(self.array_length(array, span)),
                rhs: Operand::const_i64(1),
            }
        };
        self.b.assign(index, value, span);
        index
    }

    /// Whether the variable holding a collection can be empty during the
    /// update. Hashing, equality or a release could otherwise run a user
    /// method that reads it. [`Self::save_displaced`] postpones the release
    /// of the one value that most updates displace, but a merge can displace
    /// any number of them.
    pub(super) fn edits_quietly(&self, kind: UpdateKind, ty: &MirType) -> bool {
        let quiet_keys = !kind.hashes_keys()
            || matches!(ty, MirType::Dict(key, _) | MirType::Set(key)
                if uses_runtime_key_ops(key) || self.ctx.derived_keys.contains(&**key));
        quiet_keys && (kind != UpdateKind::DictMerge || !ty.release_is_observable(&self.ctx.module))
    }

    /// Take a claim on the value an update is about to displace, if dropping
    /// it could run a user method. The caller releases it after the store.
    pub(super) fn save_displaced(
        &mut self,
        kind: UpdateKind,
        old: LocalId,
        args: &[LocalId],
        span: Span,
    ) -> Option<LocalId> {
        let ty = &self.b.func().locals[old.index()].ty;
        if !ty.release_is_observable(&self.ctx.module) {
            return None;
        }
        match (kind, args) {
            (UpdateKind::ArrayReplace, &[at, _]) | (UpdateKind::ArrayRemove, &[at]) => {
                Some(self.array_element(old, at, span))
            }
            (UpdateKind::ArrayRemoveFirst | UpdateKind::ArrayRemoveLast, []) => {
                let at = self.end_index(kind, old, span);
                Some(self.array_element(old, at, span))
            }
            (UpdateKind::DictInsert, &[_, key]) | (UpdateKind::DictRemove, &[key]) => {
                Some(self.dict_value(&Place::local(old), key, span))
            }
            _ => None,
        }
    }

    /// The value stored for `key`, as an optional with its own claim.
    pub(super) fn dict_value(&mut self, dict: &Place, key: LocalId, span: Span) -> LocalId {
        let value = match self.ctx.module.place_ty(self.b.func(), dict) {
            Some(MirType::Dict(_, value)) => *value,
            _ => {
                self.emit_internal_error("expected a dictionary", span);
                MirType::Void
            }
        };
        let optional = MirType::Enum(self.ctx.ensure_optional_mir(&value));
        let found = self.b.new_temp(optional, None, span);
        self.emit_runtime_call(
            symbols::RT_DICT_GET,
            vec![Operand::Copy(dict.clone()), Operand::copy_local(key)],
            Some(Place::local(found)),
            span,
        );
        found
    }
}
