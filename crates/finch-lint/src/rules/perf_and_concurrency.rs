//! Performance and concurrency lints:
//! - `L0007` (`repeated-compile-in-loop`): compiling or building a regex inside `for`/`while`.
//! - `L0008` (`sequential-work-in-loop`): blocking/network/compression calls inside a
//!   sequential `for`/`while` loop (outside `withScope`/`spawn`).
//! - `L0009` (`manual-middleware-stack`): manual 3-layer nested
//!   `RetryingTransport(inner: DefaultHeadersTransport(inner: NativeHttpTransport()...))`.

use std::collections::BTreeMap;

use finch_sema::visit::{self, Visitor};
use finch_sema::{CallTarget, DefId, HirBlock, HirExpr, HirExprKind, ModuleId, Ty};
use finch_syntax::ast::{
    self, Block, CallArg, Decl, DeclKind, Expr, ExprKind, IfCondition, ImplItem, Stmt, StmtKind,
};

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
    visitor.visit_decls(&file.decls);
}

struct PerfVisitor<'a, 'b> {
    ctx: &'a mut LintContext<'b>,
    check_l8: bool,
    check_l9: bool,
    loop_depth: usize,
    concurrent_depth: usize,
}

impl PerfVisitor<'_, '_> {
    fn visit_decls(&mut self, decls: &[Decl]) {
        for decl in decls {
            match &decl.kind {
                DeclKind::Func(func) => {
                    if let Some(body) = &func.body {
                        self.visit_isolated_block(body);
                    }
                }
                DeclKind::Struct(s) => {
                    for prop in &s.computed_props {
                        self.visit_isolated_block(&prop.body);
                    }
                }
                DeclKind::Class(c) => {
                    for prop in &c.computed_props {
                        self.visit_isolated_block(&prop.body);
                    }
                }
                DeclKind::Trait(t) => {
                    for m in &t.methods {
                        if let Some(body) = &m.body {
                            self.visit_isolated_block(body);
                        }
                    }
                }
                DeclKind::Impl(imp) => {
                    for item in &imp.items {
                        match item {
                            ImplItem::Init(init) => self.visit_isolated_block(&init.body),
                            ImplItem::Method(m) => {
                                if let Some(body) = &m.body {
                                    self.visit_isolated_block(body);
                                }
                            }
                        }
                    }
                }
                DeclKind::ModuleLet(m) => {
                    let saved_loop = self.loop_depth;
                    let saved_conc = self.concurrent_depth;
                    self.loop_depth = 0;
                    self.concurrent_depth = 0;
                    self.visit_expr(&m.init);
                    self.loop_depth = saved_loop;
                    self.concurrent_depth = saved_conc;
                }
                DeclKind::Import(_)
                | DeclKind::Enum(_)
                | DeclKind::TypeAlias(_)
                | DeclKind::Error => {}
            }
        }
    }

    fn visit_isolated_block(&mut self, block: &Block) {
        let saved_loop = self.loop_depth;
        let saved_conc = self.concurrent_depth;
        self.loop_depth = 0;
        self.concurrent_depth = 0;
        self.visit_block(block);
        self.loop_depth = saved_loop;
        self.concurrent_depth = saved_conc;
    }

    fn visit_block(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { init: Some(e), .. }
            | StmtKind::Var { init: Some(e), .. }
            | StmtKind::ParLet { init: e, .. }
            | StmtKind::Assign { value: e, .. }
            | StmtKind::Return(Some(e))
            | StmtKind::Expr { expr: e, .. } => self.visit_expr(e),
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.visit_block(else_body);
            }
            StmtKind::While { conditions, body } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.loop_depth = self.loop_depth.saturating_add(1);
                self.visit_block(body);
                self.loop_depth = self.loop_depth.saturating_sub(1);
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                self.loop_depth = self.loop_depth.saturating_add(1);
                self.visit_block(body);
                self.loop_depth = self.loop_depth.saturating_sub(1);
            }
            StmtKind::Decl(d) => self.visit_decls(core::slice::from_ref(d.as_ref())),
            StmtKind::Let { init: None, .. }
            | StmtKind::Var { init: None, .. }
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }

    fn visit_cond(&mut self, cond: &IfCondition) {
        match cond {
            IfCondition::Expr(e) | IfCondition::Case { value: e, .. } => self.visit_expr(e),
            IfCondition::Let { value: Some(e), .. } => self.visit_expr(e),
            IfCondition::Let { value: None, .. } => {}
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Call { callee, args, .. } => {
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
                    if enters_concurrency
                        && matches!(unwrap_grouped(&arg.value).kind, ExprKind::Closure { .. })
                    {
                        self.concurrent_depth = self.concurrent_depth.saturating_add(1);
                        self.visit_expr(&arg.value);
                        self.concurrent_depth = self.concurrent_depth.saturating_sub(1);
                    } else {
                        self.visit_expr(&arg.value);
                    }
                }
            }
            ExprKind::Block(b) | ExprKind::Closure { body: b, .. } => self.visit_block(b),
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.visit_block(then_branch);
                if let Some(eb) = else_branch {
                    self.visit_expr(eb);
                }
            }
            ExprKind::Match { subject, arms } => {
                self.visit_expr(subject);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.visit_expr(g);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            ExprKind::Grouped(inner)
            | ExprKind::Unary { operand: inner, .. }
            | ExprKind::FieldAccess {
                receiver: inner, ..
            }
            | ExprKind::TupleIndex {
                receiver: inner, ..
            }
            | ExprKind::OptionalChain {
                receiver: inner, ..
            }
            | ExprKind::Propagate(inner)
            | ExprKind::ForceUnwrap(inner)
            | ExprKind::TypeApply { target: inner, .. }
            | ExprKind::Expect { expr: inner, .. } => self.visit_expr(inner),
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                receiver: lhs,
                index: rhs,
            } => {
                self.visit_expr(lhs);
                self.visit_expr(rhs);
            }
            ExprKind::Tuple(elems) => {
                for e in elems {
                    self.visit_expr(&e.value);
                }
            }
            ExprKind::ArrayLit(elems) => {
                for e in elems {
                    self.visit_expr(e);
                }
            }
            ExprKind::DictLit(entries) => {
                for (k, v) in entries {
                    self.visit_expr(k);
                    self.visit_expr(v);
                }
            }
            ExprKind::InterpolatedString(parts) => {
                for p in parts {
                    for e in p.expressions() {
                        self.visit_expr(e);
                    }
                }
            }
            ExprKind::MethodSelector {
                receiver: Some(r), ..
            } => self.visit_expr(r),
            _ => {}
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
