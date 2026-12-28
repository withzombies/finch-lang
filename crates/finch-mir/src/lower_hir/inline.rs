//! Evaluate a function made of one expression in its caller. See
//! [`finch_sema::updates::expansion`] for the calls that allow it.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::hir::{HirFunction, HirLocal};
use finch_sema::updates::{Expansion, expansion};
use finch_sema::{CallTarget, HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, TypeParamId};

use super::fn_lower::{FnLowerer, LocalBinding};

/// A call to such a function.
pub(super) struct Inlined<'e> {
    /// Of the block that `body` is the value of.
    pub span: Span,
    pub body: &'e HirExpr,
    /// The callee's name for the receiver and each argument, in order.
    pub params: Vec<SemaLocalId>,
    function: &'e HirFunction,
    owner: Option<Ty>,
    subst: HashMap<TypeParamId, Ty>,
}

/// The names and types that one function body can refer to.
pub(super) struct Names {
    subst: HashMap<TypeParamId, Ty>,
    self_ty: Option<Ty>,
    self_id: Option<SemaLocalId>,
    locals: HashMap<SemaLocalId, LocalBinding>,
    tys: HashMap<SemaLocalId, Ty>,
    meta: HashMap<SemaLocalId, HirLocal>,
}

impl<'pkg> FnLowerer<'_, 'pkg> {
    pub(super) fn inlined(&self, expr: &HirExpr, depth: usize) -> Option<Inlined<'pkg>> {
        let HirExprKind::Call {
            receiver,
            target:
                CallTarget::Direct {
                    def_id,
                    type_args,
                    static_receiver,
                },
            ..
        } = &expr.kind
        else {
            return None;
        };
        if self.ctx.package.runtime_builtins.contains_key(def_id) {
            return None;
        }
        let function = self.ctx.functions.get(def_id).copied()?;
        let owner = receiver.as_deref().map(|value| &value.ty);
        let owner = owner
            .or(static_receiver.as_deref())
            .map(|ty| self.resolve_ty(ty));
        let type_args: Vec<Ty> = type_args.iter().map(|ty| self.resolve_ty(ty)).collect();
        let subst = self
            .ctx
            .build_fn_subst(function, owner.as_ref(), &type_args);
        let passes_unchanged = |param: &Ty, arg: &HirExpr| {
            let wanted = self.ctx.resolve_ty(param, &subst, owner.as_ref());
            !wanted.is_noncopyable() && wanted == self.resolve_ty(&arg.ty)
        };
        let Expansion { body, params } =
            expansion(expr, function, depth, &*self.ctx, passes_unchanged)?;
        Some(Inlined {
            span: function.body.as_ref()?.span,
            body,
            params,
            function,
            owner,
            subst,
        })
    }

    /// Resolve names as the inlined body would. Local IDs repeat between
    /// functions, so replace the whole table. The result restores it.
    pub(super) fn enter_names(&mut self, inlined: &Inlined<'_>) -> Names {
        let locals = &inlined.function.locals;
        let resolve = |ty| {
            self.ctx
                .resolve_ty(ty, &inlined.subst, inlined.owner.as_ref())
        };
        self.exchange_names(Names {
            subst: inlined.subst.clone(),
            self_ty: inlined.owner.clone(),
            self_id: locals.iter().find(|local| local.is_self).map(|own| own.id),
            locals: HashMap::new(),
            tys: locals
                .iter()
                .map(|local| (local.id, resolve(&local.ty)))
                .collect(),
            meta: locals
                .iter()
                .map(|local| (local.id, local.clone()))
                .collect(),
        })
    }

    pub(super) fn exchange_names(&mut self, next: Names) -> Names {
        use std::mem::replace;
        Names {
            subst: replace(&mut self.subst, next.subst),
            self_ty: replace(&mut self.self_ty, next.self_ty),
            self_id: replace(&mut self.self_sema_local, next.self_id),
            locals: replace(&mut self.locals, next.locals),
            tys: replace(&mut self.local_tys, next.tys),
            meta: replace(&mut self.hir_locals_meta, next.meta),
        }
    }
}
