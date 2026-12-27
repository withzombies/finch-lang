//! A trait can require a property. A type that has one of that name satisfies
//! it, whether the property is stored, computed or native.

use std::borrow::Cow;

use finch_diagnostics::Span;
use finch_syntax::ast::{self, Block, Expr};

use super::{FuncSig, FunctionBodies, SemaContext};
use crate::hir::{FuncKind, Vis};
use crate::ids::DefId;
use crate::infer::properties::own_property;
use crate::ty::Ty;

/// Gives each implementation in `parts` the properties that its trait declares
/// and its type already has, as if the block said `var count: Int { self.count }`.
/// A property that the block declares itself comes first.
pub(super) fn read_from_type(
    ctx: &mut SemaContext,
    parts: &[DefId],
    target: Span,
    bodies: &mut FunctionBodies<'_>,
) {
    for part in parts {
        let info = &ctx.impls[part];
        let Some(declared) = info.trait_def.and_then(|bound| ctx.traits.get(&bound)) else {
            continue;
        };
        let written = |name: &str| {
            let mut keys = info.methods.iter().map(|id| &ctx.funcs[id].callable_key);
            keys.any(|key| key.is_property && key.base_name == name)
        };
        let mut found = Vec::new();
        for id in &declared.methods {
            let requirement = &ctx.funcs[id];
            let name = &requirement.name;
            if requirement.callable_key.is_property
                && !written(name)
                && let Some(property) = own_property(ctx, &info.target_ty, name)
                && property.is_visible_in(ctx, info.module_id)
            {
                found.push((name.clone(), property.ty));
            }
        }
        for (name, ty) in found {
            add_reader(ctx, *part, name, ty, target, bodies);
        }
    }
}

fn add_reader(
    ctx: &mut SemaContext,
    part: DefId,
    name: String,
    ty: Ty,
    target: Span,
    bodies: &mut FunctionBodies<'_>,
) {
    let info = &ctx.impls[&part];
    let scope = (info.module_id, info.package_id);
    let vis = info
        .trait_def
        .and_then(|bound| ctx.defs.get(&bound))
        .map_or(Vis::Private, |bound| bound.vis);
    let (owner_def, trait_def) = (info.target_nominal, info.trait_def);
    let owner_ty = Some(info.target_ty.clone());
    let def_id = ctx.def_gen.next_id();
    let mut callable = FuncSig::new(
        def_id,
        scope,
        FuncKind::TraitImplMethod,
        &name,
        vec![],
        ty,
        target,
    );
    callable.callable_key.is_property = true;
    let reader = FuncSig {
        vis,
        owner_def,
        owner_ty,
        trait_def,
        impl_id: Some(part),
        has_body: true,
        ..callable
    };
    ctx.add_func(reader);

    // An error in this body points at the start of the type. The span is empty,
    // because the text there is not the expression.
    let id = ast::NodeId::DUMMY;
    let span = Span {
        end: target.start,
        ..target
    };
    let receiver = Expr {
        id,
        span,
        kind: ast::ExprKind::Ident(ast::Ident::new("self", span)),
    };
    let read = Expr {
        id,
        span,
        kind: ast::ExprKind::FieldAccess {
            receiver: Box::new(receiver),
            field: ast::Ident::new(&name, span),
        },
    };
    let stmt = ast::Stmt {
        id,
        span,
        kind: ast::StmtKind::Expr {
            expr: read,
            has_semi: false,
        },
    };
    let body = Block {
        id,
        span,
        stmts: vec![stmt],
    };
    bodies.blocks.insert(def_id, Cow::Owned(body));
    if let Some(info) = ctx.impls.get_mut(&part) {
        info.methods.push(def_id);
    }
}
