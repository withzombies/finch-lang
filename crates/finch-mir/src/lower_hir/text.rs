//! Typed Unicode operations shared by constructors and lazy string views.

use finch_abi::builtins::BuiltinId;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{AggregateKind, MirCallee, MirType, Operand, Place, Rvalue, UnaryOp};

impl FnLowerer<'_, '_> {
    pub(super) fn unicode_call(
        &mut self,
        id: BuiltinId,
        input: Operand,
        ty: MirType,
        span: Span,
    ) -> Operand {
        let out = self.b.new_temp(ty, None, span);
        let next = self.b.new_block();
        self.b.call(
            MirCallee::Builtin(id),
            vec![input],
            Some(Place::local(out)),
            next,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(next);
        Operand::move_local(out)
    }

    pub(super) fn scalar_from_int(&mut self, input: &HirExpr, span: Span) -> Operand {
        let number = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        let saved = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(saved, Rvalue::Use(number), span);
        let valid = self.unicode_call(
            BuiltinId::rt_text_valid_scalar,
            Operand::copy_local(saved),
            MirType::Bool,
            span,
        );
        let scalar_ty = Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]);
        let enum_id = self.ctx.ensure_optional_enum(&scalar_ty);
        let out = self.b.new_temp(MirType::Enum(enum_id), None, span);
        let some = self.b.new_block();
        let none = self.b.new_block();
        let end = self.b.new_block();
        self.b.switch_int(valid, vec![(1, some)], none, span);
        self.b.switch_to_block(some);
        let scalar = self.b.new_temp(MirType::u32(), None, span);
        self.b.assign(
            scalar,
            Rvalue::UnaryOp {
                op: UnaryOp::IntCast {
                    to_bits: 32,
                    to_signed: false,
                },
                operand: Operand::move_local(saved),
            },
            span,
        );
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id,
                    tag: OPT_SOME_TAG,
                },
                operands: vec![Operand::move_local(scalar)],
            },
            span,
        );
        self.b.goto(end, span);
        self.b.switch_to_block(none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id,
                    tag: OPT_NONE_TAG,
                },
                operands: vec![],
            },
            span,
        );
        self.b.goto(end, span);
        self.b.switch_to_block(end);
        Operand::move_local(out)
    }
}
