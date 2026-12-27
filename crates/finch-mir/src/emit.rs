//! Short spellings for the statements and edges that every lowering emits.
//!
//! Each method makes its temporaries and blocks in a fixed order, so generated
//! code is numbered the same way wherever it comes from.

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::builder::MirBuilder;
use crate::ir::{
    BinaryOp, BlockId, EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue, TerminatorKind,
};

/// A loop that is open for its body. Jump to `done` to leave it early.
pub(crate) struct CountLoop {
    pub index: LocalId,
    pub header: BlockId,
    pub done: BlockId,
}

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
        self.compute_as(name, ty, Rvalue::Use(value), span)
    }

    pub(crate) fn compute_as(
        &mut self,
        name: &str,
        ty: MirType,
        value: Rvalue,
        span: Span,
    ) -> LocalId {
        let out = self.new_temp(ty, Some(name.into()), span);
        self.assign(out, value, span);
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

    /// Return the blocks for a true and a false `test`.
    pub(crate) fn fork(&mut self, test: LocalId, span: Span) -> (BlockId, BlockId) {
        let yes = self.new_block();
        let no = self.new_block();
        self.branch(Operand::move_local(test), yes, no, span);
        (yes, no)
    }

    /// Assign the first value in the first block and the second in the other.
    /// Both continue in a new block.
    pub(crate) fn choose(
        &mut self,
        dest: impl Into<Place>,
        blocks: (BlockId, BlockId),
        values: (Rvalue, Rvalue),
        span: Span,
    ) {
        let dest = dest.into();
        let done = self.new_block();
        for (block, value) in [(blocks.0, values.0), (blocks.1, values.1)] {
            self.switch_to_block(block);
            self.assign(dest.clone(), value, span);
            self.goto(done, span);
        }
        self.switch_to_block(done);
    }

    /// Enter the body of a loop over `start..<end`. The body ends with
    /// [`Self::advance`] and an edge to the header.
    pub(crate) fn count(&mut self, start: Operand, end: LocalId, span: Span) -> CountLoop {
        let index = self.new_local(MirType::i64(), true, None, span);
        self.set(index, start, span);
        let header = self.new_block();
        let body = self.new_block();
        let done = self.new_block();
        self.goto(header, span);
        self.switch_to_block(header);
        let more = self.test(
            BinaryOp::Lt,
            Operand::copy_local(index),
            Operand::copy_local(end),
            span,
        );
        self.branch(Operand::move_local(more), body, done, span);
        self.switch_to_block(body);
        CountLoop {
            index,
            header,
            done,
        }
    }

    /// Step to the next index. The header compared this one with an `Int`,
    /// so the sum cannot overflow.
    pub(crate) fn advance(&mut self, scan: &CountLoop, span: Span) {
        let next = Rvalue::binary(
            BinaryOp::WrapAdd,
            Operand::copy_local(scan.index),
            Operand::const_i64(1),
        );
        self.assign(scan.index, next, span);
    }

    pub(crate) fn array_length(&mut self, array: impl Into<Place>, span: Span) -> LocalId {
        let array = vec![Operand::Copy(array.into())];
        self.runtime_value(symbols::RT_ARRAY_LEN, array, MirType::i64(), span)
    }

    /// An owned copy of an element. The local gives payload projections a
    /// stable address and ARC a slot to release on every way out.
    pub(crate) fn array_item(
        &mut self,
        array: impl Into<Place>,
        index: LocalId,
        ty: MirType,
        span: Span,
    ) -> LocalId {
        self.save(Operand::Copy(array.into().index(index)), ty, span)
    }

    /// Return the block for values with `tag` and the block for all others.
    pub(crate) fn branch_on_tag(
        &mut self,
        value: impl Into<Place>,
        tag: u32,
        span: Span,
    ) -> (BlockId, BlockId) {
        let matching = self.new_block();
        let other = self.new_block();
        self.switch_on_tag(value, tag, matching, other, span);
        (matching, other)
    }

    /// [`Self::branch_on_tag`] to blocks that exist already.
    pub(crate) fn switch_on_tag(
        &mut self,
        value: impl Into<Place>,
        tag: u32,
        matching: BlockId,
        other: BlockId,
        span: Span,
    ) {
        let found = self.tag(value, span);
        let targets = vec![(i128::from(tag), matching)];
        self.switch_int(Operand::move_local(found), targets, other, span);
    }

    /// Leave the current block for one new block per tag, in the order of
    /// `tags`. They are all the tags of the enum, so no other value arrives.
    pub(crate) fn switch_cases(
        &mut self,
        tag: Operand,
        tags: impl IntoIterator<Item = u32>,
        span: Span,
    ) -> Vec<BlockId> {
        let targets: Vec<_> = tags
            .into_iter()
            .map(|tag| (i128::from(tag), self.new_block()))
            .collect();
        let blocks = targets.iter().map(|(_, block)| *block).collect();
        let invalid = self.new_block();
        self.switch_int(tag, targets, invalid, span);
        self.switch_to_block(invalid);
        self.terminate(TerminatorKind::Unreachable, span);
        blocks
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

    pub(crate) fn runtime_call(
        &mut self,
        symbol: &str,
        args: &[LocalId],
        dest: Option<LocalId>,
        span: Span,
    ) {
        let args = args.iter().copied().map(Operand::copy_local).collect();
        self.call_next(
            MirCallee::runtime(symbol),
            args,
            dest.map(Place::local),
            span,
        );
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
        let cancellable = self.func().is_cancellable;
        let cancel = cleanup.or_else(|| cancellable.then(|| self.propagate_cancel_block(span)));
        self.call(callee, args, dest, next, None, cancel, false, span);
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
