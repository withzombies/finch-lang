//! Performance and concurrency lints:
//! - `L0007` (`repeated-compile-in-loop`): compiling or building a regex inside `for`/`while`.
//! - `L0008` (`sequential-work-in-loop`): blocking/network/compression calls inside a
//!   sequential `for`/`while` loop (outside `withScope`/`spawn`).
//! - `L0009` (`manual-middleware-stack`): manual 3-layer nested
//!   `RetryingTransport(inner: DefaultHeadersTransport(inner: NativeHttpTransport()...))`.

use std::collections::BTreeMap;

use finch_sema::visit::{self, Visitor};
use finch_sema::{CallTarget, DefId, HirBlock, HirExpr, HirExprKind, ModuleId, Ty};
use finch_syntax::ast::visit::Visitor as _;
use finch_syntax::ast::{self, CallArg, Decl, Expr, ExprKind, Stmt, StmtKind};

use crate::rules::{LintContext, unwrap_grouped};
use crate::{CheckedModules, LintCode};

const SEQUENTIAL_WORK_CALLS: [(&str, &str); 7] = [
    ("client", "get"),
    ("client", "send"),
    ("http", "get"),
    ("http", "send"),
    ("compress", "gzip"),
    ("filesystem", "atomicWriteBytes"),
    ("fs", "atomicWriteBytes"),
];

/// Resolve the actual constructors once. A similarly named static method
/// on a user-defined type should never trigger this warning.
pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    let Some(regex) = modules.get(&ModuleId::STD_REGEX) else {
        return;
    };
    if !ctx.config.is_enabled(LintCode::L0007) {
        return;
    }
    let Some(ty) = regex.structs.iter().find(|s| s.name == "Regex") else {
        return;
    };
    let methods: BTreeMap<_, _> = regex
        .callables()
        .filter(|f| matches!(&f.owner_ty, Some(Ty::Struct { def, .. }) if *def == ty.def_id))
        .filter(|f| {
            matches!(
                f.name.as_str(),
                "compile" | "compileWith" | "build" | "buildWith"
            )
        })
        .map(|f| (f.def_id, f.name.as_str()))
        .collect();
    ctx.for_each_body(modules, |_, body, ctx| {
        visit::visit_block(
            body,
            &mut RegexLoops {
                methods: &methods,
                ctx,
            },
        );
    });
}

struct RegexLoops<'a, 'b> {
    methods: &'a BTreeMap<DefId, &'a str>,
    ctx: &'a mut LintContext<'b>,
}

impl Visitor<'_> for RegexLoops<'_, '_> {
    fn loop_body(&mut self, body: &HirBlock) -> bool {
        visit::visit_block(body, &mut |expr: &HirExpr| {
            if let HirExprKind::Call {
                target: CallTarget::Direct { def_id, .. },
                ..
            } = &expr.kind
                && let Some(name) = self.methods.get(def_id)
            {
                self.ctx.emit_warning(
                    LintCode::L0007,
                    expr.span,
                    format!("`Regex.{name}` called inside a loop"),
                    "the loop constructs a regular expression on each iteration",
                    "when the pattern is unchanged, build it before the loop and reuse it",
                );
            }
            true
        });
        false // The inner walk already visited all nested loops.
    }
}

/// Runs `L0008` and `L0009` on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    let check_l8 = !ctx.config.is_allowed(LintCode::L0008);
    let check_l9 = !ctx.config.is_allowed(LintCode::L0009);
    if (!check_l8 && !check_l9) || !ctx.should_lint_file(file.file) {
        return;
    }

    let mut visitor = PerfVisitor {
        ctx,
        check_l8,
        check_l9,
        loop_depth: 0,
        concurrent_depth: 0,
    };
    visitor.visit_source_file(file);
}

struct PerfVisitor<'a, 'b> {
    ctx: &'a mut LintContext<'b>,
    check_l8: bool,
    check_l9: bool,
    loop_depth: usize,
    concurrent_depth: usize,
}

impl<'ast> ast::visit::Visitor<'ast> for PerfVisitor<'_, '_> {
    /// The body of a declaration runs apart from the loop around it.
    fn visit_decl(&mut self, decl: &'ast Decl) {
        let outside = (self.loop_depth, self.concurrent_depth);
        (self.loop_depth, self.concurrent_depth) = (0, 0);
        ast::visit::walk_bodies(self, decl);
        (self.loop_depth, self.concurrent_depth) = outside;
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        let body = match &stmt.kind {
            StmtKind::While { conditions, body } => {
                ast::visit::walk_conditions(self, conditions);
                body
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                body
            }
            _ => return ast::visit::walk_stmt(self, stmt),
        };
        self.loop_depth = self.loop_depth.saturating_add(1);
        self.visit_block(body);
        self.loop_depth = self.loop_depth.saturating_sub(1);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let ExprKind::Call { callee, args, .. } = &expr.kind else {
            return ast::visit::walk_expr(self, expr);
        };
        if self.check_l8
            && self.loop_depth > 0
            && self.concurrent_depth == 0
            && let Some((recv, method)) = match_sequential_work_call(callee)
        {
            self.ctx.emit_warning(
                        LintCode::L0008,
                        expr.span,
                        format!("sequential `{recv}.{method}` call inside a loop"),
                        "executes one I/O or CPU-bound operation per iteration sequentially",
                        "consider parallelizing across green threads with `withScope` (`scope.spawn`) or `streams.parMap`",
                    );
        }

        if self.check_l9 && is_manual_middleware_stack(callee, args) {
            self.ctx.emit_warning(
                        LintCode::L0009,
                        expr.span,
                        "manual 3-layer HTTP middleware stack wrapping `NativeHttpTransport`",
                        "verbose nested transport construction",
                        "use `http.resilientClient(userAgent: ...)` or fluent `.withUserAgent(...).withRetries()` instead",
                    );
        }

        self.visit_expr(callee);
        let enters_concurrency = is_concurrency_scope_call(callee);
        for arg in args {
            let runs_apart = enters_concurrency
                && matches!(unwrap_grouped(&arg.value).kind, ExprKind::Closure { .. });
            let depth = self.concurrent_depth;
            self.concurrent_depth = depth.saturating_add(usize::from(runs_apart));
            self.visit_expr(&arg.value);
            self.concurrent_depth = depth;
        }
    }
}

fn match_sequential_work_call(callee: &Expr) -> Option<(&str, &str)> {
    let ExprKind::FieldAccess { receiver, field } = &unwrap_grouped(callee).kind else {
        return None;
    };
    let recv_name = last_ident(receiver)?;
    let method_name = field.name.as_str();
    SEQUENTIAL_WORK_CALLS
        .iter()
        .find(|&&(r, m)| r == recv_name && m == method_name)
        .copied()
}

fn is_concurrency_scope_call(callee: &Expr) -> bool {
    match &unwrap_grouped(callee).kind {
        ExprKind::Ident(id) => id.name == "withScope",
        ExprKind::FieldAccess { field, .. } => {
            matches!(
                field.name.as_str(),
                "spawn" | "serve" | "parMap" | "withScope"
            )
        }
        _ => false,
    }
}

fn is_manual_middleware_stack(callee: &Expr, args: &[CallArg]) -> bool {
    if call_type_name(callee) != Some("RetryingTransport") {
        return false;
    }
    let Some(mid_expr) = find_inner_arg(args) else {
        return false;
    };
    let ExprKind::Call {
        callee: mid_callee,
        args: mid_args,
        ..
    } = &unwrap_grouped(mid_expr).kind
    else {
        return false;
    };
    if call_type_name(mid_callee) != Some("DefaultHeadersTransport") {
        return false;
    }
    let Some(base_expr) = find_inner_arg(mid_args) else {
        return false;
    };
    let ExprKind::Call {
        callee: base_callee,
        ..
    } = &unwrap_grouped(base_expr).kind
    else {
        return false;
    };
    is_native_http_transport_callee(base_callee)
}

fn is_native_http_transport_callee(callee: &Expr) -> bool {
    if call_type_name(callee) == Some("NativeHttpTransport") {
        return true;
    }
    if let ExprKind::FieldAccess { receiver, field } = &unwrap_grouped(callee).kind
        && field.name == "default"
        && call_type_name(receiver) == Some("NativeHttpTransport")
    {
        return true;
    }
    false
}

fn find_inner_arg(args: &[CallArg]) -> Option<&Expr> {
    if let Some(labeled) = args
        .iter()
        .find(|a| a.label.as_ref().is_some_and(|l| l.name == "inner"))
    {
        return Some(&labeled.value);
    }
    args.first().filter(|a| a.label.is_none()).map(|a| &a.value)
}

fn call_type_name(expr: &Expr) -> Option<&str> {
    match &unwrap_grouped(expr).kind {
        ExprKind::Ident(id) => Some(id.name.as_str()),
        ExprKind::FieldAccess { field, .. } => Some(field.name.as_str()),
        ExprKind::TypeApply { target, .. } => call_type_name(target),
        _ => None,
    }
}

fn last_ident(expr: &Expr) -> Option<&str> {
    match &unwrap_grouped(expr).kind {
        ExprKind::Ident(id) => Some(id.name.as_str()),
        ExprKind::FieldAccess { field, .. } => Some(field.name.as_str()),
        _ => None,
    }
}
