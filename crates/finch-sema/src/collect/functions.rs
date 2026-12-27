//! Collects functions, tests, module bindings and their signatures.

use std::borrow::Cow;
use std::collections::HashSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::{self, Block, Expr, FuncDecl, InitDecl, ModuleLetDecl, Param};

use super::type_resolve::{
    TypeParams, TypeScope, refuse_builtin_name, resolve_generic_params, resolve_type_expr,
    resolve_where_clause,
};
use super::{
    ConstantOwner, DefKind, FuncSig, FunctionBodies, ModuleLetInfo, ParamSig, SemaContext, to_vis,
};
use crate::hir::{FuncKind, Vis};
use crate::ids::{DefId, ModuleId, PackageId};
use crate::ty::Ty;

pub(super) fn collect_free_func<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &'src FuncDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    if f.name.name == "init" {
        bag.emit(
            Diagnostic::error("`init` declarations are only allowed inside `impl Type` blocks")
                .with_code(codes::E0223)
                .with_primary_label(f.span, "standalone `init` is not permitted"),
        );
        return;
    }
    refuse_builtin_name(&f.name, bag);
    let fdef = collect_func_sig(
        ctx,
        (mid, pkg_id),
        f,
        FuncKind::Free,
        to_vis(f.vis),
        None,
        None,
        None,
        None,
        &TypeParams::default(),
        bag,
    );
    bodies.record(fdef, f.body.as_ref());
    let key = ctx.funcs[&fdef].callable_key.clone();
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.add_func(key, &f.name.name, fdef);
    }
    if f.is_test {
        collect_test_cases(ctx, mid, pkg_id, f, fdef, bodies, bag);
    }
}

/// A test draws all of its values or none, and only then it has tries.
fn draw_misuse(f: &FuncDecl, draw: Option<usize>) -> Option<Diagnostic> {
    let refused = |message: &str| Diagnostic::error(message).with_code(codes::E0237);
    let Some(draw) = draw else {
        return f.test_options.tries.map(|_| {
            refused("only a test that draws values has `tries:`").with_primary_label(
                f.test_attr_span.unwrap_or(f.name.span),
                "take a `testing.Draw`, or remove `tries:`",
            )
        });
    };
    let instead = "use `draw.int(in:)`, or `@Test(arguments: [...])` without a `testing.Draw`";
    let other = f
        .params
        .iter()
        .enumerate()
        .find(|(index, _)| *index != draw);
    let extra = other.map(|(_, param)| param.span);
    let extra = extra.or_else(|| f.generics.first().map(|param| param.span));
    let extra = extra.or_else(|| f.test_cases.first().map(|case| case.span));
    extra.map(|span| {
        refused("a test that draws values takes nothing else").with_primary_label(span, instead)
    })
}

/// `.start()`, which makes the `testing.Draw` of a test. Only a case that the
/// compiler generated may call it.
fn new_draw(span: Span) -> Expr {
    let expr = |kind| Expr {
        id: ast::NodeId::DUMMY,
        span,
        kind,
    };
    expr(ast::ExprKind::Call {
        callee: Box::new(expr(ast::ExprKind::ImplicitMember(ast::Ident::new(
            "start", span,
        )))),
        type_args: Vec::new(),
        args: Vec::new(),
    })
}

pub(super) fn collect_test_cases(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
    fdef: DefId,
    bodies: &mut FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) {
    let params = &ctx.funcs[&fdef].params;
    let draw = params.iter().position(|param| ctx.is_draw(&param.ty));
    if let Some(why) = draw_misuse(f, draw) {
        bag.emit(why);
        return;
    }
    if !f.generics.is_empty() || (f.test_cases.is_empty() && !f.params.is_empty() && draw.is_none())
    {
        bag.emit(
            Diagnostic::error("a test requires concrete arguments for every parameter")
                .with_code(codes::E0238)
                .with_primary_label(
                    f.name.span,
                    "use a nongeneric signature and supply `@Test(arguments: [...])`",
                ),
        );
        return;
    }
    let returns_result = match &ctx.funcs[&fdef].ret_ty {
        Ty::Void | Ty::Error => false,
        Ty::Result { ok, .. } if matches!(**ok, Ty::Void | Ty::Error) => true,
        _ => {
            bag.emit(
                Diagnostic::error("a test returns nothing or `Result<Void, E>`")
                    .with_code(codes::E0238)
                    .with_primary_label(
                        f.ret_ty.as_ref().map_or(f.name.span, |ty| ty.span),
                        "nothing would read this value",
                    ),
            );
            return;
        }
    };
    // The harness calls a test directly if it has no arguments and no result.
    let only = ast::TestCase {
        name: f.name.name.clone(),
        arguments: draw.map(|_| new_draw(f.name.span)).into_iter().collect(),
        span: f.name.span,
    };
    let mut test_options = f.test_options.clone();
    if draw.is_some() {
        test_options.tries.get_or_insert(ast::USUAL_TRIES);
    }
    let cases = if (returns_result || draw.is_some()) && f.test_cases.is_empty() {
        std::slice::from_ref(&only)
    } else {
        &f.test_cases
    };
    for (index, case) in cases.iter().enumerate() {
        let is_row = !f.test_cases.is_empty();
        if case.arguments.len() != f.params.len() || (is_row && f.params.is_empty()) {
            bag.emit(
                Diagnostic::error(format!(
                    "test case {index} supplies {} arguments for {} parameters",
                    case.arguments.len(),
                    f.params.len(),
                ))
                .with_code(codes::E0238)
                .with_primary_label(case.span, "supply one value per parameter")
                .with_secondary_label(f.name.span, "test declared here"),
            );
            continue;
        }
        // Each row is a real zero-argument test calling the checked body.
        // Normal call checking supplies contextual types, labels, ownership
        // checks and diagnostics using the original argument spans.
        let id = ast::NodeId::DUMMY;
        let span = case.span;
        let callee = Expr {
            id,
            span,
            kind: ast::ExprKind::Ident(ast::Ident::new(&f.name.name, span)),
        };
        let args = f
            .params
            .iter()
            .zip(&case.arguments)
            .map(|(param, expr)| ast::CallArg {
                label: param
                    .external_label()
                    .map(|label| ast::Ident::new(label, expr.span)),
                value: expr.clone(),
                move_span: None,
                is_trailing_closure: false,
                span: expr.span,
            })
            .collect();
        let expr = Expr {
            id,
            span,
            kind: ast::ExprKind::Call {
                callee: Box::new(callee),
                type_args: Vec::new(),
                args,
            },
        };
        let expr = if returns_result {
            let kind = ast::ExprKind::Check {
                kind: ast::CheckKind::TestCall,
                expr: Box::new(expr),
                source_text: case.name.clone(),
            };
            Expr { id, span, kind }
        } else {
            expr
        };
        let stmt = ast::Stmt {
            id,
            span,
            kind: ast::StmtKind::Expr {
                expr,
                has_semi: true,
            },
        };
        let wrapper = FuncDecl {
            id,
            span,
            doc: None,
            is_test: true,
            test_attr_span: f.test_attr_span,
            test_cases: Vec::new(),
            test_options: test_options.clone(),
            vis: ast::Visibility::Private,
            is_static: false,
            is_property: false,
            name: ast::Ident::new(&case.name, span),
            generics: Vec::new(),
            params: Vec::new(),
            ret_ty: None,
            where_clause: None,
            body: Some(Block {
                id,
                span,
                stmts: vec![stmt],
            }),
        };
        let def = collect_func_sig(
            ctx,
            (mid, pkg_id),
            &wrapper,
            FuncKind::Free,
            Vis::Private,
            None,
            None,
            None,
            None,
            &TypeParams::default(),
            bag,
        );
        if let Some(body) = wrapper.body {
            bodies.blocks.insert(def, Cow::Owned(body));
        }
        if let Some(scope) = ctx.modules.get_mut(&mid) {
            scope.test_cases.push(def);
        }
    }
}

pub(super) fn collect_module_let(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ml: &ModuleLetDecl,
    bag: &mut DiagnosticBag,
) {
    let def_id = ctx.def_gen.next_id();
    ctx.register_def(
        def_id,
        (mid, pkg_id),
        &ml.name.name,
        to_vis(ml.vis),
        DefKind::ModuleLet,
        ml.span,
    );
    ctx.set_name_span(def_id, ml.name.span);
    record_binding(ctx, def_id, (mid, pkg_id), ml, None, bag);
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        if let Some(&prev) = m.values.get(&ml.name.name) {
            let prev_span = ctx.defs[&prev].span;
            bag.emit(
                Diagnostic::error(format!("duplicate module binding `{}`", ml.name.name))
                    .with_code(codes::E0224)
                    .with_primary_label(ml.name.span, "redeclared here")
                    .with_secondary_label(prev_span, "first declared here"),
            );
        } else {
            m.values.insert(ml.name.name.clone(), def_id);
        }
    }
}

pub(super) fn record_binding(
    ctx: &mut SemaContext,
    def_id: DefId,
    (module_id, package_id): (ModuleId, PackageId),
    binding: &ModuleLetDecl,
    owner: Option<(ConstantOwner, TypeScope<'_>)>,
    bag: &mut DiagnosticBag,
) {
    let params = TypeParams::default();
    let scope = owner.map_or(
        TypeScope {
            module: module_id,
            params: &params,
            self_ty: None,
            in_trait: None,
        },
        |(_, scope)| scope,
    );
    let annotated_ty = binding
        .ty
        .as_ref()
        .map(|te| resolve_type_expr(ctx, scope, te, bag));
    ctx.module_lets.insert(
        def_id,
        ModuleLetInfo {
            def_id,
            module_id,
            package_id,
            name: binding.name.name.clone(),
            vis: to_vis(binding.vis),
            owner: owner.map(|(owner, _)| owner),
            is_var: binding.is_var,
            annotated_ty: annotated_ty.clone(),
            ty: annotated_ty.unwrap_or(Ty::Error),
            ast_init: binding.init.clone(),
            const_val: None,
            const_error: None,
            span: binding.span,
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_func_sig(
    ctx: &mut SemaContext,
    home: (ModuleId, PackageId),
    f: &FuncDecl,
    kind: FuncKind,
    vis: Vis,
    owner_def: Option<DefId>,
    owner_ty: Option<Ty>,
    trait_def: Option<DefId>,
    impl_id: Option<DefId>,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let (mid, _) = home;
    let def_id = ctx.def_gen.next_id();
    let generics = resolve_generic_params(ctx, mid, &f.generics, bag);
    let mut type_params = outer.clone();
    type_params.extend(&generics);
    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: owner_ty.as_ref(),
        in_trait: trait_def,
    };
    let params = collect_params(ctx, scope, &f.params, bag);
    let ret_ty = match &f.ret_ty {
        Some(rt) => resolve_type_expr(ctx, scope, rt, bag),
        None => Ty::Void,
    };
    let where_predicates = resolve_where_clause(ctx, scope, f.where_clause.as_ref(), bag);
    let mut callable = FuncSig::new(def_id, home, kind, &f.name.name, params, ret_ty, f.span);
    callable.callable_key.is_property = f.is_property;

    ctx.add_func(FuncSig {
        vis,
        is_test: f.is_test,
        test_options: f.test_options.clone(),
        is_static: f.is_static,
        owner_def,
        owner_ty,
        trait_def,
        impl_id,
        generics,
        where_predicates,
        has_body: f.body.is_some(),
        ..callable
    });
    ctx.set_name_span(def_id, f.name.span);
    def_id
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_init_sig(
    ctx: &mut SemaContext,
    home: (ModuleId, PackageId),
    init: &InitDecl,
    owner_def: Option<DefId>,
    owner_ty: &Ty,
    impl_id: DefId,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let (mid, _) = home;
    let def_id = ctx.def_gen.next_id();
    let scope = TypeScope {
        module: mid,
        params: outer,
        self_ty: Some(owner_ty),
        in_trait: None,
    };
    let params = collect_params(ctx, scope, &init.params, bag);
    let where_predicates = resolve_where_clause(ctx, scope, init.where_clause.as_ref(), bag);
    let ret_ty = owner_ty.clone();
    ctx.add_func(FuncSig {
        vis: to_vis(init.vis),
        is_static: true,
        owner_def,
        owner_ty: Some(owner_ty.clone()),
        impl_id: Some(impl_id),
        where_predicates,
        has_body: true,
        ..FuncSig::new(
            def_id,
            home,
            FuncKind::Init,
            "init",
            params,
            ret_ty,
            init.span,
        )
    })
}

pub(super) fn collect_params(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    params: &[Param],
    bag: &mut DiagnosticBag,
) -> Vec<ParamSig> {
    let mut out = Vec::with_capacity(params.len());
    let mut seen_names = HashSet::new();
    for (idx, p) in params.iter().enumerate() {
        if !seen_names.insert(p.int_name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!("duplicate parameter name `{}`", p.int_name.name))
                    .with_code(codes::E0227)
                    .with_primary_label(p.int_name.span, "duplicate parameter"),
            );
        }
        if p.is_variadic && idx + 1 != params.len() {
            bag.emit(
                Diagnostic::error("variadic parameter must be the final parameter")
                    .with_code(codes::E0228)
                    .with_primary_label(p.span, "variadic parameter only permitted at end of list"),
            );
        }
        let mut ty = resolve_type_expr(ctx, scope, &p.ty, bag);
        if p.is_variadic {
            ty = Ty::array(ty);
        }
        let label = p.external_label().map(ToString::to_string);
        out.push(ParamSig {
            is_variadic: p.is_variadic,
            default_expr: p.default.clone(),
            ..ParamSig::new(label, p.int_name.name.clone(), ty, p.span)
        });
    }
    out
}
