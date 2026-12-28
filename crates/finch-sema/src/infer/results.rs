//! A result-producing branch can determine a type that an earlier branch
//! left open. In `if fail { .err(reason) } else { .ok(42) }` both cases
//! must use the same concrete enum layout, including the unused payload.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{Block, CallArg, Expr, ExprKind};

use crate::collect::{EnumInfo, SemaContext};
use crate::hir::{
    CallTarget, HirBlock, HirEnumCase, HirExpr, HirExprKind, HirGenericParam, HirStmt, HirStmtKind,
    bind_generics,
};
use crate::ids::{DefId, TypeParamId, WellKnown};
use crate::ty::Ty;
use crate::visit::mutable::{Visitor, visit_block};

use super::{FnChecker, ty_matches_with_infer};

/// A call is checked against either its declared return type or the
/// optional result of the whole chain. Keep the two contexts distinct
/// until overload resolution supplies the method's return type.
#[derive(Clone, Copy)]
pub(super) enum CallContext<'a> {
    Direct(Option<&'a Ty>),
    Chained(Option<&'a Ty>),
}

impl<'a> CallContext<'a> {
    pub(super) fn payload(self) -> Option<&'a Ty> {
        match self {
            Self::Chained(Some(Ty::Optional(inner))) => Some(inner),
            Self::Direct(ty) | Self::Chained(ty) => ty,
        }
    }
}

impl FnChecker<'_> {
    /// Both `x?.echo(1)` and `x?.echo(.some(1))` can produce `UInt8?`.
    /// For a bare return parameter, carry a fresh variable through ordinary
    /// substitution (including `[T]` and `() -> T`) until an argument determines
    /// which type to use. An explicit type argument always wins.
    pub(super) fn seed_call_result(
        &mut self,
        context: CallContext<'_>,
        declared: &Ty,
        subst: &mut HashMap<TypeParamId, Ty>,
    ) -> Option<TypeParamId> {
        // A nested call such as `box?.run { identity(nil) }` can make the
        // same choice. Wait for its signature before selecting a hint.
        let context = match context {
            CallContext::Direct(Some(ty)) => self
                .optional_hint(ty)
                .map_or(context, |hint| CallContext::Chained(Some(hint))),
            _ => context,
        };
        let mut hint = context.payload();
        if let CallContext::Chained(Some(optional @ Ty::Optional(payload))) = context {
            if matches!(declared, Ty::Optional(_)) || matches!(**payload, Ty::Optional(_)) {
                hint = Some(optional);
            } else if let Ty::Param { id, .. } = declared
                && !subst.contains_key(id)
            {
                let optional = optional.clone();
                let variable = self.fresh_infer();
                self.optional_hints.push((variable.clone(), optional));
                subst.insert(*id, variable);
                return Some(*id);
            }
        }
        if let Some(hint) = hint {
            self.unify_into_subst(declared, hint, subst);
        }
        None
    }

    pub(super) fn finish_call_result(
        &mut self,
        parameter: Option<TypeParamId>,
        subst: &mut HashMap<TypeParamId, Ty>,
    ) {
        if let Some(id) = parameter
            && let Some((variable, Ty::Optional(payload))) = self.optional_hints.pop()
            && subst.get(&id) == Some(&variable)
        {
            subst.insert(id, *payload);
        }
    }

    fn optional_hint(&self, ty: &Ty) -> Option<&Ty> {
        if !matches!(ty, Ty::Infer(_)) {
            return None;
        }
        self.optional_hints
            .iter()
            .rev()
            .find_map(|(var, hint)| (var == ty).then_some(hint))
    }

    pub(super) fn has_hint(&self, ty: &Ty) -> bool {
        !matches!(ty, Ty::Infer(_)) || self.optional_hint(ty).is_some()
    }

    /// Constructors and unannotated closure inputs need a concrete type
    /// before their bodies can be checked. Default to the payload.
    pub(super) fn concrete_hint<'a>(&'a self, expected: Option<&'a Ty>) -> Option<&'a Ty> {
        match self.optional_hint(expected?) {
            Some(Ty::Optional(payload)) => Some(payload),
            _ => expected,
        }
    }

    /// A propagating closure must return a Result. When the enclosing
    /// chain allows Result or Result?, this settles the choice immediately.
    pub(super) fn propagation_error(&mut self) -> Option<Ty> {
        if let Some(Ty::Optional(payload)) = self.optional_hint(&self.ret_ty)
            && matches!(**payload, Ty::Result { .. })
        {
            self.ret_ty = (**payload).clone();
        }
        match &self.ret_ty {
            Ty::Result { err, .. } => Some((**err).clone()),
            _ => None,
        }
    }

    /// Branches pass the variable to their result expressions. Only a
    /// literal needs to choose a context. Prefer an enum's own cases even
    /// when the optional type declares a case with the same name.
    pub(super) fn literal_hint(&self, expr: &Expr, expected: Option<&Ty>) -> Option<Ty> {
        let optional @ Ty::Optional(payload) = self.optional_hint(expected?)? else {
            return None;
        };
        let case = match &expr.kind {
            ExprKind::Grouped(_)
            | ExprKind::Block(_)
            | ExprKind::If { .. }
            | ExprKind::Match { .. } => return None,
            ExprKind::NilLit => return Some(optional.clone()),
            ExprKind::ImplicitMember(case) => Some(case),
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::ImplicitMember(case) => Some(case),
                ExprKind::OptionalChain { .. } => return Some(optional.clone()),
                _ => return None,
            },
            _ => None,
        };
        if let Some(case) = case
            && self.resolve_enum_case(payload, &case.name).is_none()
            && self.resolve_enum_case(optional, &case.name).is_some()
        {
            return Some(optional.clone());
        }
        Some((**payload).clone())
    }

    /// A qualified enum constructor: its type arguments are written or
    /// inferred here, so their bounds are checked here.
    pub(super) fn check_enum_arguments(
        &mut self,
        einfo: &EnumInfo,
        case: &HirEnumCase,
        subst: HashMap<TypeParamId, Ty>,
        args: &[CallArg],
        mapping: &[usize],
        span: Span,
    ) -> HirExpr {
        let value = self.enum_arguments(einfo, case, subst, args, mapping, span);
        let types = value.ty.nominal_args();
        self.check_generic_param_bounds(&einfo.name, &einfo.generics, &types, span);
        value
    }

    /// Qualified and contextual generic enum constructors infer the same
    /// type arguments from their declared payload types. A type that
    /// `subst` gives with a part left to infer stays open for a later value.
    pub(super) fn enum_arguments(
        &mut self,
        einfo: &EnumInfo,
        case: &HirEnumCase,
        mut subst: HashMap<TypeParamId, Ty>,
        args: &[CallArg],
        mapping: &[usize],
        span: Span,
    ) -> HirExpr {
        let tdef = einfo.def_id;
        // An argument without a place in the case already has an error.
        let extra = Ty::Error;
        let fields = args
            .iter()
            .zip(mapping)
            .map(|(arg, &i)| (arg, case.payload.get(i).unwrap_or(&extra)));
        let complete = args.len() <= case.payload.len()
            && (0..case.payload.len())
                .all(|i| mapping.contains(&i) || case.default_at(i).is_some());
        let checked = self.infer_arguments(fields.clone(), &einfo.generics, &mut subst, None);
        let mut hargs = Vec::with_capacity(args.len());
        for ((arg, field), value) in fields.zip(checked) {
            let mut value = value.unwrap_or_else(|| HirExpr::error(arg.span));
            let expected = field.substitute(&subst, None);
            complete_argument(self.ctx, &mut value, &expected);
            self.check_argument_fits(&expected, &value, arg, "enum payload");
            hargs.push(value);
        }
        if complete && !hargs.iter().any(|a| a.ty.contains_error()) {
            self.uninferred_case(&einfo.name, &einfo.generics, &subst, &case.name, span);
        }
        let final_args: Vec<Ty> = einfo
            .generics
            .iter()
            .map(|gp| subst.get(&gp.id).cloned().unwrap_or(Ty::Error))
            .collect();
        if hargs.len() < case.payload.len() {
            let types = specialized_payload(einfo, case, &final_args);
            hargs = self.complete_payload(case, &types, mapping, hargs, span);
        }
        HirExpr::call(
            CallTarget::EnumVariant {
                enum_def: tdef,
                tag: case.tag,
            },
            hargs,
            enum_type(tdef, final_args),
            span,
        )
    }

    /// The type arguments that the context gives to a case of `def`.
    pub(super) fn expected_arguments(&self, def: DefId, expected: Option<&Ty>) -> Option<Vec<Ty>> {
        let expected = self.concrete_hint(expected)?;
        (expected.nominal_def() == Some(def)).then(|| expected.nominal_args())
    }

    /// `Result.ok(1)` alone does not say which error type it has. Report the
    /// first type parameter that neither a value nor the context has set.
    pub(super) fn uninferred_case(
        &mut self,
        owner: &str,
        generics: &[HirGenericParam],
        known: &HashMap<TypeParamId, Ty>,
        case: &str,
        span: Span,
    ) {
        let Some(open) = generics.iter().find(|p| !known.contains_key(&p.id)) else {
            return;
        };
        let shown: Vec<String> = generics
            .iter()
            .map(|p| match known.get(&p.id) {
                Some(ty) => self.ctx.display_ty(ty),
                None => p.name.clone(),
            })
            .collect();
        self.bag.emit(
            Diagnostic::error(format!(
                "cannot infer type argument `{}` for `{owner}.{case}`",
                open.name
            ))
            .with_code(codes::E0367)
            .with_primary_label(
                span,
                format!("nothing here gives a type for `{}`", open.name),
            )
            .with_help(format!(
                "annotate the result, or write `{owner}<{}>.{case}` with a type in place of `{}`",
                shown.join(", "),
                open.name
            )),
        );
    }

    pub(super) fn check_closure_body(
        &mut self,
        body: &Block,
        explicit: Option<Ty>,
        expected: Option<&Ty>,
    ) -> (HirBlock, Ty) {
        // A nested closure contributes no returns to its caller. Give
        // unannotated closures the same inference as generic callbacks.
        // A block ending in `return` diverges, but the closure returns Void.
        let fresh;
        let hint = match explicit.as_ref().or(expected) {
            Some(ty) => ty,
            None => {
                fresh = self.fresh_infer();
                &fresh
            }
        };
        let outer = std::mem::replace(&mut self.ret_ty, hint.clone());
        let outer_pending = std::mem::take(&mut self.pending_returns);
        self.discards = *hint == Ty::Void;
        let mut body = self.check_block(body, Some(hint));
        let returned = std::mem::replace(&mut self.ret_ty, outer);
        let pending = std::mem::replace(&mut self.pending_returns, outer_pending);

        // Check a fallthrough value against an explicit return annotation
        // or the type learned from an earlier return on another path.
        if (explicit.is_some() && returned != Ty::Void || hint.contains_infer())
            && !returned.contains_infer()
            && let Some(tail) = &body.tail_expr
            && !tail.ty.is_never()
        {
            complete_block(self.ctx, &mut body, &returned);
            self.check_body_fits(&returned, &body);
        }
        let result = if let Some(ty) = explicit {
            ty
        } else if let Some(tail) = &body.tail_expr
            && !tail.ty.is_never()
        {
            tail.ty.clone()
        } else if !matches!(returned, Ty::Infer(_)) {
            returned
        } else {
            body.ty.clone()
        };
        if pending && !result.contains_infer() {
            complete_returns(self.ctx, &mut body, &result);
        }
        (body, result)
    }
}

/// `T?` and `Result<T, E>` have their own representation.
pub(crate) fn enum_type(def: DefId, args: Vec<Ty>) -> Ty {
    match args.as_slice() {
        [ok, err] if def == WellKnown::Result.def_id() => Ty::result(ok.clone(), err.clone()),
        [value] if def == WellKnown::Optional.def_id() => Ty::optional(value.clone()),
        _ => Ty::Enum { def, args },
    }
}

/// A later argument may have supplied a missing payload type. Complete
/// only the earlier result, leaving any unknown input parameters alone.
pub(super) fn complete_argument(ctx: &SemaContext, expr: &mut HirExpr, expected: &Ty) {
    let Ty::Fn {
        params: inputs,
        ret: result,
        ..
    } = expected
    else {
        return complete_expr(ctx, expr, expected);
    };
    if let HirExprKind::ConvertFunction(inner) = &mut expr.kind {
        complete_argument(ctx, inner, expected);
        let promise = expr.ty.function_is_send().unwrap_or(false);
        expr.ty = inner.ty.clone().with_function_send(promise);
        return;
    }
    if let HirExprKind::Closure { ret_ty, body, .. } = &mut expr.kind
        && let Ty::Fn { params, ret, .. } = &mut expr.ty
        && params == inputs
        && refine(ret, result)
    {
        *ret_ty = (**result).clone();
        complete_block(ctx, body, result);
        complete_returns(ctx, body, result);
    }
}

pub(super) fn refine(hint: &mut Ty, actual: &Ty) -> bool {
    if hint.contains_infer()
        && !actual.is_error()
        && !actual.is_never()
        && !actual.contains_infer()
        && ty_matches_with_infer(hint, actual)
    {
        *hint = actual.clone();
        true
    } else {
        false
    }
}

pub(super) fn complete_block(ctx: &SemaContext, block: &mut HirBlock, ty: &Ty) {
    if refine(&mut block.ty, ty)
        && let Some(tail) = &mut block.tail_expr
    {
        complete_expr(ctx, tail, ty);
    }
}

/// The declaration behind an enum type and the arguments it was given.
/// `T?`, `Result<T, E>` and `Never` are the enums the prelude declares.
pub(crate) struct EnumCases<'a> {
    pub(crate) def: DefId,
    info: &'a EnumInfo,
    args: Vec<Ty>,
}

impl<'a> EnumCases<'a> {
    /// The cases in declaration order, which is also tag order.
    pub(crate) fn iter(&self) -> std::slice::Iter<'a, HirEnumCase> {
        self.info.cases.iter()
    }

    /// The payload types of `case` for this type's arguments.
    pub(crate) fn payload(&self, case: &HirEnumCase) -> Vec<Ty> {
        specialized_payload(self.info, case, &self.args)
    }
}

impl SemaContext {
    /// Patterns and exhaustiveness read every enum through this lookup.
    /// Other nominal types have no cases, and neither has an unknown enum.
    pub(crate) fn enum_cases(&self, ty: &Ty) -> Option<EnumCases<'_>> {
        if !matches!(
            ty,
            Ty::Optional(_) | Ty::Result { .. } | Ty::Enum { .. } | Ty::Never
        ) {
            return None;
        }
        let def = ty.nominal_def()?;
        let info = self.enums.get(&def)?;
        let args = ty.nominal_args();
        Some(EnumCases { def, info, args })
    }
}

/// Initial case lookup and later completion must use the same payload layout.
pub(super) fn specialized_payload(info: &EnumInfo, case: &HirEnumCase, args: &[Ty]) -> Vec<Ty> {
    if args.is_empty() || case.payload.is_empty() {
        return case.payload.clone();
    }
    let subst = bind_generics(&info.generics, args);
    case.payload
        .iter()
        .map(|ty| ty.substitute(&subst, None))
        .collect()
}

/// Follow only expressions contributing a value to this join. Locals,
/// conditions and the bodies of nested closures have their own context.
pub(super) fn complete_expr(ctx: &SemaContext, expr: &mut HirExpr, ty: &Ty) {
    if !refine(&mut expr.ty, ty) {
        return;
    }
    match (&mut expr.kind, ty) {
        (HirExprKind::Block(block), _) => complete_block(ctx, block, ty),
        (
            HirExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            },
            _,
        ) => {
            complete_block(ctx, then_branch, ty);
            complete_expr(ctx, other, ty);
        }
        (HirExprKind::Match { arms, .. }, _) => {
            for arm in arms {
                complete_expr(ctx, &mut arm.body, ty);
            }
        }
        (HirExprKind::Tuple(items), Ty::Tuple(fields)) => {
            for (item, field) in items.iter_mut().zip(fields) {
                complete_argument(ctx, item, &field.ty);
            }
        }
        (HirExprKind::ArrayLit(items), Ty::Array(element)) => {
            for item in items {
                complete_argument(ctx, item, element);
            }
        }
        // An empty set, or one that is made from the array of its items.
        (
            HirExprKind::Call {
                target:
                    CallTarget::Direct {
                        def_id, type_args, ..
                    },
                args,
                ..
            },
            Ty::Set(element),
        ) if [WellKnown::SetCtor, WellKnown::SetFromMethod]
            .map(WellKnown::def_id)
            .contains(def_id) =>
        {
            *type_args = vec![(**element).clone()];
            let array = Ty::array((**element).clone());
            for arg in args {
                complete_argument(ctx, arg, &array);
            }
        }
        (HirExprKind::DictLit(pairs), Ty::Dict(key, value)) => {
            for (k, v) in pairs {
                complete_argument(ctx, k, key);
                complete_argument(ctx, v, value);
            }
        }
        (
            HirExprKind::Call {
                target: CallTarget::EnumVariant { tag, .. },
                args,
                ..
            },
            _,
        ) => {
            if let Some(cases) = ctx.enum_cases(ty)
                && let Some(case) = cases.iter().find(|c| c.tag == *tag)
            {
                for (arg, field) in args.iter_mut().zip(cases.payload(case)) {
                    complete_argument(ctx, arg, &field);
                }
            }
        }
        _ => {}
    }
}

fn complete_returns(ctx: &SemaContext, body: &mut HirBlock, ty: &Ty) {
    struct Returns<'a> {
        ctx: &'a SemaContext,
        ty: &'a Ty,
    }

    impl Visitor for Returns<'_> {
        fn statement(&mut self, stmt: &mut HirStmt) {
            if let HirStmtKind::Return(Some(value)) = &mut stmt.kind {
                complete_expr(self.ctx, value, self.ty);
            }
        }

        fn expression(&mut self, expr: &mut HirExpr) -> bool {
            !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }

    visit_block(body, &mut Returns { ctx, ty });
}
