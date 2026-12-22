//! Short spellings for the statements and edges that every lowering emits.
//!
//! Each method makes its temporaries and blocks in a fixed order, so generated
//! code is numbered the same way wherever it comes from.

use finch_diagnostics::Span;

use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, BlockId, EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

impl MirBuilder {
    /// `dest = value`
    pub(crate) fn set(&mut self, dest: impl Into<Place>, value: Operand, span: Span) {
        self.assign(dest, Rvalue::Use(value), span);
    }

    /// A new temporary that holds the result of `value`.
    pub(crate) fn compute(&mut self, ty: MirType, value: Rvalue, span: Span) -> LocalId {
        let out = self.new_temp(ty, None, span);
        self.assign(out, value, span);
        out
    }

    pub(crate) fn save(&mut self, value: Operand, ty: MirType, span: Span) -> LocalId {
        self.compute(ty, Rvalue::Use(value), span)
    }

    /// [`Self::save`] with a name for the dumps and the debugger.
    pub(crate) fn save_as(
        &mut self,
        name: &str,
        value: Operand,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        let out = self.new_temp(ty, Some(name.into()), span);
        self.set(out, value, span);
        out
    }

    pub(crate) fn test(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand, span: Span) -> LocalId {
        self.compute(MirType::Bool, Rvalue::binary(op, lhs, rhs), span)
    }

    /// The tag of an enum value.
    pub(crate) fn tag(&mut self, value: impl Into<Place>, span: Span) -> LocalId {
        self.compute(MirType::i64(), Rvalue::Discriminant(value.into()), span)
    }

    pub(crate) fn branch(&mut self, test: Operand, yes: BlockId, no: BlockId, span: Span) {
        self.switch_int(test, vec![(1, yes)], no, span);
    }

    /// Return the block for values with `tag` and the block for all others.
    pub(crate) fn branch_on_tag(
        &mut self,
        value: impl Into<Place>,
        tag: u32,
        span: Span,
    ) -> (BlockId, BlockId) {
        let found = self.tag(value, span);
        let matching = self.new_block();
        let other = self.new_block();
        let targets = vec![(i128::from(tag), matching)];
        self.switch_int(Operand::move_local(found), targets, other, span);
        (matching, other)
    }

    pub(crate) fn set_variant(
        &mut self,
        dest: impl Into<Place>,
        enum_id: EnumId,
        tag: u32,
        payload: Vec<Operand>,
        span: Span,
    ) {
        self.assign(dest, Rvalue::variant(enum_id, tag, payload), span);
    }

    /// Call something that neither fails nor observes cancellation and carry
    /// on in the next block.
    pub(crate) fn call_next(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<Place>,
        span: Span,
    ) {
        let next = self.new_block();
        self.call(callee, args, dest, next, None, None, false, span);
        self.switch_to_block(next);
    }

    /// Call Finch code from a generated body. Without an enclosing cleanup a
    /// cancelled call leaves the function.
    pub(crate) fn call_finch(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<Place>,
        cleanup: Option<BlockId>,
        span: Span,
    ) {
        let next = self.new_block();
        let cancel = cleanup.unwrap_or_else(|| self.propagate_cancel_block(span));
        self.call(callee, args, dest, next, None, Some(cancel), false, span);
        self.switch_to_block(next);
    }

    /// The result of [`Self::call_next`].
    pub(crate) fn call_value(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        let out = self.new_temp(ty, None, span);
        self.call_next(callee, args, Some(out.into()), span);
        out
    }

    pub(crate) fn runtime_value(
        &mut self,
        symbol: &str,
        args: Vec<Operand>,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        self.call_value(MirCallee::runtime(symbol), args, ty, span)
    }

    pub(crate) fn return_value(&mut self, value: Operand, span: Span) {
        self.set(LocalId::RETURN_PLACE, value, span);
        self.ret(span);
    }

    /// Return an enum case that holds a case of another enum, such as
    /// `.err(.missingKey(name))`.
    pub(crate) fn return_nested(
        &mut self,
        outer: (EnumId, u32),
        inner: (EnumId, u32),
        payload: Vec<Operand>,
        span: Span,
    ) {
        let value = Rvalue::variant(inner.0, inner.1, payload);
        let value = self.compute(MirType::Enum(inner.0), value, span);
        self.return_variant(outer.0, outer.1, vec![Operand::move_local(value)], span);
    }

    pub(crate) fn return_variant(
        &mut self,
        enum_id: EnumId,
        tag: u32,
        payload: Vec<Operand>,
        span: Span,
    ) {
        self.set_variant(LocalId::RETURN_PLACE, enum_id, tag, payload, span);
        self.ret(span);
    }
}
