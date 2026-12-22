//! Hash values into a `Hasher`, a class with one 64-bit word of FNV-1a state.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::keys::finish_hash_word;
use super::types::OPT_SOME_TAG;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, BlockId, LocalId, MirType, Operand, Place, Rvalue, UnaryOp};

impl LowerCtx<'_> {
    pub(super) fn hash_word(
        &mut self,
        b: &mut MirBuilder,
        hasher: LocalId,
        word: Operand,
        span: Span,
    ) {
        let state = Place::local(hasher).class_field(0);
        let current = b.save(Operand::Copy(state.clone()), MirType::u64(), span);
        let mixed = Rvalue::binary(BinaryOp::BitXor, Operand::move_local(current), word);
        let mixed = b.compute(MirType::u64(), mixed, span);
        let prime = Operand::const_u64(0x0000_0100_0000_01b3);
        let next = Rvalue::binary(BinaryOp::WrapMul, Operand::move_local(mixed), prime);
        let next = b.compute(MirType::u64(), next, span);
        b.set(state, Operand::move_local(next), span);
    }

    pub(super) fn emit_hash_value(
        &mut self,
        b: &mut MirBuilder,
        hasher: LocalId,
        value: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) {
        let word = match ty {
            Ty::Void | Ty::Never => return,
            Ty::Bool => {
                let word = b.new_temp(MirType::u64(), None, span);
                let value = b.save(value, MirType::Bool, span);
                let blocks = b.fork(value, span);
                let bits = [1, 0].map(|bit| Rvalue::Use(Operand::const_u64(bit)));
                b.choose(word, blocks, bits.into(), span);
                word
            }
            Ty::Int(_) => b.compute(MirType::u64(), Rvalue::int_cast(64, false, value), span),
            Ty::Float64 => {
                let bits = Rvalue::UnaryOp {
                    op: UnaryOp::FloatToBits,
                    operand: value,
                };
                b.compute(MirType::u64(), bits, span)
            }
            Ty::String => {
                let args = vec![
                    value,
                    Operand::const_u64(0x0706_0504_0302_0100),
                    Operand::const_u64(0x0f0e_0d0c_0b0a_0908),
                ];
                b.runtime_value(symbols::RT_STRING_HASH, args, MirType::u64(), span)
            }
            Ty::Tuple(fields) => {
                let tuple = b.save(value, self.lower_ty(ty), span);
                for (index, field) in fields.iter().enumerate() {
                    let value = Operand::field(tuple, index);
                    self.emit_hash_value(b, hasher, value, &field.ty, cancel, span);
                }
                return;
            }
            Ty::Array(element) | Ty::Set(element) => {
                return self.hash_elements(b, hasher, value, ty, element, cancel, span);
            }
            Ty::Optional(some) => {
                let optional = b.save(value, self.lower_ty(ty), span);
                let (present, absent) = b.branch_on_tag(optional, OPT_SOME_TAG, span);
                let done = b.new_block();
                b.switch_to_block(present);
                self.hash_word(b, hasher, Operand::const_u64(1), span);
                let value = Operand::payload(optional, OPT_SOME_TAG);
                self.emit_hash_value(b, hasher, value, some, cancel, span);
                b.goto(done, span);
                b.switch_to_block(absent);
                self.hash_word(b, hasher, Operand::const_u64(0), span);
                b.goto(done, span);
                b.switch_to_block(done);
                return;
            }
            _ => {
                let method = (WellKnown::Hashable, WellKnown::HashableHashMethod);
                if let Some(hash) = self.witness(method, ty, &[]) {
                    let args = vec![value, Operand::copy_local(hasher)];
                    b.call_finch(hash, args, None, cancel, span);
                }
                return;
            }
        };
        self.hash_word(b, hasher, Operand::move_local(word), span);
    }

    /// Hash the count and then the elements. A set's members have no stable
    /// order. Give each the same starting state and add up the finished words.
    #[allow(clippy::too_many_arguments)]
    fn hash_elements(
        &mut self,
        b: &mut MirBuilder,
        hasher: LocalId,
        value: Operand,
        ty: &Ty,
        element: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) {
        let source = match value {
            // The snapshot of a set owns its elements.
            Operand::Copy(set) if matches!(ty, Ty::Set(_)) => set,
            value => b.save(value, self.lower_ty(ty), span).into(),
        };
        let (items, _) = self.snapshot(b, source, ty, span);
        let count = b.array_length(items.clone(), span);
        let word = Rvalue::int_cast(64, false, Operand::copy_local(count));
        let word = b.compute(MirType::u64(), word, span);
        self.hash_word(b, hasher, Operand::move_local(word), span);
        let unordered = matches!(ty, Ty::Set(_)).then(|| {
            // One scratch hasher serves the entire snapshot.
            let class_id = self.ensure_hasher_class();
            let fields = vec![Operand::const_u64(0)];
            let scratch = Rvalue::AllocClass { class_id, fields };
            let scratch = b.compute(MirType::Class(class_id), scratch, span);
            let sum = b.save(Operand::const_u64(0), MirType::u64(), span);
            (scratch, sum)
        });
        let scan = b.count(Operand::const_i64(0), count, span);
        let item = b.array_item(items, scan.index, self.lower_ty(element), span);
        let item = Operand::move_local(item);
        if let Some((scratch, sum)) = unordered {
            let state = Operand::Copy(Place::local(hasher).class_field(0));
            b.set(Place::local(scratch).class_field(0), state, span);
            self.emit_hash_value(b, scratch, item, element, cancel, span);
            let word = Operand::move_local(finish_hash_word(b, scratch, span));
            let next = Rvalue::binary(BinaryOp::WrapAdd, Operand::copy_local(sum), word);
            b.assign(sum, next, span);
        } else {
            self.emit_hash_value(b, hasher, item, element, cancel, span);
        }
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        if let Some((_, sum)) = unordered {
            self.hash_word(b, hasher, Operand::move_local(sum), span);
        }
    }
}
