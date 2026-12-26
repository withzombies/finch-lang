//! `L0002` (`c-style-index-loop`): detects `var i = 0` (or `1`) followed by
//! `while i < <seq>.count { ...; i += 1 }` (or `i = i + 1`) where `i` is not
//! otherwise reassigned in the loop body.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{
    self, AssignTarget, BinaryOp, Block, Expr, ExprKind, IfCondition, Pattern, PatternKind, Stmt,
    StmtKind,
};

use crate::LintCode;
use crate::rules::{LintContext, unwrap_grouped};

pub(crate) struct AssignCacheHandle<'a>(AssignCache<'a>);

impl<'a> AssignCacheHandle<'a> {
    pub(crate) fn build(file: &'a ast::SourceFile) -> Self {
        Self(AssignCache::build(file))
    }

    pub(crate) fn check_block(&self, block: &Block, ctx: &mut LintContext<'_>) {
        check_block(block, &self.0, ctx);
    }
}

fn check_block(block: &Block, cache: &AssignCache<'_>, ctx: &mut LintContext<'_>) {
    let stmts = &block.stmts;
    for (idx, stmt) in stmts.iter().enumerate() {
        let Some((var_name, start_val)) = extract_index_var_init(stmt) else {
            continue;
        };

        // Look ahead past adjacent `let`/`var` bindings that don't reassign or shadow `var_name`.
        for candidate in stmts.get(idx + 1..).unwrap_or(&[]) {
            match &candidate.kind {
                StmtKind::While { conditions, body } => {
                    if let Some(seq_span) = match_while_lt_count(conditions, var_name)
                        && has_only_trailing_unit_increment(body, var_name, cache)
                    {
                        let seq_text = ctx.snippet_or(seq_span, "items");
                        let help = if start_val == 0 {
                            format!(
                                "replace with `for item in {seq_text} {{ ... }}` (or `{seq_text}.slice(...)` for a subrange)"
                            )
                        } else {
                            format!(
                                "replace with `for item in {seq_text}.slice(from: {start_val}, to: {seq_text}.count) {{ ... }}` (or `for item in {seq_text}`)"
                            )
                        };
                        ctx.emit_warning_with_candidates(
                            LintCode::L0002,
                            candidate.span,
                            &[stmt.span, candidate.span],
                            format!(
                                "C-style index loop over `{seq_text}` using mutable index `{var_name}`"
                            ),
                            "manual index increment loop",
                            help,
                            Some((stmt.span, "index variable initialized here".to_string())),
                        );
                    }
                    break;
                }
                StmtKind::Let { pattern, init, .. } | StmtKind::Var { pattern, init, .. } => {
                    if pattern_binds(pattern, var_name) {
                        break;
                    }
                    if let Some(expr) = init
                        && cache.expr_assigns(expr, var_name) > 0
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
    }
}

/// Extracts `(name, 0 | 1)` from `var name = 0` or `var name = 1`.
fn extract_index_var_init(stmt: &Stmt) -> Option<(&str, u128)> {
    let StmtKind::Var {
        pattern,
        init: Some(init),
        ..
    } = &stmt.kind
    else {
        return None;
    };
    let PatternKind::Binding { name, .. } = &pattern.kind else {
        return None;
    };
    let ExprKind::IntLit { value, .. } = &unwrap_grouped(init).kind else {
        return None;
    };
    if *value == 0 || *value == 1 {
        Some((name.name.as_str(), *value))
    } else {
        None
    }
}

/// Matches `while <var_name> < <seq>.count` or `while <var_name> < <seq>.count()`.
fn match_while_lt_count(conditions: &[IfCondition], var_name: &str) -> Option<Span> {
    if conditions.len() != 1 {
        return None;
    }
    let IfCondition::Expr(cond) = conditions.first()? else {
        return None;
    };
    let ExprKind::Binary {
        op: BinaryOp::Lt,
        lhs,
        rhs,
    } = &unwrap_grouped(cond).kind
    else {
        return None;
    };
    let ExprKind::Ident(lhs_id) = &unwrap_grouped(lhs).kind else {
        return None;
    };
    if lhs_id.name != var_name {
        return None;
    }
    match &unwrap_grouped(rhs).kind {
        ExprKind::FieldAccess { receiver, field } if field.name == "count" => Some(receiver.span),
        ExprKind::Call { callee, args, .. } if args.is_empty() => {
            if let ExprKind::FieldAccess { receiver, field } = &unwrap_grouped(callee).kind
                && field.name == "count"
            {
                Some(receiver.span)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns `true` iff the final statement of `body` is `var_name += 1` or
/// `var_name = var_name + 1`, and `var_name` is assigned nowhere else in `body`.
fn has_only_trailing_unit_increment(body: &Block, var_name: &str, cache: &AssignCache<'_>) -> bool {
    let Some(last) = body.stmts.last() else {
        return false;
    };
    if !is_unit_increment(last, var_name) {
        return false;
    }
    cache.block_assigns(body, var_name) == 1
}

fn is_unit_increment(stmt: &Stmt, var_name: &str) -> bool {
    let StmtKind::Assign { target, op, value } = &stmt.kind else {
        return false;
    };
    let AssignTarget::Place(place) = target else {
        return false;
    };
    let ExprKind::Ident(target_id) = &unwrap_grouped(place).kind else {
        return false;
    };
    if target_id.name != var_name {
        return false;
    }
    match op.binary() {
        Some(BinaryOp::Add | BinaryOp::WrapAdd) => is_int_one(value),
        None => {
            if let ExprKind::Binary {
                op: BinaryOp::Add | BinaryOp::WrapAdd,
                lhs,
                rhs,
            } = &unwrap_grouped(value).kind
            {
                (is_ident(lhs, var_name) && is_int_one(rhs))
                    || (is_int_one(lhs) && is_ident(rhs, var_name))
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_ident(expr: &Expr, name: &str) -> bool {
    matches!(&unwrap_grouped(expr).kind, ExprKind::Ident(id) if id.name == name)
}

fn is_int_one(expr: &Expr) -> bool {
    matches!(
        &unwrap_grouped(expr).kind,
        ExprKind::IntLit { value: 1, .. }
    )
}

fn pattern_binds(pat: &Pattern, name: &str) -> bool {
    match &pat.kind {
        PatternKind::Binding { name: id, .. } => id.name == name,
        PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
            elems.iter().any(|p| pattern_binds(p, name))
        }
        PatternKind::EnumCase { args, .. } => args.iter().any(|p| pattern_binds(p, name)),
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Error => false,
    }
}

fn collect_pattern_bindings<'a>(pat: &'a Pattern, out: &mut HashSet<&'a str>) {
    match &pat.kind {
        PatternKind::Binding { name: id, .. } => {
            out.insert(id.name.as_str());
        }
        PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
            for p in elems {
                collect_pattern_bindings(p, out);
            }
        }
        PatternKind::EnumCase { args, .. } => {
            for p in args {
                collect_pattern_bindings(p, out);
            }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Error => {}
    }
}

type Counts<'a> = HashMap<&'a str, usize>;

fn merge_unshadowed<'a>(
    dst: &mut Counts<'a>,
    shadowed: &HashSet<&'a str>,
    extra: Option<&HashSet<&'a str>>,
    src: &Counts<'a>,
) {
    for (&name, &c) in src {
        if c > 0 && !shadowed.contains(name) && !extra.is_some_and(|ex| ex.contains(name)) {
            let slot = dst.entry(name).or_insert(0);
            *slot = slot.saturating_add(c);
        }
    }
}

/// Precomputed unshadowed variable assignment counts for every [`Block`] and
/// `let`/`var` initializer [`Expr`] in a file, built in a single `O(N)` bottom-up pass.
#[derive(Default)]
struct AssignCache<'a> {
    blocks: HashMap<usize, Counts<'a>>,
    init_exprs: HashMap<usize, Counts<'a>>,
}

impl<'a> AssignCache<'a> {
    fn build(file: &'a ast::SourceFile) -> Self {
        let mut cache = Self::default();
        for decl in &file.decls {
            cache.populate_decl(decl);
        }
        cache
    }

    fn block_key(block: &Block) -> usize {
        std::ptr::from_ref(block).addr()
    }

    fn expr_key(expr: &Expr) -> usize {
        std::ptr::from_ref(expr).addr()
    }

    fn block_assigns(&self, block: &Block, name: &str) -> usize {
        self.blocks
            .get(&Self::block_key(block))
            .and_then(|m| m.get(name))
            .copied()
            .unwrap_or(0)
    }

    fn expr_assigns(&self, expr: &Expr, name: &str) -> usize {
        self.init_exprs
            .get(&Self::expr_key(expr))
            .and_then(|m| m.get(name))
            .copied()
            .unwrap_or(0)
    }

    fn populate_decl(&mut self, decl: &'a ast::Decl) {
        struct DeclBodies<'b, 'a>(&'b mut AssignCache<'a>);
        impl<'a> Visitor<'a> for DeclBodies<'_, 'a> {
            fn visit_decl(&mut self, d: &'a ast::Decl) {
                visit::walk_bodies(self, d);
            }
            fn visit_block(&mut self, block: &'a Block) {
                let _ = self.0.eval_block(block);
            }
            fn visit_expr(&mut self, expr: &'a Expr) {
                let _ = self.0.eval_expr(expr);
            }
        }
        visit::walk_bodies(&mut DeclBodies(self), decl);
    }

    fn eval_block(&mut self, block: &'a Block) -> Counts<'a> {
        let key = Self::block_key(block);
        if let Some(existing) = self.blocks.get(&key) {
            return existing.clone();
        }
        let mut counts = Counts::new();
        let mut shadowed = HashSet::new();
        for stmt in &block.stmts {
            match &stmt.kind {
                StmtKind::Let { pattern, init, .. } | StmtKind::Var { pattern, init, .. } => {
                    if let Some(e) = init {
                        let em = self.eval_expr(e);
                        merge_unshadowed(&mut counts, &shadowed, None, &em);
                        self.init_exprs.insert(Self::expr_key(e), em);
                    }
                    collect_pattern_bindings(pattern, &mut shadowed);
                }
                StmtKind::ParLet { name: id, init, .. } => {
                    let em = self.eval_expr(init);
                    merge_unshadowed(&mut counts, &shadowed, None, &em);
                    shadowed.insert(id.name.as_str());
                }
                StmtKind::Assign { target, value, .. } => {
                    let mut written = HashSet::new();
                    collect_assign_targets(target, &mut written);
                    for name in written {
                        if !shadowed.contains(name) {
                            let slot = counts.entry(name).or_insert(0);
                            *slot = slot.saturating_add(1);
                        }
                    }
                    let em = self.eval_expr(value);
                    merge_unshadowed(&mut counts, &shadowed, None, &em);
                }
                StmtKind::Return(Some(e)) | StmtKind::Expr { expr: e, .. } => {
                    let em = self.eval_expr(e);
                    merge_unshadowed(&mut counts, &shadowed, None, &em);
                }
                StmtKind::Guard {
                    conditions,
                    else_body,
                } => {
                    let mut cond_shadowed = HashSet::new();
                    for c in conditions {
                        let cm = self.eval_cond(c, &mut cond_shadowed);
                        merge_unshadowed(&mut counts, &shadowed, None, &cm);
                    }
                    let em = self.eval_block(else_body);
                    merge_unshadowed(&mut counts, &shadowed, None, &em);
                    shadowed.extend(cond_shadowed);
                }
                StmtKind::While { conditions, body } => {
                    let mut cond_shadowed = HashSet::new();
                    for c in conditions {
                        let cm = self.eval_cond(c, &mut cond_shadowed);
                        merge_unshadowed(&mut counts, &shadowed, None, &cm);
                    }
                    let bm = self.eval_block(body);
                    merge_unshadowed(&mut counts, &shadowed, Some(&cond_shadowed), &bm);
                }
                StmtKind::For {
                    pattern,
                    iterable,
                    body,
                } => {
                    let im = self.eval_expr(iterable);
                    merge_unshadowed(&mut counts, &shadowed, None, &im);
                    let mut pat_shadowed = HashSet::new();
                    collect_pattern_bindings(pattern, &mut pat_shadowed);
                    let bm = self.eval_block(body);
                    merge_unshadowed(&mut counts, &shadowed, Some(&pat_shadowed), &bm);
                }
                StmtKind::Decl(d) => self.populate_decl(d),
                StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue | StmtKind::Error => {
                }
            }
        }
        self.blocks.insert(key, counts.clone());
        counts
    }

    fn eval_cond(&mut self, cond: &'a IfCondition, shadowed: &mut HashSet<&'a str>) -> Counts<'a> {
        match cond {
            IfCondition::Expr(e) => self.eval_expr(e),
            IfCondition::Let { pattern, value, .. } => {
                let c = value
                    .as_ref()
                    .map_or_else(Counts::new, |e| self.eval_expr(e));
                collect_pattern_bindings(pattern, shadowed);
                c
            }
            IfCondition::Case { pattern, value, .. } => {
                let c = self.eval_expr(value);
                collect_pattern_bindings(pattern, shadowed);
                c
            }
        }
    }

    fn eval_expr(&mut self, expr: &'a Expr) -> Counts<'a> {
        let mut collector = ExprCollector {
            cache: self,
            counts: Counts::new(),
        };
        collector.visit_expr(expr);
        collector.counts
    }
}

struct ExprCollector<'b, 'a> {
    cache: &'b mut AssignCache<'a>,
    counts: Counts<'a>,
}

impl<'a> Visitor<'a> for ExprCollector<'_, 'a> {
    fn visit_decl(&mut self, decl: &'a ast::Decl) {
        self.cache.populate_decl(decl);
    }

    fn visit_block(&mut self, block: &'a Block) {
        let bm = self.cache.eval_block(block);
        merge_unshadowed(&mut self.counts, &HashSet::new(), None, &bm);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let empty = HashSet::new();
        match &expr.kind {
            ExprKind::Closure { params, .. } => {
                let mut inner = ExprCollector {
                    cache: self.cache,
                    counts: Counts::new(),
                };
                visit::walk_expr(&mut inner, expr);
                for p in params {
                    inner.counts.remove(p.name.name.as_str());
                }
                merge_unshadowed(&mut self.counts, &empty, None, &inner.counts);
            }
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let mut cond_shadowed = HashSet::new();
                for c in conditions {
                    let cm = self.cache.eval_cond(c, &mut cond_shadowed);
                    merge_unshadowed(&mut self.counts, &empty, None, &cm);
                }
                let tm = self.cache.eval_block(then_branch);
                merge_unshadowed(&mut self.counts, &cond_shadowed, None, &tm);
                if let Some(otherwise) = else_branch {
                    self.visit_expr(otherwise);
                }
            }
            ExprKind::Match { subject, arms } => {
                self.visit_expr(subject);
                for arm in arms {
                    let mut pat_shadowed = HashSet::new();
                    collect_pattern_bindings(&arm.pattern, &mut pat_shadowed);
                    let mut arm_counts = Counts::new();
                    if let Some(guard) = &arm.guard {
                        let gm = self.cache.eval_expr(guard);
                        merge_unshadowed(&mut arm_counts, &pat_shadowed, None, &gm);
                    }
                    let bm = self.cache.eval_expr(&arm.body);
                    merge_unshadowed(&mut arm_counts, &pat_shadowed, None, &bm);
                    merge_unshadowed(&mut self.counts, &empty, None, &arm_counts);
                }
            }
            _ => visit::walk_expr(self, expr),
        }
    }
}

fn collect_assign_targets<'a>(target: &'a AssignTarget, out: &mut HashSet<&'a str>) {
    match target {
        AssignTarget::Place(expr) => {
            if let Some(root) = place_root_name(expr) {
                out.insert(root);
            }
        }
        AssignTarget::Tuple { elems, .. } => {
            for e in elems {
                collect_assign_targets(e, out);
            }
        }
        AssignTarget::Wildcard(_) => {}
    }
}

fn place_root_name(expr: &Expr) -> Option<&str> {
    match &unwrap_grouped(expr).kind {
        ExprKind::Ident(id) => Some(id.name.as_str()),
        ExprKind::FieldAccess { receiver, .. }
        | ExprKind::TupleIndex { receiver, .. }
        | ExprKind::Index { receiver, .. } => place_root_name(receiver),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::LintConfig;
    use crate::suppression::SuppressionMap;
    use finch_diagnostics::{DiagnosticBag, SourceMap};

    #[test]
    fn deep_nested_while_loops_cache_each_block_once() {
        let depth = 24usize;
        let mut src = String::from("func deep(_ xs: [Int]) {\n");
        for d in 0..depth {
            src.push_str(&format!("var i{d} = 0\nwhile i{d} < xs.count {{\n"));
            if d % 2 == 1 {
                src.push_str(&format!("if i{d} < 0 {{ i{d} += 2 }}\n"));
            }
        }
        for d in (0..depth).rev() {
            src.push_str(&format!("i{d} += 1\n}}\n"));
        }
        src.push_str("}\n");

        let mut sm = SourceMap::new();
        let fid = sm.add_file("deep.finch", &src);
        let mut parse_bag = DiagnosticBag::new();
        let ast = finch_syntax::parse_source(fid, &src, &mut parse_bag);
        assert!(!parse_bag.has_errors());

        let asts = BTreeMap::from([(fid, &ast)]);
        let suppressions = SuppressionMap::build(&sm, &asts);
        let config = LintConfig::new();
        let mut ctx = LintContext {
            config: &config,
            source_map: &sm,
            suppressions: &suppressions,
            only_files: None,
            diagnostics: DiagnosticBag::new(),
            fixes: Vec::new(),
        };
        crate::rules::check_ast_blocks_fused(&ast, &mut ctx);
        assert_eq!(ctx.diagnostics.warning_count(), depth / 2);
    }
}
