//! Stable bottom-up merge sort for arrays and strings split into graphemes.
//! The same two buffers alternate as input and output. A comparison can call
//! user code, so only owned values and indices survive across it.

use super::{BinaryOp, BlockId, FnLowerer, LocalId, MirType, Operand, Place, Rvalue, Span, Ty};

/// What decides the order of two elements.
#[derive(Clone, Copy)]
pub(in crate::lower_hir) enum Order<'t> {
    /// The order of the element type itself.
    Natural(&'t Ty),
    /// A closure that returns whether its first argument comes first.
    Before(LocalId),
    /// The elements are pairs, and only the first part of each counts.
    First(&'t Ty),
}

impl FnLowerer<'_, '_> {
    pub(in crate::lower_hir) fn emit_sorted(
        &mut self,
        source: LocalId,
        item_ty: MirType,
        order: Order<'_>,
        span: Span,
    ) -> Operand {
        let length = self.b.array_length(source, span);
        Sort {
            f: self,
            source,
            length,
            item_ty,
            order,
            span,
        }
        .emit()
    }
}

struct Sort<'b, 'a, 'pkg, 't> {
    f: &'b mut FnLowerer<'a, 'pkg>,
    source: LocalId,
    length: LocalId,
    item_ty: MirType,
    order: Order<'t>,
    span: Span,
}

impl Sort<'_, '_, '_, '_> {
    fn emit(&mut self) -> Operand {
        let span = self.span;
        let merge = self.f.b.new_block();

        // Empty, singleton and ordered inputs return the original snapshot.
        let scan = self.f.b.count(Operand::const_i64(1), self.length, span);
        let previous = self.index();
        self.calculate(previous, BinaryOp::Sub, scan.index, Operand::const_i64(1));
        let inverted = self.before(scan.index, previous);
        // Poll even on the first inversion. The predicate may have cancelled
        // its caller, in which case a second comparison must never start.
        let checked = self.f.b.new_block();
        self.calculate(
            scan.index,
            BinaryOp::WrapAdd,
            scan.index,
            Operand::const_i64(1),
        );
        self.f.poll_loop_back_edge(checked, span);
        self.f.b.switch_to_block(checked);
        self.branch(inverted, merge, scan.header);

        self.f.b.switch_to_block(merge);
        let array = MirType::array(self.item_ty.clone());
        let dest = self.f.b.new_temp(array.clone(), None, span);
        let swap = self.f.b.new_temp(array, None, span);
        self.set(dest, Operand::copy_local(self.source));
        let width = self.index();
        self.set(width, Operand::const_i64(1));

        let pass = self.f.b.new_block();
        self.f.b.goto(pass, span);
        self.f.b.switch_to_block(pass);
        // Compare against length - width before adding width. Neither a
        // partial final run nor the last doubling can overflow an Int.
        let limit = self.index();
        self.calculate(
            limit,
            BinaryOp::Sub,
            self.length,
            Operand::copy_local(width),
        );
        self.merge_pass(dest, width, limit);

        self.set(swap, Operand::move_local(dest));
        self.set(dest, Operand::move_local(self.source));
        self.set(self.source, Operand::move_local(swap));
        let more = self.f.b.new_block();
        self.compare_indices(BinaryOp::Lt, width, limit, more, scan.done);
        self.f.b.switch_to_block(more);
        self.calculate(width, BinaryOp::Add, width, Operand::copy_local(width));
        // Non-scalar or comparator passes poll after each write. Scalar passes
        // batch polls inside `merge_pass` and still poll once between passes.
        if self.is_scalar_sort() {
            self.f.poll_loop_back_edge(pass, span);
        } else {
            self.f.b.goto(pass, span);
        }
        self.f.b.switch_to_block(scan.done);
        Operand::move_local(self.source)
    }

    fn is_scalar_sort(&self) -> bool {
        matches!(self.order, Order::Natural(element) if element.has_scalar_equality())
    }

    fn merge_pass(&mut self, dest: LocalId, width: LocalId, limit: LocalId) {
        let span = self.span;
        let [left, right, middle, end, selected] = std::array::from_fn(|_| self.index());
        for cursor in [left, right, middle, end] {
            self.set(cursor, Operand::const_i64(0));
        }
        let output = self.f.b.count(Operand::const_i64(0), self.length, span);
        let [
            start,
            choose,
            check_left,
            compare,
            take_left,
            take_right,
            write,
        ] = std::array::from_fn(|_| self.f.b.new_block());
        self.compare_indices(BinaryOp::Eq, output.index, end, start, choose);

        // Unconsumed elements of each run occupy [left, middle) and [right, end).
        self.f.b.switch_to_block(start);
        self.set(left, Operand::copy_local(output.index));
        self.run_end(left, width, limit, middle);
        self.set(right, Operand::copy_local(middle));
        self.run_end(right, width, limit, end);
        self.f.b.goto(choose, span);

        self.f.b.switch_to_block(choose);
        self.compare_indices(BinaryOp::Eq, right, end, take_left, check_left);
        self.f.b.switch_to_block(check_left);
        self.compare_indices(BinaryOp::Eq, left, middle, take_right, compare);
        self.f.b.switch_to_block(compare);
        // Strictly earlier right elements win. Ties always stay left first.
        let right_first = self.before(right, left);
        self.branch(right_first, take_right, take_left);
        for (block, cursor) in [(take_left, left), (take_right, right)] {
            self.f.b.switch_to_block(block);
            self.set(selected, Operand::copy_local(cursor));
            self.calculate(cursor, BinaryOp::WrapAdd, cursor, Operand::const_i64(1));
            self.f.b.goto(write, span);
        }
        self.f.b.switch_to_block(write);
        let item = self
            .f
            .b
            .array_item(self.source, selected, self.item_ty.clone(), span);
        self.f.b.set(
            Place::local(dest).index(output.index),
            Operand::move_local(item),
            span,
        );
        if self.is_scalar_sort() {
            self.f.finish_scalar_indexed_loop(output, span);
        } else {
            self.f.finish_indexed_loop(output, span);
        }
    }

    fn before(&mut self, a: LocalId, b: LocalId) -> LocalId {
        let span = self.span;
        let [a, b] = [a, b].map(|i| {
            let source = self.source;
            self.f.b.array_item(source, i, self.item_ty.clone(), span)
        });
        let whole = Operand::move_local;
        match self.order {
            Order::Before(predicate) => {
                let test = self.f.b.new_temp(MirType::Bool, None, span);
                let args = vec![whole(a), whole(b)];
                self.f.call_closure_into(predicate, args, Some(test), span);
                test
            }
            Order::Natural(element) => {
                self.f
                    .total_relation(BinaryOp::Lt, element, whole(a), whole(b), span)
            }
            Order::First(key) => {
                let (a, b) = (Operand::field(a, 0), Operand::field(b, 0));
                self.f.total_relation(BinaryOp::Lt, key, a, b, span)
            }
        }
    }

    fn run_end(&mut self, start: LocalId, width: LocalId, limit: LocalId, end: LocalId) {
        let full = self.f.b.new_block();
        let done = self.f.b.new_block();
        self.set(end, Operand::copy_local(self.length));
        self.compare_indices(BinaryOp::Lt, start, limit, full, done);
        self.f.b.switch_to_block(full);
        self.calculate(end, BinaryOp::Add, start, Operand::copy_local(width));
        self.f.b.goto(done, self.span);
        self.f.b.switch_to_block(done);
    }

    fn index(&mut self) -> LocalId {
        self.f.b.new_temp(MirType::i64(), None, self.span)
    }

    fn set(&mut self, target: LocalId, value: Operand) {
        self.f.b.set(target, value, self.span);
    }

    fn calculate(&mut self, target: LocalId, op: BinaryOp, left: LocalId, rhs: Operand) {
        self.f.b.assign(
            target,
            Rvalue::binary(op, Operand::copy_local(left), rhs),
            self.span,
        );
    }

    fn compare_indices(&mut self, op: BinaryOp, a: LocalId, b: LocalId, yes: BlockId, no: BlockId) {
        let test = self.f.b.new_temp(MirType::Bool, None, self.span);
        self.calculate(test, op, a, Operand::copy_local(b));
        self.branch(test, yes, no);
    }

    fn branch(&mut self, test: LocalId, yes: BlockId, no: BlockId) {
        self.f
            .b
            .branch(Operand::move_local(test), yes, no, self.span);
    }
}
