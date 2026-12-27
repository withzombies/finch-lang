//! The order of standard value types, which is total. NaN comes after every
//! number, `false` before `true` and `nil` before any value. Tuples compare
//! field by field and arrays element by element, a shorter one first.

use finch_abi::prelude_cases::OrderingCase;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::floats;
use super::fn_lower::FnLowerer;
use super::types::OPT_SOME_TAG;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, BlockId, LocalId, MirConst, MirType, Operand, Place};

const ORDER_LESS_TAG: u32 = OrderingCase::Less.tag();
const ORDER_EQUAL_TAG: u32 = OrderingCase::Equal.tag();
const ORDER_GREATER_TAG: u32 = OrderingCase::Greater.tag();

/// Where a comparison goes once it is decided. Equal values carry on.
#[derive(Clone, Copy)]
struct Exits {
    less: BlockId,
    greater: BlockId,
}

/// Whether the compiler supplies `compare(to:)` for this type.
fn has_builtin_order(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Bool
            | Ty::Int(_)
            | Ty::Float64
            | Ty::String
            | Ty::Optional(_)
            | Ty::Array(_)
            | Ty::Tuple(_)
    )
}

impl FnLowerer<'_, '_> {
    /// A sign that stands for `compare(to:)`, as it does wherever the type is
    /// a parameter, and in every sort and search.
    pub(super) fn total_relation(
        &mut self,
        op: BinaryOp,
        ty: &Ty,
        lhs: Operand,
        rhs: Operand,
        span: Span,
    ) -> LocalId {
        if *ty == Ty::Float64 {
            return floats::relation(&mut self.b, op, lhs, rhs, span);
        }
        self.relation(op, ty, lhs, rhs, span)
    }

    /// A sign between two values whose type is written out. It follows IEEE
    /// 754 for `Float64` and `compare(to:)` for every other type.
    pub(super) fn relation(
        &mut self,
        op: BinaryOp,
        ty: &Ty,
        lhs: Operand,
        rhs: Operand,
        span: Span,
    ) -> LocalId {
        let (left, right) = match ty {
            Ty::Int(_) | Ty::Float64 => (lhs, rhs),
            Ty::String => string_order(&mut self.b, lhs, rhs, span),
            _ => {
                if let Some(order) = self.builtin_ordering(ty, &lhs, &rhs, span) {
                    return self.ordering_test(order, op, span);
                }
                let Some(method) = self.ctx.resolve_trait_method_func(
                    WellKnown::Comparable.def_id(),
                    WellKnown::ComparableCompareMethod.def_id(),
                    ty,
                    &[],
                ) else {
                    self.emit_internal_error(
                        format!(
                            "missing Comparable implementation for {}",
                            self.ctx.package.display_ty(ty)
                        ),
                        span,
                    );
                    return self.b.new_temp(MirType::Bool, None, span);
                };
                let id = self.ctx.ensure_enum(WellKnown::Ordering.def_id(), &[]);
                let result = self.b.new_temp(MirType::Enum(id), None, span);
                self.call_direct(method, vec![lhs, rhs], Some(result), span);
                return self.ordering_test(result, op, span);
            }
        };
        self.b.test(op, left, right, span)
    }

    /// One comparison call suffices for all four tests. In particular,
    /// `a <= b` means the order returned was anything except greater.
    fn ordering_test(&mut self, result: LocalId, op: BinaryOp, span: Span) -> LocalId {
        let tag = self.b.tag(result, span);
        let test = if matches!(op, BinaryOp::Lt | BinaryOp::Gt) {
            BinaryOp::Eq
        } else {
            BinaryOp::Ne
        };
        let case = if matches!(op, BinaryOp::Lt | BinaryOp::Ge) {
            ORDER_LESS_TAG
        } else {
            ORDER_GREATER_TAG
        };
        self.b.test(
            test,
            Operand::move_local(tag),
            Operand::const_i64(case.into()),
            span,
        )
    }

    /// The result of `compare(to:)` for a type of the language.
    pub(super) fn builtin_ordering(
        &mut self,
        ty: &Ty,
        lhs: &Operand,
        rhs: &Operand,
        span: Span,
    ) -> Option<LocalId> {
        if !has_builtin_order(ty) {
            return None;
        }
        let exits = Exits {
            less: self.b.new_block(),
            greater: self.b.new_block(),
        };
        let mut snapshots = Vec::new();
        if *ty == Ty::String {
            // The runtime only reads the text, so it needs no claim here.
            let (order, zero) = string_order(&mut self.b, lhs.clone(), rhs.clone(), span);
            order_scalars(&mut self.b, order, zero, exits, span);
        } else {
            let mty = self.ctx.lower_ty(ty);
            let [left, right] = [lhs, rhs].map(|side| self.b.save(side.clone(), mty.clone(), span));
            let cancel = self.cleanup_edge(span);
            let sides = (Place::local(left), Place::local(right));
            self.ctx
                .emit_order(&mut self.b, sides, ty, exits, cancel, span);
            snapshots.extend([(left, mty.clone()), (right, mty)]);
        }
        let equal = self.b.new_block();
        self.b.goto(equal, span);

        let done = self.b.new_block();
        let enum_id = self.ctx.ensure_enum(WellKnown::Ordering.def_id(), &[]);
        let result = self.b.new_temp(MirType::Enum(enum_id), None, span);
        for (block, tag) in [
            (exits.less, ORDER_LESS_TAG),
            (equal, ORDER_EQUAL_TAG),
            (exits.greater, ORDER_GREATER_TAG),
        ] {
            self.b.switch_to_block(block);
            self.b.set_variant(result, enum_id, tag, vec![], span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        for (side, mty) in snapshots {
            self.release_snapshot(side, &mty, span);
        }
        Some(result)
    }
}

/// The two numbers whose order is that of the bytes of two strings.
fn string_order(b: &mut MirBuilder, lhs: Operand, rhs: Operand, span: Span) -> (Operand, Operand) {
    let order = b.runtime_value(symbols::RT_STRING_CMP, vec![lhs, rhs], MirType::i32(), span);
    (
        Operand::copy_local(order),
        Operand::Const(MirConst::Int {
            value: 0,
            bits: 32,
            signed: true,
        }),
    )
}

fn order_scalars(b: &mut MirBuilder, left: Operand, right: Operand, exits: Exits, span: Span) {
    for (op, decided) in [(BinaryOp::Lt, exits.less), (BinaryOp::Gt, exits.greater)] {
        let test = b.test(op, left.clone(), right.clone(), span);
        let next = b.new_block();
        b.branch(Operand::move_local(test), decided, next, span);
        b.switch_to_block(next);
    }
}

/// A single NaN sorts last. Two NaNs fall through to the same tie as signed
/// zeros. `floats::before` answers the same question with one test.
fn order_nan(b: &mut MirBuilder, left: &Operand, right: &Operand, exits: Exits, span: Span) {
    let mut differ = |left: &Operand, right: &Operand| {
        let test = b.test(BinaryOp::Ne, left.clone(), right.clone(), span);
        Operand::copy_local(test)
    };
    let left_nan = differ(left, left);
    let right_nan = differ(right, right);
    let one_nan = differ(&left_nan, &right_nan);
    let unordered = b.new_block();
    let ordered = b.new_block();
    b.branch(one_nan, unordered, ordered, span);
    b.switch_to_block(unordered);
    b.branch(left_nan, exits.greater, exits.less, span);
    b.switch_to_block(ordered);
}

impl LowerCtx<'_> {
    /// Leave through one of `exits` as soon as the order is known. Each part
    /// is read and compared at most once, from the outermost to the innermost.
    fn emit_order(
        &mut self,
        b: &mut MirBuilder,
        (lhs, rhs): (Place, Place),
        ty: &Ty,
        exits: Exits,
        cancel: Option<BlockId>,
        span: Span,
    ) {
        match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 => {
                let (left, right) = (Operand::Copy(lhs), Operand::Copy(rhs));
                if *ty == Ty::Float64 {
                    order_nan(b, &left, &right, exits, span);
                }
                order_scalars(b, left, right, exits, span);
            }
            Ty::String => {
                let (order, zero) = string_order(b, Operand::Copy(lhs), Operand::Copy(rhs), span);
                order_scalars(b, order, zero, exits, span);
            }
            Ty::Tuple(fields) => {
                for (index, field) in fields.iter().enumerate() {
                    let sides = (lhs.clone().field(index), rhs.clone().field(index));
                    self.emit_order(b, sides, &field.ty, exits, cancel, span);
                }
            }
            Ty::Optional(some) => {
                let left = b.tag(lhs.clone(), span);
                let right = b.tag(rhs.clone(), span);
                // Order by presence and not by tag.
                let present = i128::from(OPT_SOME_TAG);
                let [both, left_only, no_left, equal] = std::array::from_fn(|_| b.new_block());
                b.switch_int(
                    Operand::move_local(left),
                    vec![(present, left_only)],
                    no_left,
                    span,
                );
                for (block, matching, other) in [
                    (left_only, both, exits.greater),
                    (no_left, exits.less, equal),
                ] {
                    b.switch_to_block(block);
                    let right = Operand::copy_local(right);
                    b.switch_int(right, vec![(present, matching)], other, span);
                }
                b.switch_to_block(both);
                let sides = (
                    lhs.variant_payload(OPT_SOME_TAG, 0),
                    rhs.variant_payload(OPT_SOME_TAG, 0),
                );
                self.emit_order(b, sides, some, exits, cancel, span);
                b.goto(equal, span);
                b.switch_to_block(equal);
            }
            Ty::Array(element) => {
                let [left_len, right_len] =
                    [&lhs, &rhs].map(|side| b.array_length(side.clone(), span));
                let item_ty = self.lower_ty(element);
                let scan = b.count(Operand::const_i64(0), left_len, span);
                // The left array still has an element here.
                let more = b.test(
                    BinaryOp::Lt,
                    Operand::copy_local(scan.index),
                    Operand::copy_local(right_len),
                    span,
                );
                let both = b.new_block();
                b.branch(Operand::move_local(more), both, exits.greater, span);
                b.switch_to_block(both);
                let [left, right] = [lhs, rhs].map(|side| {
                    Place::local(b.array_item(side, scan.index, item_ty.clone(), span))
                });
                self.emit_order(b, (left, right), element, exits, cancel, span);
                b.advance(&scan, span);
                b.poll_or_cancel(scan.header, cancel, span);
                b.switch_to_block(scan.done);
                let (left, right) = (
                    Operand::copy_local(left_len),
                    Operand::copy_local(right_len),
                );
                order_scalars(b, left, right, exits, span);
            }
            _ => {
                let method = (WellKnown::Comparable, WellKnown::ComparableCompareMethod);
                let Some(compare) = self.witness(method, ty, &[]) else {
                    self.emit_internal_error(
                        format!(
                            "missing Comparable implementation for {}",
                            self.package.display_ty(ty)
                        ),
                        span,
                    );
                    return;
                };
                let id = self.ensure_enum(WellKnown::Ordering.def_id(), &[]);
                let order = b.new_temp(MirType::Enum(id), None, span);
                let args = vec![Operand::Copy(lhs), Operand::Copy(rhs)];
                b.call_finch(compare, args, Some(order.into()), cancel, span);
                let tag = b.tag(order, span);
                let equal = b.new_block();
                b.switch_int(
                    Operand::move_local(tag),
                    vec![
                        (ORDER_LESS_TAG.into(), exits.less),
                        (ORDER_GREATER_TAG.into(), exits.greater),
                    ],
                    equal,
                    span,
                );
                b.switch_to_block(equal);
            }
        }
    }
}
