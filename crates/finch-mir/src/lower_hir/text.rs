//! Typed Unicode operations shared by constructors and lazy string views.

use finch_abi::builtins::BuiltinId;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{MirCallee, MirType, Operand, Place, Rvalue};

impl FnLowerer<'_, '_> {
    pub(super) fn unicode_call(
        &mut self,
        id: BuiltinId,
        input: Operand,
        ty: MirType,
        span: Span,
    ) -> Operand {
        let out = self.b.new_temp(ty, None, span);
        self.b.call_next(
            MirCallee::Builtin(id),
            vec![input],
            Some(Place::local(out)),
            span,
        );
        Operand::move_local(out)
    }

    pub(super) fn scalar_from_int(&mut self, input: &HirExpr, span: Span) -> Operand {
        let number = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        let saved = self.b.save(number, MirType::i64(), span);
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
        self.b.branch(valid, some, none, span);
        self.b.switch_to_block(some);
        let scalar = self.b.compute(
            MirType::u32(),
            Rvalue::int_cast(32, false, Operand::move_local(saved)),
            span,
        );
        self.b.set_variant(
            out,
            enum_id,
            OPT_SOME_TAG,
            vec![Operand::move_local(scalar)],
            span,
        );
        self.b.goto(end, span);
        self.b.switch_to_block(none);
        self.b.set_variant(out, enum_id, OPT_NONE_TAG, vec![], span);
        self.b.goto(end, span);
        self.b.switch_to_block(end);
        Operand::move_local(out)
    }
}
