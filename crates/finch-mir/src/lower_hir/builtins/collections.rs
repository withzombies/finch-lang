//! Loops over arrays and the methods built from them.
//!
//! A traversal keeps an owned buffer, never a pointer into it across a
//! callback or a scheduler poll. Dictionaries and sets are read through an
//! array of their entries.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::BinaryOp as AstBinOp;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use super::super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use super::Order;
use crate::emit::CountLoop;
use crate::ir::{AggregateKind, BinaryOp, EnumId, LocalId, MirType, Operand, Place, Rvalue};

impl FnLowerer<'_, '_> {
    /// Save the receiver before evaluating any argument.
    pub(super) fn save_array(
        &mut self,
        value: Operand,
        element: &Ty,
        span: Span,
    ) -> (LocalId, MirType) {
        let item = self.ctx.lower_ty(element);
        let array = self.b.save(value, MirType::array(item.clone()), span);
        (array, item)
    }

    pub(super) fn empty_buffer(&mut self, ty: MirType, span: Span) -> LocalId {
        let buffer = self.b.new_local(ty.clone(), true, None, span);
        self.b.set(buffer, Operand::empty(ty), span);
        buffer
    }

    pub(super) fn buffer_with_capacity(
        &mut self,
        symbol: &str,
        ty: MirType,
        cap: Operand,
        span: Span,
    ) -> LocalId {
        let buffer = self.b.new_local(ty.clone(), true, None, span);
        let made = self.b.runtime_value(symbol, vec![cap], ty, span);
        self.b.set(buffer, Operand::move_local(made), span);
        buffer
    }

    pub(in crate::lower_hir) fn finish_indexed_loop(&mut self, scan: CountLoop, span: Span) {
        self.b.advance(&scan, span);
        self.poll_loop_back_edge(scan.header, span);
        self.b.switch_to_block(scan.done);
    }

    pub(in crate::lower_hir) fn finish_scalar_indexed_loop(&mut self, scan: CountLoop, span: Span) {
        self.b.advance(&scan, span);
        self.poll_scalar_loop_back_edge(scan.index, scan.header, span);
        self.b.switch_to_block(scan.done);
    }

    /// Run `body` for each element. It receives the loop and the element.
    pub(super) fn each(
        &mut self,
        array: impl Into<Place>,
        item: MirType,
        span: Span,
        body: impl FnOnce(&mut Self, &CountLoop, LocalId) -> Option<()>,
    ) -> Option<()> {
        let array = array.into();
        let len = self.b.array_length(array.clone(), span);
        let scan = self.b.count(Operand::const_i64(0), len, span);
        let item = self.b.array_item(array, scan.index, item, span);
        body(self, &scan, item)?;
        self.finish_indexed_loop(scan, span);
        Some(())
    }

    pub(in crate::lower_hir) fn push_array_item(
        &mut self,
        array: LocalId,
        item: Operand,
        span: Span,
    ) {
        self.insert_into(symbols::RT_ARRAY_PUSH, array, vec![item], span);
    }

    /// Replace a collection by the result of an update. Codegen supplies the
    /// element descriptor from its type.
    fn insert_into(&mut self, symbol: &str, dest: LocalId, items: Vec<Operand>, span: Span) {
        let ty = self.b.func().locals[dest.index()].ty.clone();
        let mut operands = vec![Operand::copy_local(dest)];
        operands.extend(items);
        let next = self.b.runtime_value(symbol, operands, ty, span);
        self.b.set(dest, Operand::move_local(next), span);
    }

    /// Call a closure and return its result.
    pub(super) fn call_closure(
        &mut self,
        closure: LocalId,
        args: Vec<Operand>,
        span: Span,
    ) -> Option<LocalId> {
        let MirType::Closure { ret, .. } = &self.b.func().locals[closure.index()].ty else {
            self.emit_internal_error("expected a closure", span);
            return None;
        };
        let out = self.b.new_temp((**ret).clone(), None, span);
        self.call_closure_into(closure, args, Some(out), span);
        Some(out)
    }

    pub(super) fn lower_array_method(
        &mut self,
        wk: WellKnown,
        (value, element): (Operand, &Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        // Take a claim on the array only after an index or a range, which
        // often reads the same variable.
        let position = match (wk, args) {
            (ArrayGetMethod | ArraySliceMethod, [position]) => Some(self.save_expr(position)?),
            _ => None,
        };
        let (array, item_ty) = self.save_array(value, element, span);
        let result = match wk {
            ArrayMapMethod
            | ArrayFilterMethod
            | ArrayCompactMapMethod
            | ArrayFlatMapMethod
            | ArrayForEachMethod => {
                let callback = self.save_expr(args.first()?)?;
                let result = (wk != ArrayForEachMethod).then(|| {
                    let ty = self.lower_ty(ret_ty);
                    if wk == ArrayMapMethod {
                        let len = self.b.array_length(array, span);
                        self.buffer_with_capacity(
                            symbols::RT_ARRAY_NEW,
                            ty,
                            Operand::move_local(len),
                            span,
                        )
                    } else {
                        self.empty_buffer(ty, span)
                    }
                });
                self.each(array, item_ty, span, |f, _, item| {
                    f.transform_item(wk, callback, item, result, span)
                })?;
                return Some(Operand::result(result));
            }
            ArrayContainsMethod | ArrayContainsWhereMethod | ArrayAllSatisfyMethod => {
                self.lower_array_test(wk, array, item_ty, element, args.first()?, span)?
            }
            ArrayReduceMethod => {
                let [initial, callback] = args else {
                    return None;
                };
                let initial = self.eval(initial)?;
                let ty = self.lower_ty(ret_ty);
                let total = self.b.new_local(ty, true, None, span);
                self.b.set(total, initial, span);
                let callback = self.save_expr(callback)?;
                self.each(array, item_ty, span, |f, _, item| {
                    let args = vec![Operand::copy_local(total), Operand::move_local(item)];
                    let next = f.call_closure(callback, args, span)?;
                    f.b.set(total, Operand::move_local(next), span);
                    Some(())
                })?;
                total
            }
            ArrayEnumeratedMethod => {
                let ty = self.lower_ty(ret_ty);
                let len = self.b.array_length(array, span);
                let result = self.buffer_with_capacity(
                    symbols::RT_ARRAY_NEW,
                    ty,
                    Operand::copy_local(len),
                    span,
                );
                let pair = MirType::Tuple(vec![MirType::i64(), item_ty.clone()]);
                let scan = self.b.count(Operand::const_i64(0), len, span);
                let item = self.b.array_item(array, scan.index, item_ty, span);
                let value = Rvalue::Aggregate {
                    kind: AggregateKind::Tuple,
                    operands: vec![Operand::copy_local(scan.index), Operand::move_local(item)],
                };
                let value = self.b.compute(pair, value, span);
                self.push_array_item(result, Operand::move_local(value), span);
                self.finish_scalar_indexed_loop(scan, span);
                result
            }
            ArrayReversedMethod => {
                let ty = self.lower_ty(ret_ty);
                let len = self.b.array_length(array, span);
                let result = self.buffer_with_capacity(
                    symbols::RT_ARRAY_NEW,
                    ty,
                    Operand::copy_local(len),
                    span,
                );
                let minus = |f: &mut Self, lhs, rhs| {
                    let value = Rvalue::binary(BinaryOp::WrapSub, Operand::copy_local(lhs), rhs);
                    f.b.compute(MirType::i64(), value, span)
                };
                let last = minus(self, len, Operand::const_i64(1));
                let scan = self.b.count(Operand::const_i64(0), len, span);
                let index = minus(self, last, Operand::copy_local(scan.index));
                let item = self.b.array_item(array, index, item_ty, span);
                self.push_array_item(result, Operand::move_local(item), span);
                self.finish_scalar_indexed_loop(scan, span);
                result
            }
            ArraySortedMethod | ArraySortedByMethod => {
                let order = match args {
                    [order] => Order::Before(self.save_expr(order)?),
                    _ => Order::Natural(element),
                };
                return Some(self.emit_sorted(array, item_ty, order, span));
            }
            ArraySortedByKeyMethod => {
                return self.sort_by_key(array, item_ty, args.first()?, span);
            }
            ArrayMinMethod | ArrayMaxMethod => {
                self.lower_extreme(wk == ArrayMinMethod, array, item_ty, element, span)
            }
            ArraySumMethod => self.lower_sum(array, item_ty, element, span),
            ArrayGetMethod => {
                let optional = self.ctx.ensure_optional_enum(element);
                self.array_element(array, position?, optional, span)
            }
            ArraySliceMethod => self.lower_array_slice(array, position?, ret_ty, span),
            _ => {
                self.emit_internal_error(format!("no lowering for {wk:?}"), span);
                return None;
            }
        };
        Some(Operand::move_local(result))
    }

    /// Pair each element with its key, sort the pairs and keep the elements.
    fn sort_by_key(
        &mut self,
        array: LocalId,
        item_ty: MirType,
        key: &HirExpr,
        span: Span,
    ) -> Option<Operand> {
        let Ty::Fn { ret, .. } = self.resolve_ty(&key.ty) else {
            self.emit_internal_error("expected a closure for the key", span);
            return None;
        };
        let callback = self.save_expr(key)?;
        let pair = MirType::Tuple(vec![self.ctx.lower_ty(&ret), item_ty.clone()]);
        let len = self.b.array_length(array, span);
        let pairs = self.buffer_with_capacity(
            symbols::RT_ARRAY_NEW,
            MirType::array(pair.clone()),
            Operand::copy_local(len),
            span,
        );
        self.each(array, item_ty.clone(), span, |f, _, item| {
            let key = f.call_closure(callback, vec![Operand::copy_local(item)], span)?;
            let value = Rvalue::Aggregate {
                kind: AggregateKind::Tuple,
                operands: vec![Operand::move_local(key), Operand::move_local(item)],
            };
            let value = f.b.compute(pair.clone(), value, span);
            f.push_array_item(pairs, Operand::move_local(value), span);
            Some(())
        })?;
        let sorted = self.emit_sorted(pairs, pair.clone(), Order::First(&ret), span);
        let sorted = self.b.save(sorted, MirType::array(pair.clone()), span);
        let result = self.buffer_with_capacity(
            symbols::RT_ARRAY_NEW,
            MirType::array(item_ty),
            Operand::move_local(len),
            span,
        );
        self.each(sorted, pair, span, |f, _, pair| {
            f.push_array_item(result, Operand::field(pair, 1), span);
            Some(())
        })?;
        Some(Operand::move_local(result))
    }

    /// The zero of the type plus every element, in order.
    fn lower_sum(&mut self, array: LocalId, item_ty: MirType, element: &Ty, span: Span) -> LocalId {
        let zero = self.zero_value(element, span);
        let sum = self.b.new_local(item_ty.clone(), true, None, span);
        self.b.set(sum, zero, span);
        let len = self.b.array_length(array, span);
        let scan = self.b.count(Operand::const_i64(0), len, span);
        let item = self.b.array_item(array, scan.index, item_ty, span);
        let sides = (
            (Operand::copy_local(sum), span),
            (Operand::move_local(item), span),
        );
        let next = self.lower_eager_binary(AstBinOp::Add, sides.0, sides.1, element, element, span);
        self.b.set(sum, next, span);
        if element.has_scalar_equality() {
            self.finish_scalar_indexed_loop(scan, span);
        } else {
            self.finish_indexed_loop(scan, span);
        }
        sum
    }

    /// The first of the smallest or largest elements. An empty array has no
    /// element 0, so the result is `nil`.
    fn lower_extreme(
        &mut self,
        smallest: bool,
        array: LocalId,
        item_ty: MirType,
        element: &Ty,
        span: Span,
    ) -> LocalId {
        let best = self.b.new_local(MirType::i64(), true, None, span);
        self.b.set(best, Operand::const_i64(0), span);
        let len = self.b.array_length(array, span);
        let scan = self.b.count(Operand::const_i64(1), len, span);
        let [candidate, held] = [scan.index, best].map(|index| {
            let item = self.b.array_item(array, index, item_ty.clone(), span);
            Operand::move_local(item)
        });
        let better = if smallest {
            self.total_relation(BinaryOp::Lt, element, candidate, held, span)
        } else {
            self.total_relation(BinaryOp::Lt, element, held, candidate, span)
        };
        let (replace, next) = self.b.fork(better, span);
        self.b.switch_to_block(replace);
        self.b.set(best, Operand::copy_local(scan.index), span);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
        self.finish_indexed_loop(scan, span);
        let optional = self.ctx.ensure_optional_enum(element);
        self.array_element(array, best, optional, span)
    }

    /// Pass one element to a callback and append what it selects.
    fn transform_item(
        &mut self,
        wk: WellKnown,
        callback: LocalId,
        item: LocalId,
        result: Option<LocalId>,
        span: Span,
    ) -> Option<()> {
        let Some(result) = result else {
            self.call_closure_into(callback, vec![Operand::move_local(item)], None, span);
            return Some(());
        };
        // Only filter needs to read the original element after the callback.
        let input = if wk == WellKnown::ArrayFilterMethod {
            Operand::copy_local(item)
        } else {
            Operand::move_local(item)
        };
        let mapped = self.call_closure(callback, vec![input], span)?;
        let ((some, next), value) = match wk {
            WellKnown::ArrayMapMethod => {
                self.push_array_item(result, Operand::move_local(mapped), span);
                return Some(());
            }
            WellKnown::ArrayFlatMapMethod => {
                let more = vec![Operand::move_local(mapped)];
                self.insert_into(symbols::RT_ARRAY_APPEND_ALL, result, more, span);
                return Some(());
            }
            WellKnown::ArrayFilterMethod => (self.b.fork(mapped, span), Operand::copy_local(item)),
            _ => {
                let blocks = self.b.branch_on_tag(mapped, OPT_SOME_TAG, span);
                (blocks, Operand::payload(mapped, OPT_SOME_TAG))
            }
        };
        self.b.switch_to_block(some);
        self.push_array_item(result, value, span);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
        Some(())
    }

    fn lower_array_test(
        &mut self,
        wk: WellKnown,
        array: LocalId,
        item_ty: MirType,
        element: &Ty,
        target: &HirExpr,
        span: Span,
    ) -> Option<LocalId> {
        let target = self.save_expr(target)?;
        // The empty input result changes exactly once, on a decisive item.
        let initial = wk == WellKnown::ArrayAllSatisfyMethod;
        let result = self.b.new_local(MirType::Bool, true, None, span);
        self.b.set(result, Operand::const_bool(initial), span);
        self.each(array, item_ty, span, |f, scan, item| {
            let matches = if wk == WellKnown::ArrayContainsMethod {
                let cancel = f.cleanup_edge(span);
                f.ctx.emit_value_equals(
                    &mut f.b,
                    Place::local(item),
                    Place::local(target),
                    element,
                    cancel,
                    span,
                )
            } else {
                f.call_closure(target, vec![Operand::move_local(item)], span)?
            };
            let stop = f.b.new_block();
            let advance = f.b.new_block();
            f.b.switch_int(
                Operand::move_local(matches),
                vec![(i128::from(!initial), stop)],
                advance,
                span,
            );
            f.b.switch_to_block(stop);
            f.b.set(result, Operand::const_bool(!initial), span);
            f.b.goto(scan.done, span);
            f.b.switch_to_block(advance);
            Some(())
        })?;
        Some(result)
    }

    /// The element at `idx` as an optional with its own claim.
    pub(in crate::lower_hir) fn array_element(
        &mut self,
        array: LocalId,
        idx: LocalId,
        optional: EnumId,
        span: Span,
    ) -> LocalId {
        let len = self.b.array_length(array, span);
        let index = || Operand::copy_local(idx);
        let above = self
            .b
            .test(BinaryOp::Ge, index(), Operand::const_i64(0), span);
        let below = self
            .b
            .test(BinaryOp::Lt, index(), Operand::move_local(len), span);
        let valid = self.b.test(
            BinaryOp::BitAnd,
            Operand::move_local(above),
            Operand::move_local(below),
            span,
        );
        let element = match &self.b.func().locals[array.index()].ty {
            MirType::Array(element) => (**element).clone(),
            other => other.clone(),
        };
        let out = self.b.new_temp(MirType::Enum(optional), None, span);
        let (some, none) = self.b.fork(valid, span);
        let done = self.b.new_block();

        self.b.switch_to_block(some);
        let item = self.b.array_item(array, idx, element, span);
        let item = vec![Operand::move_local(item)];
        self.b.set_variant(out, optional, OPT_SOME_TAG, item, span);
        self.b.goto(done, span);

        self.b.switch_to_block(none);
        self.b
            .set_variant(out, optional, OPT_NONE_TAG, Vec::new(), span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        out
    }

    /// Clamp `start` to `0...count` and `end` to `start...count`.
    fn lower_array_slice(
        &mut self,
        array: LocalId,
        range: LocalId,
        ret_ty: &Ty,
        span: Span,
    ) -> LocalId {
        let count = self.b.array_length(array, span);
        let bounds = [0, 1].map(|end| {
            let bound = self.b.new_local(MirType::i64(), true, None, span);
            self.b.set(bound, Operand::field(range, end), span);
            bound
        });
        let [start, end] = bounds;
        for (bound, op, limit) in [
            (start, BinaryOp::Gt, Operand::copy_local(count)),
            (start, BinaryOp::Lt, Operand::const_i64(0)),
            (end, BinaryOp::Gt, Operand::copy_local(count)),
            (end, BinaryOp::Lt, Operand::copy_local(start)),
        ] {
            let outside = self
                .b
                .test(op, Operand::copy_local(bound), limit.clone(), span);
            let (clamp, next) = self.b.fork(outside, span);
            self.b.switch_to_block(clamp);
            self.b.set(bound, limit, span);
            self.b.goto(next, span);
            self.b.switch_to_block(next);
        }
        let ty = self.lower_ty(ret_ty);
        let operands = vec![
            Operand::move_local(array),
            Operand::copy_local(start),
            Operand::copy_local(end),
        ];
        self.b
            .runtime_value(symbols::RT_ARRAY_SLICE, operands, ty, span)
    }

    pub(super) fn lower_dict_get_default(
        &mut self,
        dict: Operand,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let [key, fallback] = args else { return None };
        let key = self.eval_before(key, std::slice::from_ref(fallback))?;
        let fallback = self.eval(fallback)?;
        let ty = self.lower_ty(ret_ty);
        let optional = MirType::Enum(self.ctx.ensure_optional_mir(&ty));
        let found = self
            .b
            .runtime_value(symbols::RT_DICT_GET, vec![dict, key], optional, span);
        let out = self.b.new_temp(ty.clone(), None, span);
        let (some, none) = self.b.branch_on_tag(found, OPT_SOME_TAG, span);
        let done = self.b.new_block();
        self.b.switch_to_block(some);
        let value = self.take_payload(found, OPT_SOME_TAG, ty, span);
        self.b.set(out, value, span);
        self.b.goto(done, span);
        self.b.switch_to_block(none);
        self.b.set(out, fallback, span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        Some(Operand::move_local(out))
    }

    /// The members of a set or the entries of a dictionary that pass a test.
    pub(super) fn lower_table_filter(
        &mut self,
        (table, source): (Operand, &Ty),
        args: &[HirExpr],
        span: Span,
    ) -> Option<Operand> {
        let ty = self.ctx.lower_ty(source);
        let (key_ty, value_ty, insert) = match ty.clone() {
            MirType::Set(key) => (*key, None, symbols::RT_SET_INSERT),
            MirType::Dict(key, value) => (*key, Some(*value), symbols::RT_DICT_INSERT),
            _ => {
                self.emit_internal_error("expected a dictionary or a set", span);
                return None;
            }
        };
        let table = self.b.save(table, ty.clone(), span);
        let callback = self.save_expr(args.first()?)?;
        let (keys, values) = self.ctx.snapshot(&mut self.b, table.into(), source, span);
        let result = self.empty_buffer(ty, span);
        self.each(keys, key_ty, span, |f, scan, key| {
            let value = values.zip(value_ty);
            let value = value.map(|(values, ty)| f.b.array_item(values, scan.index, ty, span));
            let entry: Vec<_> = std::iter::once(key)
                .chain(value)
                .map(Operand::copy_local)
                .collect();
            let keep = f.call_closure(callback, entry.clone(), span)?;
            let (keeps, next) = f.b.fork(keep, span);
            f.b.switch_to_block(keeps);
            f.insert_into(insert, result, entry, span);
            f.b.goto(next, span);
            f.b.switch_to_block(next);
            Some(())
        })?;
        Some(Operand::move_local(result))
    }

    pub(super) fn lower_dict_map_values(
        &mut self,
        (dict, source): (Operand, &Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let ty = self.ctx.lower_ty(source);
        let MirType::Dict(key_ty, value_ty) = ty.clone() else {
            self.emit_internal_error("expected a dictionary receiver", span);
            return None;
        };
        let dict = self.b.save(dict, ty, span);
        let callback = self.save_expr(args.first()?)?;
        let ty = self.lower_ty(ret_ty);
        let (keys, Some(values)) = self.ctx.snapshot(&mut self.b, dict.into(), source, span) else {
            return None;
        };
        // The result has the same keys, so make room for all of them.
        let count = self.b.array_length(keys.clone(), span);
        let count = Operand::move_local(count);
        let result = self.buffer_with_capacity(symbols::RT_DICT_NEW, ty, count, span);
        self.each(keys, *key_ty, span, |f, scan, key| {
            let value = f.b.array_item(values, scan.index, *value_ty, span);
            let mapped = f.call_closure(callback, vec![Operand::move_local(value)], span)?;
            let entry = vec![Operand::move_local(key), Operand::move_local(mapped)];
            f.insert_into(symbols::RT_DICT_INSERT, result, entry, span);
            Some(())
        })?;
        Some(Operand::move_local(result))
    }

    pub(super) fn lower_set_from(
        &mut self,
        array: &HirExpr,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let array = self.save_expr(array)?;
        let ty = self.lower_ty(ret_ty);
        let MirType::Set(element) = ty.clone() else {
            self.emit_internal_error("expected a set", span);
            return None;
        };
        let len = self.b.array_length(array, span);
        let result =
            self.buffer_with_capacity(symbols::RT_SET_NEW, ty, Operand::move_local(len), span);
        self.each(array, *element, span, |f, _, item| {
            let item = vec![Operand::move_local(item)];
            f.insert_into(symbols::RT_SET_INSERT, result, item, span);
            Some(())
        })?;
        Some(Operand::move_local(result))
    }
}
