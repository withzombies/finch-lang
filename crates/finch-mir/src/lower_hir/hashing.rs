//! Hash values into one 64-bit word of state. A program has it in a `Hasher`,
//! which is a class. A generated hash takes the word and returns the next one,
//! so a key without a `hash(into:)` of its own needs no object.
//!
//! The state starts with a seed that nobody outside the process knows, and each
//! word is mixed into all of its bits. Without that, somebody who chooses the
//! keys of a dictionary could choose many that collide with every seed.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::updates::{Declarations, foreign_key};
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::floats;
use super::types::OPT_SOME_TAG;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, BlockId, FuncId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

/// The step of SplitMix64. It keeps a state of zero from staying zero.
const GOLDEN_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;

/// One step of the generator SplitMix64. Every bit of the input changes about
/// half of the result, and two inputs never give the same one.
fn mix(b: &mut MirBuilder, input: LocalId, span: Span) -> LocalId {
    let mut binary = |op, lhs, rhs| b.compute(MirType::u64(), Rvalue::binary(op, lhs, rhs), span);
    let gamma = Operand::const_u64(GOLDEN_GAMMA);
    let mut state = binary(BinaryOp::WrapAdd, Operand::move_local(input), gamma);
    for (shift, factor) in [
        (30, Some(0xbf58_476d_1ce4_e5b9)),
        (27, Some(0x94d0_49bb_1331_11eb)),
        (31, None),
    ] {
        let (whole, by) = (Operand::copy_local(state), Operand::const_u64(shift));
        let high = Operand::move_local(binary(BinaryOp::Shr, whole, by));
        state = binary(BinaryOp::BitXor, Operand::move_local(state), high);
        if let Some(factor) = factor {
            let factor = Operand::const_u64(factor);
            state = binary(BinaryOp::WrapMul, Operand::move_local(state), factor);
        }
    }
    state
}

/// The word of state inside a `Hasher`.
pub(super) fn hasher_state(hasher: LocalId) -> Place {
    Place::local(hasher).class_field(0)
}

impl LowerCtx<'_> {
    pub(super) fn hash_word(
        &mut self,
        b: &mut MirBuilder,
        state: &Place,
        word: Operand,
        span: Span,
    ) {
        let current = b.save(Operand::Copy(state.clone()), MirType::u64(), span);
        let input = Rvalue::binary(BinaryOp::BitXor, Operand::move_local(current), word);
        let input = b.compute(MirType::u64(), input, span);
        let next = mix(b, input, span);
        b.set(state.clone(), Operand::move_local(next), span);
    }

    pub(super) fn emit_hash_value(
        &mut self,
        b: &mut MirBuilder,
        state: &Place,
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
            Ty::Float64 => floats::hash_word(b, value, span),
            Ty::String => {
                // The secret state is the key for the text.
                let key = Operand::Copy(state.clone());
                let args = vec![value, key, Operand::const_u64(GOLDEN_GAMMA)];
                b.runtime_value(symbols::RT_STRING_HASH, args, MirType::u64(), span)
            }
            Ty::Tuple(fields) => {
                let tuple = b.save(value, self.lower_ty(ty), span);
                for (index, field) in fields.iter().enumerate() {
                    let value = Operand::field(tuple, index);
                    self.emit_hash_value(b, state, value, &field.ty, cancel, span);
                }
                return;
            }
            Ty::Array(element) | Ty::Set(element) => {
                return self.hash_elements(b, state, value, ty, element, cancel, span);
            }
            Ty::Optional(some) => {
                let optional = b.save(value, self.lower_ty(ty), span);
                let (present, absent) = b.branch_on_tag(optional, OPT_SOME_TAG, span);
                let done = b.new_block();
                b.switch_to_block(present);
                self.hash_word(b, state, Operand::const_u64(1), span);
                let value = Operand::payload(optional, OPT_SOME_TAG);
                self.emit_hash_value(b, state, value, some, cancel, span);
                b.goto(done, span);
                b.switch_to_block(absent);
                self.hash_word(b, state, Operand::const_u64(0), span);
                b.goto(done, span);
                b.switch_to_block(done);
                return;
            }
            _ => {
                if let Some(step) = self.hash_step(ty) {
                    let args = vec![value, Operand::Copy(state.clone())];
                    b.call_finch(step, args, Some(state.clone()), cancel, span);
                } else {
                    self.call_hash_method(b, state, value, ty, cancel, span);
                }
                return;
            }
        };
        self.hash_word(b, state, Operand::move_local(word), span);
    }

    /// Call the `hash(into:)` that a program wrote, which takes a `Hasher`.
    fn call_hash_method(
        &mut self,
        b: &mut MirBuilder,
        state: &Place,
        value: Operand,
        ty: &Ty,
        cancel: Option<BlockId>,
        span: Span,
    ) {
        let method = (WellKnown::Hashable, WellKnown::HashableHashMethod);
        let Some(hash) = self.witness(method, ty, &[]) else {
            return;
        };
        let class_id = self.ensure_hasher_class();
        let given = Self::hasher_of(state);
        let hasher = given.unwrap_or_else(|| {
            let fields = vec![Operand::Copy(state.clone())];
            let hasher = Rvalue::AllocClass { class_id, fields };
            b.compute(MirType::Class(class_id), hasher, span)
        });
        let args = vec![value, Operand::copy_local(hasher)];
        b.call_finch(hash, args, None, cancel, span);
        if given.is_none() {
            let after = Operand::Copy(hasher_state(hasher));
            b.set(state.clone(), after, span);
        }
    }

    /// The `Hasher` whose word this is, if the state is not a plain variable.
    fn hasher_of(state: &Place) -> Option<LocalId> {
        (!state.projections.is_empty()).then_some(state.local)
    }

    /// Whether the compiler wrote this conformance of a struct or an enum.
    pub(super) fn has_generated(&self, ty: &Ty, conformance: WellKnown) -> bool {
        matches!(ty, Ty::Struct { .. } | Ty::Enum { .. }) && self.is_generated(ty, conformance)
    }

    /// The function that hashes a value of a type whose `Hashable` the
    /// compiler wrote. It takes the value and the state, and returns the state.
    fn hash_step(&mut self, ty: &Ty) -> Option<MirCallee> {
        if !self.has_generated(ty, WellKnown::Hashable) {
            return None;
        }
        if let Some(&step) = self.hash_steps.get(ty) {
            return Some(MirCallee::Direct(step));
        }
        let span = Span::DUMMY;
        let params = vec![
            (Some("value".into()), self.lower_ty(ty), span),
            (Some("state".into()), MirType::u64(), span),
        ];
        let id = self.fresh_synthetic_id();
        let name = format!("__finch_hash_{}_{id}", self.mangle_ty(ty));
        let step = self.reserve_func(name, params, MirType::u64(), span);
        // A type can contain itself, so the body has to wait.
        self.hash_steps.insert(ty.clone(), step);
        self.pending_hash_steps.push_back((step, ty.clone()));
        Some(MirCallee::Direct(step))
    }

    pub(super) fn lower_hash_step(&mut self, step: FuncId, ty: &Ty) {
        let mut b = self.take_builder(step);
        let span = b.func().span;
        // Only a `hash(into:)` that a program wrote can stop halfway.
        b.func_mut().is_cancellable = foreign_key(ty, self).is_some();
        let state = Operand::copy_local(LocalId::new(2));
        let state = Place::local(b.save(state, MirType::u64(), span));
        self.emit_hash_fields(&mut b, &state, LocalId::new(1).into(), ty, span);
        b.return_value(Operand::Copy(state), span);
        self.module.functions[step.index()] = b.finish();
    }

    /// Hash the count and then the elements. A set's members have no stable
    /// order. Give each the same starting state and add up the final states.
    #[allow(clippy::too_many_arguments)]
    fn hash_elements(
        &mut self,
        b: &mut MirBuilder,
        state: &Place,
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
        self.hash_word(b, state, Operand::move_local(word), span);
        let unordered = matches!(ty, Ty::Set(_)).then(|| {
            let start = b.save(Operand::const_u64(0), MirType::u64(), span);
            let sum = b.save(Operand::const_u64(0), MirType::u64(), span);
            (Place::local(start), sum)
        });
        let scan = b.count(Operand::const_i64(0), count, span);
        let item = b.array_item(items, scan.index, self.lower_ty(element), span);
        let item = Operand::move_local(item);
        if let Some((member, sum)) = &unordered {
            b.set(member.clone(), Operand::Copy(state.clone()), span);
            self.emit_hash_value(b, member, item, element, cancel, span);
            let word = Operand::Copy(member.clone());
            let next = Rvalue::binary(BinaryOp::WrapAdd, Operand::copy_local(*sum), word);
            b.assign(*sum, next, span);
        } else {
            self.emit_hash_value(b, state, item, element, cancel, span);
        }
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        if let Some((_, sum)) = unordered {
            self.hash_word(b, state, Operand::move_local(sum), span);
        }
    }
}
