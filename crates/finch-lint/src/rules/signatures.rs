//! `L0004` (`anonymous-wide-tuple`) and `L0005` (`too-many-parameters`).

use finch_diagnostics::Span;
use finch_syntax::ast::{
    self, Decl, DeclKind, FuncDecl, ImplItem, InitDecl, Stmt, StmtKind, TypeExpr, TypeKind,
};

use crate::LintCode;
use crate::rules::{LintContext, walk_ast_decls_blocks};

/// Minimum tuple element count flagged by `L0004`.
pub const WIDE_TUPLE_THRESHOLD: usize = 3;

/// Maximum recommended parameter count before `L0005` triggers.
pub const MAX_RECOMMENDED_PARAMS: usize = 6;

/// Runs `L0004` and `L0005` on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    let check_l4 = !ctx.config.is_allowed(LintCode::L0004);
    let check_l5 = !ctx.config.is_allowed(LintCode::L0005);
    if (!check_l4 && !check_l5) || !ctx.should_lint_file(file.file) {
        return;
    }

    for decl in &file.decls {
        check_decl(decl, check_l4, check_l5, ctx);
    }

    // Also inspect any nested local function declarations inside blocks.
    walk_ast_decls_blocks(&file.decls, &mut |block| {
        for stmt in &block.stmts {
            check_stmt_nested_decl(stmt, check_l4, check_l5, ctx);
        }
    });
}

fn check_stmt_nested_decl(stmt: &Stmt, check_l4: bool, check_l5: bool, ctx: &mut LintContext<'_>) {
    if let StmtKind::Decl(decl) = &stmt.kind {
        check_decl(decl, check_l4, check_l5, ctx);
    }
}

fn check_decl(decl: &Decl, check_l4: bool, check_l5: bool, ctx: &mut LintContext<'_>) {
    match &decl.kind {
        DeclKind::Func(func) => check_func(func, decl.span, check_l4, check_l5, ctx),
        DeclKind::Trait(tr) => {
            for method in &tr.methods {
                check_func(method, method.span, check_l4, check_l5, ctx);
            }
        }
        DeclKind::Impl(imp) => {
            for item in &imp.items {
                match item {
                    ImplItem::Method(method) => {
                        check_func(method, method.span, check_l4, check_l5, ctx);
                    }
                    ImplItem::Init(init) => {
                        if check_l5 {
                            check_init(init, ctx);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn check_func(
    func: &FuncDecl,
    decl_span: Span,
    check_l4: bool,
    check_l5: bool,
    ctx: &mut LintContext<'_>,
) {
    if check_l4
        && let Some(ret_ty) = &func.ret_ty
        && let Some((tuple_span, arity)) = find_wide_tuple(ret_ty)
    {
        ctx.emit_warning_with_candidates(
            LintCode::L0004,
            tuple_span,
            &[decl_span, func.span, ret_ty.span, tuple_span],
            format!(
                "function `{}` returns a {arity}-element tuple",
                func.name.name
            ),
            format!("tuple with {arity} elements"),
            "define a named `struct` with labeled fields instead of returning a wide tuple",
            None,
        );
    }

    if check_l5 && func.params.len() > MAX_RECOMMENDED_PARAMS {
        let count = func.params.len();
        ctx.emit_warning_with_candidates(
            LintCode::L0005,
            func.name.span,
            &[decl_span, func.span, func.name.span],
            format!(
                "function `{}` takes {count} parameters (maximum recommended is {MAX_RECOMMENDED_PARAMS})",
                func.name.name
            ),
            format!("{count} parameters"),
            "group related parameters into a named `struct`",
            None,
        );
    }
}

fn check_init(init: &InitDecl, ctx: &mut LintContext<'_>) {
    if init.params.len() > MAX_RECOMMENDED_PARAMS {
        let count = init.params.len();
        ctx.emit_warning_with_candidates(
            LintCode::L0005,
            init.span,
            &[init.span],
            format!(
                "initializer takes {count} parameters (maximum recommended is {MAX_RECOMMENDED_PARAMS})"
            ),
            format!("{count} parameters"),
            "group related parameters into a named `struct`",
            None,
        );
    }
}

/// Searches `ty` (including wrappers such as `T?`, `Result<T, E>`, `[T]`, `[K: V]`,
/// `sending T`) for the first tuple with `>= WIDE_TUPLE_THRESHOLD` elements.
fn find_wide_tuple(ty: &TypeExpr) -> Option<(Span, usize)> {
    match &ty.kind {
        TypeKind::Tuple(elems) => {
            if elems.len() >= WIDE_TUPLE_THRESHOLD {
                return Some((ty.span, elems.len()));
            }
            for elem in elems {
                if let Some(found) = find_wide_tuple(&elem.ty) {
                    return Some(found);
                }
            }
            None
        }
        TypeKind::Optional(inner) | TypeKind::Array(inner) | TypeKind::Sending(inner) => {
            find_wide_tuple(inner)
        }
        TypeKind::Dict { key, value } => find_wide_tuple(key).or_else(|| find_wide_tuple(value)),
        TypeKind::Path { segments } => {
            for seg in segments {
                for arg in &seg.args {
                    if let Some(found) = find_wide_tuple(arg) {
                        return Some(found);
                    }
                }
            }
            None
        }
        TypeKind::Func { params, ret } => {
            for p in params {
                if let Some(found) = find_wide_tuple(p) {
                    return Some(found);
                }
            }
            find_wide_tuple(ret)
        }
        TypeKind::Existential(_) | TypeKind::Error => None,
    }
}
