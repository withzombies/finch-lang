//! Suggest a tuple pattern when an immutable local only serves to access
//! multiple positions. Use resolved local IDs so shadowing never joins uses.

use std::collections::BTreeMap;

use finch_diagnostics::Span;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    HirExpr, HirExprKind, HirPatternKind, HirStmt, HirStmtKind, LocalId, Ty, TypedPackage,
};

use super::LintContext;
use crate::LintCode;

pub fn check_package(package: &TypedPackage, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0016) {
        return;
    }
    ctx.for_each_body(package, |_, body, ctx| {
        let mut uses = TupleUses::default();
        visit::visit_block(body, &mut uses);
        for binding in uses.locals.into_values() {
            binding.warn(ctx);
        }
    });
}

#[derive(Default)]
struct TupleUses {
    locals: BTreeMap<LocalId, Binding>,
}

struct Binding {
    name: Span,
    initializer: Span,
    width: usize,
    reads: BTreeMap<u32, Span>,
    aliases: BTreeMap<u32, Span>,
}

fn projection(expr: &HirExpr) -> Option<(LocalId, u32)> {
    if let HirExprKind::TupleIndex { receiver, index } = &expr.kind
        && let HirExprKind::Local(id) = receiver.kind
    {
        return Some((id, *index));
    }
    None
}

impl Visitor for TupleUses {
    fn statement(&mut self, stmt: &HirStmt) {
        let HirStmtKind::Let {
            pattern,
            init: Some(init),
        } = &stmt.kind
        else {
            return;
        };
        let HirPatternKind::Binding(id) = pattern.kind else {
            return;
        };
        if let Some((source, index)) = projection(init)
            && let Some(binding) = self.locals.get_mut(&source)
        {
            binding.aliases.entry(index).or_insert(pattern.span);
        }
        if let Ty::Tuple(fields) = &pattern.ty
            && fields.len() >= 2
            && fields.iter().all(|f| f.label.is_none())
            && !pattern.span.is_dummy()
        {
            self.locals.insert(
                id,
                Binding {
                    name: pattern.span,
                    initializer: init.span,
                    width: fields.len(),
                    reads: BTreeMap::new(),
                    aliases: BTreeMap::new(),
                },
            );
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        if let Some((id, index)) = projection(expr) {
            if let Some(binding) = self.locals.get_mut(&id) {
                binding.reads.entry(index).or_insert(expr.span);
            }
            // The receiver is part of this projection, not a whole-tuple use.
            return false;
        }
        if let HirExprKind::Local(id) = expr.kind {
            // A consumer still needs the tuple intact. Splitting its binding
            // would require reconstructing it or changing its lifetime.
            self.locals.remove(&id);
        }
        true
    }
}

impl Binding {
    fn warn(self, ctx: &mut LintContext<'_>) {
        if self.reads.len() < 2 {
            return;
        }
        let name = ctx.snippet_or(self.name, "tuple");
        let mut spans = vec![self.name];
        spans.extend(self.reads.values().copied());
        let help = self.help(ctx);
        ctx.emit_warning_with_candidates(
            LintCode::L0016,
            self.name,
            &spans,
            format!("destructure `{name}` to name the tuple elements"),
            "this tuple is only read by position",
            help,
            self.reads
                .values()
                .next()
                .map(|&span| (span, "positional access".into())),
        );
    }

    fn help(&self, ctx: &LintContext<'_>) -> String {
        let defaults = ["first", "second", "third", "fourth"];
        if self.width > defaults.len() {
            return "use a tuple pattern in the `let` binding, with `_` for unused elements".into();
        }
        // Present the declared names in tuple order, even for reversed reads.
        let names: Vec<_> = defaults[..self.width]
            .iter()
            .enumerate()
            .map(|(i, default)| {
                let index = i as u32;
                match self.aliases.get(&index) {
                    Some(&span) => ctx.snippet_or(span, default),
                    None if self.reads.contains_key(&index) => *default,
                    None => "_",
                }
            })
            .collect();
        let init = ctx.snippet_or(self.initializer, "…");
        let rhs = if init.len() <= 90 && !init.contains('\n') {
            init
        } else {
            "…"
        };
        format!("try `let ({}) = {rhs}`", names.join(", "))
    }
}
