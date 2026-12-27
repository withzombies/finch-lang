//! `if let`, `guard let` and `while let`. A name keeps its own condition in
//! the HIR. A tuple becomes the case `.some((a, b))`, so ownership, closures
//! and code generation treat both spellings alike.

use finch_diagnostics::Span;
use finch_syntax::ast::{Pattern, PatternKind};

use super::{FnChecker, Ty};
use crate::hir::{HirCondition, HirExpr, HirPattern, HirPatternKind};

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

    pub(super) fn bind_condition(
        &mut self,
        pattern: &Pattern,
        ty: &Ty,
        value: HirExpr,
    ) -> HirCondition {
        if let PatternKind::Binding { name, .. } = &pattern.kind {
            let local = self.declare(&name.name, ty.clone(), name.span).id;
            return HirCondition::Let { local, value };
        }
        let content = self.check_pattern(pattern, ty, false);
        let optional = self.where_env.normalize(self.ctx, &value.ty);
        let kind = match self.resolve_enum_case(&optional, "some") {
            Some((enum_def, tag, _)) => HirPatternKind::EnumCase {
                enum_def,
                tag,
                case_name: "some".to_string(),
                name_span: Span::DUMMY,
                args: vec![content],
            },
            None => HirPatternKind::Error,
        };
        let pattern = HirPattern {
            kind,
            ty: optional,
            span: pattern.span,
        };
        HirCondition::Case { pattern, value }
    }
}
