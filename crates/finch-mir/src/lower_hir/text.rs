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
        let blocks = (self.b.new_block(), self.b.new_block());
        self.b.branch(valid, blocks.0, blocks.1, span);

        self.b.switch_to_block(blocks.0);
        let scalar = self.b.compute(
            MirType::u32(),
            Rvalue::int_cast(32, false, Operand::move_local(saved)),
            span,
        );
        let some = Rvalue::variant(enum_id, OPT_SOME_TAG, vec![Operand::move_local(scalar)]);
        let none = Rvalue::variant(enum_id, OPT_NONE_TAG, vec![]);
        self.b.choose(out, blocks, (some, none), span);
        Operand::move_local(out)
    }
}
