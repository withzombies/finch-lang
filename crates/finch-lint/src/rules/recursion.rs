//! `L0028` (`endless-recursion`): a function that can never return because
//! every path through it calls or starts itself again.
//!
//! Begin with every function. Remove one if some path can leave it without
//! calling another that remains. Whatever survives always calls a survivor,
//! so its calls can only end by using up memory. This covers any number of
//! functions, `par let` and `scope.spawn`. When a call or a path is unclear,
//! the rule assumes the function can return.

use std::collections::{BTreeMap, BTreeSet};

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirCondition, HirStmt, HirStmtKind};
use finch_sema::{CallTarget, DefId, HirBlock, HirExpr, HirExprKind, HirFunction, Ty, WellKnown};
use finch_syntax::ast::BinaryOp;

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if !ctx.config.is_enabled(LintCode::L0028) {
        return;
    }
    let bodies: BTreeMap<DefId, (&HirFunction, &HirBlock)> = modules
        .values()
        .flat_map(|module| module.callables())
        .filter_map(|func| Some((func.def_id, (func, func.body.as_ref()?))))
        .collect();
    let mut endless: BTreeSet<DefId> = bodies.keys().copied().collect();
    // Most functions drop out in the first pass. Later ones only look at
    // the few that call something still in the set.
    loop {
        let returns: Vec<DefId> = endless
            .iter()
            .copied()
            .filter(|id| {
                bodies.get(id).is_none_or(|(_, body)| {
                    let mut paths = Paths::new(&endless);
                    let end = paths.block(body);
                    end.finishes || end.leaves
                })
            })
            .collect();
        if returns.is_empty() {
            break;
        }
        for id in returns {
            endless.remove(&id);
        }
    }

    // A caller of an endless function is endless too. Report only the loop,
    // once, at its first function in definition order.
    let next: BTreeMap<DefId, (DefId, Span)> = endless
        .iter()
        .filter_map(|id| {
            let mut paths = Paths::new(&endless);
            paths.block(bodies.get(id)?.1);
            Some((*id, paths.first?))
        })
        .collect();
    let mut seen = BTreeSet::new();
    for start in &endless {
        let mut chain = Vec::new();
        let mut at = *start;
        while seen.insert(at) {
            chain.push(at);
            let Some((callee, _)) = next.get(&at) else {
                break;
            };
            at = *callee;
        }
        if let Some(first) = chain.iter().position(|id| *id == at) {
            report(&chain[first..], &bodies, &next, ctx);
        }
    }
}

fn report(
    cycle: &[DefId],
    bodies: &BTreeMap<DefId, (&HirFunction, &HirBlock)>,
    next: &BTreeMap<DefId, (DefId, Span)>,
    ctx: &mut LintContext<'_>,
) {
    let names: Vec<_> = cycle
        .iter()
        .filter_map(|id| Some(format!("`{}`", bodies.get(id)?.0.name)))
        .collect();
    let (Some(name), Some((_, call))) = (names.first(), cycle.first().and_then(|id| next.get(id)))
    else {
        return;
    };
    let message = match &names[1..] {
        [] => format!("{name} always calls itself, so it can never return"),
        others => format!(
            "{name} always calls itself through {}, so it can never return",
            others.join(", ")
        ),
    };
    ctx.emit_warning(
        LintCode::L0028,
        *call,
        message,
        "every path makes this call",
        "return before this call when there is nothing left to do, or use `while true` for a loop that should run forever",
    );
}

/// How control can get past some code without calling an endless function.
#[derive(Clone, Copy)]
struct End {
    /// Go on to the next expression.
    finishes: bool,
    /// Return, break, propagate an error or stop the program.
    leaves: bool,
}

impl End {
    const NEXT: Self = Self {
        finishes: true,
        leaves: false,
    };
    const CALLS: Self = Self {
        finishes: false,
        leaves: false,
    };
    const LEAVES: Self = Self {
        finishes: false,
        leaves: true,
    };

    fn then(self, next: impl FnOnce() -> Self) -> Self {
        if !self.finishes {
            return self;
        }
        let next = next();
        Self {
            finishes: next.finishes,
            leaves: self.leaves || next.leaves,
        }
    }

    fn or(self, other: Self) -> Self {
        Self {
            finishes: self.finishes || other.finishes,
            leaves: self.leaves || other.leaves,
        }
    }

    /// This code may be skipped.
    fn maybe(self) -> Self {
        self.or(Self::NEXT)
    }
}

struct Paths<'a> {
    endless: &'a BTreeSet<DefId>,
    /// The first call in source order that no path can avoid from its branch.
    first: Option<(DefId, Span)>,
}

impl<'a> Paths<'a> {
    fn new(endless: &'a BTreeSet<DefId>) -> Self {
        Self {
            endless,
            first: None,
        }
    }

    fn call(&mut self, callee: DefId, span: Span) -> End {
        if !self.endless.contains(&callee) {
            return End::NEXT;
        }
        self.first.get_or_insert((callee, span));
        End::CALLS
    }

    fn block(&mut self, block: &HirBlock) -> End {
        let mut end = End::NEXT;
        for stmt in &block.stmts {
            end = end.then(|| self.stmt(stmt));
        }
        end.then(|| self.maybe_expr(block.tail_expr.as_deref()))
    }

    fn maybe_expr(&mut self, expr: Option<&HirExpr>) -> End {
        expr.map_or(End::NEXT, |expr| self.expr(expr))
    }

    fn all<'e>(&mut self, exprs: impl IntoIterator<Item = &'e HirExpr>) -> End {
        let mut end = End::NEXT;
        for expr in exprs {
            end = end.then(|| self.expr(expr));
        }
        end
    }

    fn stmt(&mut self, stmt: &HirStmt) -> End {
        match &stmt.kind {
            HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
                self.maybe_expr(init.as_ref())
            }
            HirStmtKind::ParLet { init, .. } => self.expr(init),
            HirStmtKind::Assign { target, value, .. } => {
                self.target(target).then(|| self.expr(value))
            }
            HirStmtKind::Return(value) => self.maybe_expr(value.as_ref()).then(|| End::LEAVES),
            HirStmtKind::Break | HirStmtKind::Continue => End::LEAVES,
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => self.branch(conditions, |_| End::NEXT, |paths| paths.block(else_body)),
            HirStmtKind::While { conditions, body } => {
                self.branch(conditions, |paths| paths.block(body).maybe(), |_| End::NEXT)
            }
            HirStmtKind::For { iterable, body, .. } => {
                self.expr(iterable).then(|| self.block(body).maybe())
            }
            HirStmtKind::Expr(expr) => self.expr(expr),
        }
    }

    fn target(&mut self, target: &HirAssignTarget) -> End {
        match target {
            HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => End::NEXT,
            HirAssignTarget::Field { receiver, .. } => self.expr(receiver),
            HirAssignTarget::Index {
                receiver, index, ..
            } => self.all([&**receiver, &**index]),
            HirAssignTarget::Tuple(parts) => {
                let mut end = End::NEXT;
                for part in parts {
                    end = end.then(|| self.target(part));
                }
                end
            }
        }
    }

    /// The first condition always runs. A failed one skips the rest.
    fn branch(
        &mut self,
        conditions: &[HirCondition],
        yes: impl FnOnce(&mut Self) -> End,
        no: impl FnOnce(&mut Self) -> End,
    ) -> End {
        let mut values = conditions.iter().map(|condition| match condition {
            HirCondition::Expr(value)
            | HirCondition::Let { value, .. }
            | HirCondition::Case { value, .. } => value,
        });
        let first = self.maybe_expr(values.next());
        first.then(|| {
            let passed = self.all(values).then(|| yes(self));
            passed.or(no(self))
        })
    }

    fn expr(&mut self, expr: &HirExpr) -> End {
        match &expr.kind {
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => {
                let inputs = callee.iter().chain(receiver).map(|e| &**e).chain(args);
                self.all(inputs).then(|| {
                    let callee = match target {
                        CallTarget::Direct { def_id, .. } => *def_id,
                        CallTarget::TraitConformance { method_def, .. } => *method_def,
                        _ => return End::NEXT,
                    };
                    let end = self
                        .call(callee, expr.span)
                        .then(|| self.runs_argument(callee, args));
                    // It may stop the program, which ends the recursion.
                    end.then(|| match expr.ty {
                        Ty::Never => End::LEAVES,
                        _ => End::NEXT,
                    })
                })
            }
            HirExprKind::ComputedPropAccess { receiver, prop_def } => {
                self.expr(receiver).then(|| self.call(*prop_def, expr.span))
            }
            HirExprKind::Propagate(value) => self.expr(value).then(|| End::LEAVES.maybe()),
            HirExprKind::Block(block) => self.block(block),
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => self.branch(
                conditions,
                |paths| paths.block(then_branch),
                |paths| paths.maybe_expr(else_branch.as_deref()),
            ),
            HirExprKind::Match { subject, arms } => self.expr(subject).then(|| {
                arms.iter()
                    .map(|arm| {
                        self.maybe_expr(arm.guard.as_ref())
                            .then(|| self.expr(&arm.body))
                    })
                    .reduce(End::or)
                    .unwrap_or(End::NEXT)
            }),
            HirExprKind::Binary {
                op: BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce,
                lhs,
                rhs,
            } => self.expr(lhs).then(|| self.expr(rhs).maybe()),
            HirExprKind::Binary { lhs, rhs, .. } => self.all([&**lhs, &**rhs]),
            HirExprKind::Unary { operand, .. }
            | HirExprKind::ForceUnwrap(operand)
            | HirExprKind::ConvertFunction(operand)
            | HirExprKind::BoxExistential { inner: operand, .. }
            | HirExprKind::FieldAccess {
                receiver: operand, ..
            }
            | HirExprKind::TupleIndex {
                receiver: operand, ..
            }
            | HirExprKind::Expect { expr: operand, .. } => self.expr(operand),
            HirExprKind::Index {
                receiver, index, ..
            } => self.all([&**receiver, &**index]),
            HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => self.all(items),
            HirExprKind::DictLit(entries) => self.all(entries.iter().flat_map(|(k, v)| [k, v])),
            HirExprKind::InterpolatedString(parts) => self.all(
                parts
                    .iter()
                    .flat_map(|part| part.expressions().map(|e| &**e)),
            ),
            HirExprKind::FuncRef { receiver, .. } => self.maybe_expr(receiver.as_deref()),
            // Making a closure does not run it.
            HirExprKind::Closure { .. }
            | HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::Constant(_)
            | HirExprKind::Local(_)
            | HirExprKind::Move { .. }
            | HirExprKind::ModuleLet(_)
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => End::NEXT,
        }
    }

    /// These library calls run the function they receive exactly once.
    /// Leaving that function does not leave the one being checked.
    fn runs_argument(&mut self, callee: DefId, args: &[HirExpr]) -> End {
        let once = [
            WellKnown::WithScope,
            WellKnown::Scoped,
            WellKnown::ScopeSpawnMethod,
        ];
        if !once.iter().any(|known| known.def_id() == callee) {
            return End::NEXT;
        }
        let end = match args.first().map(|arg| (&arg.kind, arg.span)) {
            Some((HirExprKind::Closure { body, .. }, _)) => self.block(body),
            Some((HirExprKind::FuncRef { def_id, .. }, span)) => self.call(*def_id, span),
            _ => End::NEXT,
        };
        End {
            finishes: end.finishes || end.leaves,
            leaves: false,
        }
    }
}
