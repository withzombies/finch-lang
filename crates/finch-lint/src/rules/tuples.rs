//! Suggest a tuple pattern when an immutable local only serves to access
//! multiple positions. Use resolved local IDs so shadowing never joins uses.

use std::collections::BTreeMap;

use finch_diagnostics::Span;
use finch_sema::hir::{HirCondition, HirLocal};
use finch_sema::visit::{self, Visitor};
use finch_sema::{HirExpr, HirExprKind, HirPatternKind, HirStmt, HirStmtKind, LocalId, Ty};

use super::LintContext;
use crate::{CheckedModules, LintCode};

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0016) {
        return;
    }
    ctx.for_each_body(modules, |func, body, ctx| {
        let mut uses = TupleUses {
            names: &func.locals,
            locals: BTreeMap::new(),
        };
        visit::visit_block(body, &mut uses);
        for binding in uses.locals.into_values() {
            binding.warn(ctx);
        }
    });
}

struct TupleUses<'a> {
    names: &'a [HirLocal],
    locals: BTreeMap<LocalId, Binding>,
}

struct Binding {
    name: Span,
    declaration: Span,
    read_count: usize,
    width: usize,
    reads: BTreeMap<u32, Span>,
    aliases: BTreeMap<u32, Alias>,
}

struct Alias {
    name: Span,
    statement: Span,
}

fn projection(expr: &HirExpr) -> Option<(LocalId, u32)> {
    if let HirExprKind::TupleIndex { receiver, index } = &expr.kind
        && let HirExprKind::Local(id) = receiver.kind
    {
        return Some((id, *index));
    }
    None
}

impl TupleUses<'_> {
    fn declare(&mut self, id: LocalId, ty: &Ty, name: Span, declaration: Span) {
        if let Ty::Tuple(fields) = ty
            && fields.len() >= 2
            && fields.iter().all(|f| f.label.is_none())
            && !name.is_dummy()
        {
            self.locals.insert(
                id,
                Binding {
                    name,
                    declaration,
                    read_count: 0,
                    width: fields.len(),
                    reads: BTreeMap::new(),
                    aliases: BTreeMap::new(),
                },
            );
        }
    }

    /// `if let pair = value` takes a tuple pattern as well.
    fn conditions(&mut self, conditions: &[HirCondition]) {
        for condition in conditions {
            if let HirCondition::Let { local, value } = condition
                && let Some(info) = self.names.get(local.index())
            {
                let declaration = info.span.merge_or_self(value.span);
                self.declare(*local, &info.ty, info.span, declaration);
            }
        }
    }
}

impl Visitor<'_> for TupleUses<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Guard { conditions, .. } | HirStmtKind::While { conditions, .. } =
            &stmt.kind
        {
            self.conditions(conditions);
        }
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
            binding.aliases.entry(index).or_insert(Alias {
                name: pattern.span,
                statement: stmt.span,
            });
        }
        self.declare(id, &pattern.ty, pattern.span, stmt.span);
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        if let HirExprKind::If { conditions, .. } = &expr.kind {
            self.conditions(conditions);
        }
        if let Some((id, index)) = projection(expr) {
            if let Some(binding) = self.locals.get_mut(&id) {
                binding.read_count += 1;
                binding.reads.entry(index).or_insert(expr.span);
            }
            // The receiver is part of this projection, not a whole-tuple use.
            return false;
        }
        if let HirExprKind::Local(id) | HirExprKind::Move { local: id, .. } = expr.kind {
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
        let edit = self.edit(ctx);
        if ctx.emit_warning_with_candidates(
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
        ) && let Some((range, text)) = edit
        {
            ctx.fix(LintCode::L0016, self.name, range, text);
        }
    }

    fn suffix<'a>(&self, ctx: &'a LintContext<'_>) -> Option<&'a str> {
        let decl = ctx.source_map.snippet(self.declaration)?;
        decl.get(
            self.name
                .end
                .to_usize()
                .checked_sub(self.declaration.start.to_usize())?..,
        )
    }

    fn help(&self, ctx: &LintContext<'_>) -> String {
        let defaults = ["first", "second", "third", "fourth"];
        if self.width > defaults.len() {
            return "use a tuple pattern in the `let` binding, with `_` for unused elements".into();
        }
        let mut names = Vec::new();
        for (i, default) in defaults.iter().take(self.width).enumerate() {
            let index = i as u32;
            names.push(match self.aliases.get(&index) {
                Some(alias) => ctx.snippet_or(alias.name, default),
                None if self.reads.contains_key(&index) => *default,
                None => "_",
            });
        }
        // Two branches can use the same alias for different elements.
        if names
            .iter()
            .enumerate()
            .any(|(i, name)| *name != "_" && names[..i].contains(name))
        {
            for (i, name) in names.iter_mut().enumerate() {
                if *name != "_" {
                    *name = defaults[i];
                }
            }
        }
        let suffix = self
            .suffix(ctx)
            .filter(|s| !s.is_empty() && s.len() <= 96 && !s.contains('\n'))
            .unwrap_or(" = …");
        format!("try `let ({}){suffix}`", names.join(", "))
    }

    /// Fix only a complete run of consecutive, unannotated aliases. Do
    /// not invent names, move uses out of a branch, or delete comments.
    fn edit(&self, ctx: &LintContext<'_>) -> Option<(Span, String)> {
        if self.read_count != self.width || self.aliases.len() != self.width {
            return None;
        }
        let map = ctx.source_map;
        let tuple = map.snippet(self.name)?;
        let mut names = Vec::new();
        for (&i, alias) in &self.aliases {
            let name = map.snippet(alias.name)?;
            let source = map.snippet(alias.statement)?;
            let expected = format!("let{name}={tuple}.{i}");
            if names.contains(&name)
                || name == tuple
                || source.split_whitespace().collect::<String>() != expected
            {
                return None;
            }
            names.push(name);
        }
        let mut statements: Vec<_> = self.aliases.values().map(|a| a.statement).collect();
        statements.sort_by_key(|s| s.start);
        let file = map.get(self.name.file)?.source();
        let mut end = self.declaration.end;
        for stmt in statements {
            if stmt.file != self.name.file
                || !file
                    .get(end.to_usize()..stmt.start.to_usize())?
                    .trim()
                    .is_empty()
            {
                return None;
            }
            end = stmt.end;
        }
        if file
            .get(end.to_usize()..)?
            .lines()
            .next()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return None;
        }
        Some((
            Span { end, ..self.name },
            format!("({}){}", names.join(", "), self.suffix(ctx)?),
        ))
    }
}
