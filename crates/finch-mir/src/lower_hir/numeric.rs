//! Resolve the source policy before reducing the width. The raw MIR cast
//! preserves low bits and is also used by compiler-generated ABI operations.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, IntKind, NumericConversion, Ty};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, int_kind_to_mir};
use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, EnumId, MirConst, MirType, Operand, Rvalue, TrapReason,
    UnaryOp,
};

impl FnLowerer<'_, '_> {
    pub(super) fn lower_numeric_conversion(
        &mut self,
        mode: NumericConversion,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let [arg] = args else {
            return self.internal_error_operand("expected one conversion operand", ret_ty, span);
        };
        let value = self.lower_expr(arg);
        if !self.is_live() {
            return Operand::const_void();
        }
        let source = self.resolve_ty(&arg.ty);
        let result = self.resolve_ty(ret_ty);
        let target = self.ctx.lower_ty(&result);
        match (mode, &source, &result) {
            (NumericConversion::Checked, Ty::Float64, Ty::Float64) => value,
            (NumericConversion::Checked, Ty::Int(_), Ty::Float64) => {
                self.scalar_cast(value, UnaryOp::IntToFloat, target, span)
            }
            (NumericConversion::Checked, Ty::Float64, Ty::Int(to)) => {
                // Cranelift checks the rounded-toward-zero result against a
                // full machine word. Narrow only after checking the target.
                let wide = if to.is_signed() {
                    IntKind::Int64
                } else {
                    IntKind::UInt64
                };
                let value = self.scalar_cast(
                    value,
                    UnaryOp::FloatToInt {
                        to_bits: 64,
                        to_signed: to.is_signed(),
                    },
                    int_kind_to_mir(wide),
                    span,
                );
                self.checked_integer(value, wide, *to, None, span)
            }
            (NumericConversion::Checked, Ty::Bool, Ty::Int(to))
            | (NumericConversion::Truncating, Ty::Int(_), Ty::Int(to)) => {
                self.integer_bits(value, *to, span)
            }
            (NumericConversion::Checked, Ty::Int(from), Ty::Int(to)) => {
                self.checked_integer(value, *from, *to, None, span)
            }
            (NumericConversion::Exact, Ty::Int(from), Ty::Optional(inner)) => {
                let (Ty::Int(to), MirType::Enum(id)) = (inner.as_ref(), target) else {
                    return self.internal_error_operand(
                        "invalid exact conversion target",
                        ret_ty,
                        span,
                    );
                };
                self.checked_integer(value, *from, *to, Some(id), span)
            }
            _ => self.internal_error_operand("invalid numeric conversion", ret_ty, span),
        }
    }

    fn scalar_cast(&mut self, operand: Operand, op: UnaryOp, ty: MirType, span: Span) -> Operand {
        let out = self.b.new_temp(ty, None, span);
        self.b.assign(out, Rvalue::UnaryOp { op, operand }, span);
        Operand::move_local(out)
    }

    fn integer_bits(&mut self, value: Operand, to: IntKind, span: Span) -> Operand {
        integer_bits(&mut self.b, value, to, span)
    }

    /// Both checked spellings compare in the source type, evaluating the
    /// input once. Omit comparisons whose result follows from its width.
    fn checked_integer(
        &mut self,
        value: Operand,
        from: IntKind,
        to: IntKind,
        optional: Option<EnumId>,
        span: Span,
    ) -> Operand {
        let (converted, failure) = checked_integer_bits(&mut self.b, value, from, to, span);
        let Some(enum_id) = optional else {
            if let Some(bad) = failure {
                let success = self.b.current_block();
                self.b.switch_to_block(bad);
                self.b.trap(TrapReason::ConversionOutOfRange, span);
                self.b.switch_to_block(success);
            }
            return converted;
        };

        let result = self.b.new_temp(MirType::Enum(enum_id), None, span);
        let variant = |tag, operands| Rvalue::Aggregate {
            kind: AggregateKind::Enum { enum_id, tag },
            operands,
        };
        self.b
            .assign(result, variant(OPT_SOME_TAG, vec![converted]), span);
        if let Some(bad) = failure {
            let done = self.b.new_block();
            self.b.goto(done, span);
            self.b.switch_to_block(bad);
            self.b
                .assign(result, variant(OPT_NONE_TAG, Vec::new()), span);
            self.b.goto(done, span);
            self.b.switch_to_block(done);
        }
        Operand::move_local(result)
    }
}

fn integer_bits(b: &mut MirBuilder, value: Operand, to: IntKind, span: Span) -> Operand {
    let out = b.new_temp(int_kind_to_mir(to), None, span);
    b.assign(
        out,
        Rvalue::UnaryOp {
            op: UnaryOp::IntCast {
                to_bits: to.bits(),
                to_signed: to.is_signed(),
            },
            operand: value,
        },
        span,
    );
    Operand::move_local(out)
}

/// Continue in the success block. Only the caller knows whether an
/// unrepresentable number should trap, produce `nil` or return a codec error.
pub(super) fn checked_integer_bits(
    b: &mut MirBuilder,
    value: Operand,
    from: IntKind,
    to: IntKind,
    span: Span,
) -> (Operand, Option<BlockId>) {
    if from == to {
        return (value, None);
    }
    let check_low = from.min_i128() < to.min_i128();
    let check_high = from.max_i128() > to.max_i128();
    if !check_low && !check_high {
        return (integer_bits(b, value, to, span), None);
    }
    let src = b.new_temp(int_kind_to_mir(from), None, span);
    b.assign(src, Rvalue::Use(value), span);
    let bad = b.new_block();
    for (needed, op, bound) in [
        (check_low, BinaryOp::Ge, to.min_i128()),
        (check_high, BinaryOp::Le, to.max_i128()),
    ] {
        if !needed {
            continue;
        }
        let passed = b.new_temp(MirType::Bool, None, span);
        b.assign(
            passed,
            Rvalue::BinaryOp {
                op,
                lhs: Operand::copy_local(src),
                rhs: Operand::Const(MirConst::Int {
                    value: bound,
                    bits: from.bits(),
                    signed: from.is_signed(),
                }),
            },
            span,
        );
        let next = b.new_block();
        b.switch_int(Operand::move_local(passed), vec![(1, next)], bad, span);
        b.switch_to_block(next);
    }

    (
        integer_bits(b, Operand::move_local(src), to, span),
        Some(bad),
    )
}
