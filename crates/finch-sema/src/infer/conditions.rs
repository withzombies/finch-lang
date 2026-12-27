//! `if let`, `guard let` and `while let`. A name becomes the case `.some(x)`
//! in the HIR and a tuple `.some((a, b))`, so ownership, closures and code
//! generation know one kind of condition that binds names.

use finch_diagnostics::Span;
use finch_syntax::ast::Pattern;

use super::{FnChecker, Ty};
use crate::hir::{HirCondition, HirExpr};

impl FnChecker<'_> {
    /// Open the one optional of a condition.
    pub(super) fn unwrap_condition(&mut self, ty: &Ty, span: Span) -> Ty {
        let hint = match self.where_env.normalize(self.ctx, ty) {
            Ty::Tuple(parts) if parts.iter().any(|p| matches!(p.ty, Ty::Optional(_))) => {
                Some("write one condition for each optional, as in `let a = x, let b = y`")
            }
            Ty::Tuple(_) => {
                Some("a tuple that is always there needs no condition. Use a `let` statement")
            }
            _ => None,
        };
        self.unwrap_optional_or(ty, span, hint)
    }

    /// `payload` is what the optional holds, and `declared` the type that the
    /// condition gives it. They differ in `if let shape: any Shape = circle`.
    pub(super) fn bind_condition(
        &mut self,
        pattern: &Pattern,
        declared: &Ty,
        payload: Ty,
        value: HirExpr,
    ) -> HirCondition {
        let mut content = self.check_pattern(pattern, declared, false);
        content.ty = payload;
        HirCondition::unwrapping(content, value)
    }
}
