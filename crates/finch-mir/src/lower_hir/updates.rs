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

use super::fn_lower::FnLowerer;
use super::types::OPT_SOME_TAG;
use crate::ir::{BinaryOp, LocalId, MirType, Operand, Place, Rvalue};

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
        let (kind, args) = self.run_callbacks(kind, old, args, span);
        Operand::move_local(self.apply_update(kind, old, &args, span))
    }

    /// Save the receiver and then the operands. If the receiver is held by a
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
        let last = matches!(&receiver, Operand::Copy(place) if place.is_held())
            && !operands.assign_locals();
        if last {
            let args = self.save_operands(operands, span)?;
            return Some((self.save_operand(receiver, ty, span), args));
        }
        let old = self.save_operand(receiver, ty, span);
        Some((old, self.save_operands(operands, span)?))
    }

    /// Call the closures of an update while the old value is still complete.
    /// Only key callbacks can still run, and cancellation waits for them.
    pub(super) fn run_callbacks(
        &mut self,
        kind: UpdateKind,
        old: LocalId,
        args: Vec<LocalId>,
        span: Span,
    ) -> (UpdateKind, Vec<LocalId>) {
        match (kind, args.as_slice()) {
            (UpdateKind::DictCombine, &[more, combine]) => {
                let decided = self.combine_entries(old, more, combine, span);
                (UpdateKind::DictMerge, vec![decided])
            }
            _ => (kind, args),
        }
    }

    /// The entries of `more`, where a key that `old` has too gets the value
    /// that `combine` returns for both.
    fn combine_entries(
        &mut self,
        old: LocalId,
        more: LocalId,
        combine: LocalId,
        span: Span,
    ) -> LocalId {
        let ty = self.b.func().locals[more.index()].ty.clone();
        let MirType::Dict(key_ty, value_ty) = ty.clone() else {
            self.emit_internal_error("expected a dictionary to merge", span);
            return more;
        };
        let keys = vec![Operand::copy_local(more)];
        let keys_ty = MirType::array((*key_ty).clone());
        let keys = self
            .b
            .runtime_value(symbols::RT_DICT_KEYS_ARRAY, keys, keys_ty, span);
        let decided = self.reopen(more, span);
        let count = self.b.array_length(keys, span);
        let scan = self.b.count(Operand::const_i64(0), count, span);
        let key = self.b.array_item(keys, scan.index, *key_ty, span);
        let present = self.dict_value(&Place::local(old), key, span);
        let (both, next) = self.b.branch_on_tag(present, OPT_SOME_TAG, span);
        self.b.switch_to_block(both);
        let added = self.dict_value(&Place::local(decided), key, span);
        let args = [present, added]
            .map(|found| self.take_payload(found, OPT_SOME_TAG, (*value_ty).clone(), span));
        let value = self.b.new_temp((*value_ty).clone(), None, span);
        self.call_closure_into(combine, args.into(), Some(value), span);
        let entry = [
            Operand::copy_local(decided),
            Operand::move_local(key),
            Operand::move_local(value),
        ];
        let updated = self
            .b
            .runtime_value(symbols::RT_DICT_INSERT, entry.into(), ty, span);
        self.b.set(decided, Operand::move_local(updated), span);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
        self.finish_indexed_loop(scan, span);
        decided
    }

    pub(super) fn save_operand(&mut self, value: Operand, ty: MirType, span: Span) -> LocalId {
        self.b.save(value, ty, span)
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
        }
        Some(())
    }

    /// An f-string that starts with anything but a string.
    pub(super) fn lower_interpolated_string(
        &mut self,
        parts: &[HirStringPart],
        span: Span,
    ) -> Operand {
        let empty = Operand::empty(MirType::String);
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
        let (symbol, inputs) = match (kind, args) {
            (UpdateKind::ArrayAppend, &[element]) => (symbols::RT_ARRAY_PUSH, vec![taken(element)]),
            (UpdateKind::ArrayAppendAll, &[more]) => {
                (symbols::RT_ARRAY_APPEND_ALL, vec![taken(more)])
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
            (UpdateKind::DictInsert, &[value, key]) => {
                (symbols::RT_DICT_INSERT, vec![taken(key), taken(value)])
            }
            (UpdateKind::DictRemove, &[key]) => (symbols::RT_DICT_REMOVE, vec![taken(key)]),
            (UpdateKind::DictMerge, &[more]) => (symbols::RT_DICT_MERGE, vec![taken(more)]),
            (UpdateKind::SetInsert, &[element]) => (symbols::RT_SET_INSERT, vec![taken(element)]),
            (UpdateKind::SetRemove, &[element]) => (symbols::RT_SET_REMOVE, vec![taken(element)]),
            (UpdateKind::SetUnion, &[other]) => (symbols::RT_SET_UNION, vec![taken(other)]),
            (UpdateKind::SetSubtract, &[other]) => {
                (symbols::RT_SET_SUBTRACTING, vec![taken(other)])
            }
            (UpdateKind::SetSymmetricDifference, &[other]) => {
                (symbols::RT_SET_SYMMETRIC_DIFFERENCE, vec![taken(other)])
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
        self.b.set(result, Operand::move_local(old), span);
        result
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
                lhs: Operand::move_local(self.b.array_length(array, span)),
                rhs: Operand::const_i64(1),
            }
        };
        self.b.assign(index, value, span);
        index
    }

    /// A key callback cannot see a plain local. Insertion keeps the first
    /// equal key, so only a value with observable cleanup would need a
    /// separate lookup. Ordinary last-use moves handle unobserved keys.
    pub(super) fn can_take_local_dictionary(&self, place: &Place) -> bool {
        let Some(local) = place.whole() else {
            return false;
        };
        matches!(&self.b.func().locals[local.index()].ty, MirType::Dict(key, value)
            if key.release_is_observable(&self.ctx.module)
                && !value.release_is_observable(&self.ctx.module))
    }

    /// Take a claim on the value an update is about to displace, if dropping
    /// it could run a user method. The caller releases it after the store. A
    /// merge can displace any number of values and has none to return here.
    pub(super) fn save_displaced(
        &mut self,
        kind: UpdateKind,
        old: LocalId,
        args: &[LocalId],
        span: Span,
    ) -> Option<LocalId> {
        let ty = &self.b.func().locals[old.index()].ty;
        // Insertion can displace only the value. Avoid a second call to
        // user hashing or equality just because the key has a drop method.
        let displaced = match (kind, ty) {
            (UpdateKind::DictInsert, MirType::Dict(_, value)) => value.as_ref(),
            _ => ty,
        };
        if !displaced.release_is_observable(&self.ctx.module) {
            return None;
        }
        match (kind, args) {
            (UpdateKind::ArrayReplace, &[at, _]) | (UpdateKind::ArrayRemove, &[at]) => {
                self.displaced_element(old, at, span)
            }
            (UpdateKind::ArrayRemoveFirst | UpdateKind::ArrayRemoveLast, []) => {
                let at = self.end_index(kind, old, span);
                self.displaced_element(old, at, span)
            }
            (UpdateKind::DictInsert, &[_, key]) | (UpdateKind::DictRemove, &[key]) => {
                Some(self.dict_value(&Place::local(old), key, span))
            }
            _ => None,
        }
    }

    fn displaced_element(&mut self, array: LocalId, at: LocalId, span: Span) -> Option<LocalId> {
        let MirType::Array(element) = self.b.func().locals[array.index()].ty.clone() else {
            self.emit_internal_error("expected an array", span);
            return None;
        };
        let optional = self.ctx.ensure_optional_mir(&element);
        Some(self.array_element(array, at, *element, optional, span))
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

        self.b.runtime_value(
            symbols::RT_DICT_GET,
            vec![Operand::Copy(dict.clone()), Operand::copy_local(key)],
            optional,
            span,
        )
    }
}
