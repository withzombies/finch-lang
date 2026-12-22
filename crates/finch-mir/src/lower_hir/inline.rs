//! Evaluate a function made of one expression in its caller.
//!
//! In `shop.order = shop.order.adding(x)` or `h.queue = queueEnqueue(h.queue, x)`
//! the field still holds the collection while the call runs. If the callee
//! only returns an updated value, the caller can apply that update itself.

use std::collections::HashMap;

use finch_sema::hir::{HirFunction, HirLocal};
use finch_sema::updates::single_expression;
use finch_sema::{CallTarget, HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, TypeParamId};

use super::fn_lower::{FnLowerer, LocalBinding};

/// Calls expanded inside each other. Finch programs rarely nest updates
/// deeper, and a recursive function must not expand forever.
const MAX_DEPTH: usize = 4;

/// A call to such a function.
pub(super) struct Inlined<'pkg> {
    pub body: &'pkg HirExpr,
    /// The callee's name for the receiver and each argument, in order.
    pub params: Vec<SemaLocalId>,
    function: &'pkg HirFunction,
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

/// The receiver and arguments of a call, in evaluation order.
pub(super) fn call_inputs(expr: &HirExpr) -> impl Iterator<Item = &HirExpr> {
    let (receiver, args) = match &expr.kind {
        HirExprKind::Call { receiver, args, .. } => (receiver.as_deref(), args.as_slice()),
        _ => (None, &[][..]),
    };
    receiver.into_iter().chain(args)
}

impl<'pkg> FnLowerer<'_, 'pkg> {
    pub(super) fn inlined(&self, expr: &HirExpr, depth: usize) -> Option<Inlined<'pkg>> {
        let HirExprKind::Call {
            receiver,
            target: CallTarget::Direct {
                def_id, type_args, ..
            },
            ..
        } = &expr.kind
        else {
            return None;
        };
        if depth >= MAX_DEPTH || self.ctx.package.runtime_builtins.contains_key(def_id) {
            return None;
        }
        let function = self.ctx.functions.get(def_id).copied()?;
        let body = single_expression(function)?;
        let owner = receiver.as_deref().map(|value| self.resolve_ty(&value.ty));
        if !matches!(owner, None | Some(Ty::Struct { .. })) {
            return None;
        }
        let own = function.locals.iter().filter(|local| local.is_self);
        let params: Vec<_> = own
            .map(|local| local.id)
            .chain(function.params.iter().map(|param| param.local_id))
            .collect();
        if params.len() != call_inputs(expr).count() {
            return None;
        }
        let type_args: Vec<Ty> = type_args.iter().map(|ty| self.resolve_ty(ty)).collect();
        let subst = self
            .ctx
            .build_fn_subst(function, owner.as_ref(), &type_args);
        // An ordinary call would also convert an argument to its parameter.
        let args = call_inputs(expr).skip(usize::from(owner.is_some()));
        for (param, arg) in function.params.iter().zip(args) {
            let wanted = self.ctx.resolve_ty(&param.ty, &subst, owner.as_ref());
            if wanted.is_noncopyable() || wanted != self.resolve_ty(&arg.ty) {
                return None;
            }
        }
        Some(Inlined {
            body,
            params,
            function,
            owner,
            subst,
        })
    }

    /// Resolve names as the inlined body would. Local IDs repeat between
    /// functions, so replace the whole table. The result restores it.
    pub(super) fn enter_names(&mut self, inlined: &Inlined<'pkg>) -> Names {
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
