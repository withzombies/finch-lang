//! What a failed check shows: the parts of its condition that ran.
//!
//! A part is never evaluated again. The condition is lowered like any other
//! expression, and [`FnLowerer::keep_part`] keeps a copy of a part as it
//! passes. Only literals, and variables that nothing in the condition can
//! change, are read after the failure.

use std::collections::HashSet;

use finch_abi::builtins::BuiltinId;
use finch_diagnostics::Span;
use finch_sema::hir::{BinaryOp as AstBinOp, CheckSource, UnaryOp};
use finch_sema::{
    CaptureMode, HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, WellKnown, updates, visit,
};

use super::fn_lower::{FnLowerer, LocalBinding};
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

/// A part whose value is kept while the condition runs.
pub(super) struct Watched {
    /// Only compared with the address of the expression being lowered.
    node: *const HirExpr,
    kept: Kept,
}

#[derive(Clone, Copy)]
enum Kept {
    /// The part runs whenever the condition does.
    Always(Option<LocalId>),
    /// `nil` until the part has run.
    Perhaps(LocalId, EnumId),
}

#[derive(Clone, Copy)]
enum Source {
    /// Lower the expression once more. That runs nothing and cannot differ.
    Again,
    /// The position in the list of watched parts.
    Watched(usize),
}

struct Part<'h> {
    expr: &'h HirExpr,
    label: String,
    ty: Ty,
    source: Source,
}

struct Compared<'h> {
    /// How the right side has to relate to the left one.
    relation: &'static str,
    left: Part<'h>,
    right: Part<'h>,
}

/// One operand of the `&&` and `||` in a condition, or all of it.
struct Leaf<'h> {
    /// The value with which this operand speaks for a failure.
    failing: bool,
    /// Absent if there is only one, whose value is known then.
    value: Option<Part<'h>>,
    compared: Option<Compared<'h>>,
    parts: Vec<Part<'h>>,
}

/// Everything that a failure of one check can show.
pub(super) struct Evidence<'h> {
    leaves: Vec<Leaf<'h>>,
    first_watched: usize,
}

/// What rules out reading a variable again, for a whole condition.
struct Condition<'h> {
    source: &'h CheckSource,
    span: Span,
    /// Variables that the condition gives away.
    moved: HashSet<SemaLocalId>,
    /// It assigns a variable.
    assigns: bool,
}

impl Condition<'_> {
    /// How the program spells a part. The compiler adds arguments of its own.
    fn label(&self, span: Span) -> Option<String> {
        if span.file != self.span.file {
            return None;
        }
        let text = self.source.part(span)?;
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        Some(lines.join(" ")).filter(|label| !label.is_empty())
    }
}

pub(super) fn relation(op: AstBinOp, holds: bool) -> Option<&'static str> {
    use AstBinOp::*;
    Some(match (op, holds) {
        (Eq, true) | (Ne, false) => "",
        (Ne, true) | (Eq, false) => "!= ",
        (Lt, true) | (Ge, false) => "< ",
        (Le, true) | (Gt, false) => "<= ",
        (Gt, true) | (Le, false) => "> ",
        (Ge, true) | (Lt, false) => ">= ",
        _ => return None,
    })
}

/// The operands of `&&`, `||` and `!`, in the order in which they run.
fn split<'h>(expr: &'h HirExpr, failing: bool, leaves: &mut Vec<(&'h HirExpr, bool)>) {
    match &expr.kind {
        HirExprKind::Binary {
            op: AstBinOp::And | AstBinOp::Or,
            lhs,
            rhs,
        } => {
            split(lhs, failing, leaves);
            split(rhs, failing, leaves);
        }
        HirExprKind::Unary {
            op: UnaryOp::Not,
            operand,
        } => split(operand, !failing, leaves),
        _ => leaves.push((expr, failing)),
    }
}

fn is_literal(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::IsQuiet(_)
        | HirExprKind::Change { .. }
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Constant(_)
        | HirExprKind::EnumUnit { .. } => true,
        HirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => is_literal(operand),
        _ => false,
    }
}

/// The receiver and the arguments of a call, or the owner of a property.
fn inputs(expr: &HirExpr) -> Vec<&HirExpr> {
    match &expr.kind {
        HirExprKind::Call { receiver, args, .. } => {
            receiver.as_deref().into_iter().chain(args).collect()
        }
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::ComputedPropAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. } => vec![receiver],
        HirExprKind::Index {
            receiver, index, ..
        } => vec![receiver, index],
        _ => Vec::new(),
    }
}

/// The variable that a stored field, or a field of a field, belongs to.
fn root(expr: &HirExpr) -> Option<SemaLocalId> {
    match &expr.kind {
        HirExprKind::Local(id) => Some(*id),
        HirExprKind::FieldAccess { receiver, .. }
            if matches!(receiver.ty, Ty::Struct { .. } | Ty::Class { .. }) =>
        {
            root(receiver)
        }
        HirExprKind::TupleIndex { receiver, .. } => root(receiver),
        _ => None,
    }
}

fn moved_locals(condition: &HirExpr) -> HashSet<SemaLocalId> {
    let mut moved = HashSet::new();
    visit::visit_expr(condition, &mut |expr: &HirExpr| {
        match &expr.kind {
            HirExprKind::Move { local, aliases, .. } => {
                moved.insert(*local);
                moved.extend(aliases);
            }
            HirExprKind::Closure { captures, .. } => moved.extend(
                captures
                    .iter()
                    .filter(|capture| matches!(capture.mode, CaptureMode::ConsumingSend))
                    .map(|capture| capture.local),
            ),
            _ => {}
        }
        true
    });
    moved
}

impl FnLowerer<'_, '_> {
    /// Keep the value of a watched part on its way through [`Self::lower_expr`].
    pub(super) fn keep_part(&mut self, expr: &HirExpr, value: Operand) -> Operand {
        let watched = |part: &Watched| std::ptr::eq(part.node, expr);
        let Some(index) = self.watched.iter().position(watched) else {
            return value;
        };
        if !self.is_live() {
            return value;
        }
        let ty = self.lower_ty(&expr.ty);
        let saved = self.b.save_as("check_part", value, ty, expr.span);
        match &mut self.watched[index].kept {
            Kept::Always(kept) => {
                *kept = Some(saved);
                Operand::copy_local(saved)
            }
            Kept::Perhaps(slot, optional) => {
                let (slot, optional) = (*slot, *optional);
                let payload = vec![Operand::copy_local(saved)];
                self.b
                    .set_variant(slot, optional, OPT_SOME_TAG, payload, expr.span);
                Operand::move_local(saved)
            }
        }
    }

    /// Whether a failed check still needs `local` after the call that used it.
    pub(super) fn is_kept_part(&self, local: LocalId) -> bool {
        let is_it = |part: &Watched| matches!(part.kept, Kept::Always(Some(kept)) if kept == local);
        self.watched.iter().any(is_it)
    }

    /// Find what can be shown and watch for it. Lower the condition next and
    /// call [`Self::forget_parts`] on every path that goes on.
    pub(super) fn watch_condition<'h>(
        &mut self,
        condition: &'h HirExpr,
        source: &'h CheckSource,
        span: Span,
    ) -> Evidence<'h> {
        let context = Condition {
            source,
            span,
            moved: moved_locals(condition),
            assigns: updates::assigns_locals(condition),
        };
        let first_watched = self.watched.len();
        let mut found = Vec::new();
        split(condition, false, &mut found);
        let single = found.len() == 1;
        let last = found.len() - 1;
        let leaves = found
            .into_iter()
            .enumerate()
            .map(|(index, (expr, failing))| {
                self.watch_leaf(expr, failing, single, index == last, &context)
            })
            .collect();
        Evidence {
            leaves,
            first_watched,
        }
    }

    fn watch_leaf<'h>(
        &mut self,
        expr: &'h HirExpr,
        failing: bool,
        single: bool,
        last: bool,
        condition: &Condition<'_>,
    ) -> Leaf<'h> {
        let mut shown = Vec::new();
        let value = if single {
            None
        } else {
            shown.extend(root(expr));
            condition.label(expr.span).map(|label| Part {
                expr,
                label,
                ty: Ty::Bool,
                source: self.watch(expr, &Ty::Bool, false),
            })
        };
        let sides = match &expr.kind {
            HirExprKind::Binary { op, lhs, rhs } => {
                relation(*op, !failing).map(|relation| (relation, lhs, rhs))
            }
            _ => None,
        };
        let mut compared = None;
        let mut parts: Vec<Part<'h>> = Vec::new();
        if let Some((relation, left, right)) = sides {
            if let Some(left) = self.part(left, single, last, condition)
                && let Some(right) = self.part(right, single, last, condition)
            {
                shown.extend([root(left.expr), root(right.expr)].into_iter().flatten());
                compared = Some(Compared {
                    relation,
                    left,
                    right,
                });
            }
        } else {
            for input in inputs(expr) {
                if !is_literal(input)
                    && let Some(part) = self.part(input, single, last, condition)
                    && !parts.iter().any(|other| other.label == part.label)
                {
                    shown.extend(root(input));
                    parts.push(part);
                }
            }
        }
        for local in self.other_locals(expr, &shown) {
            parts.extend(self.part(local, false, last, condition));
        }
        Leaf {
            failing,
            value,
            compared,
            parts,
        }
    }

    /// The first reading of each variable that is not `shown` yet. A closure
    /// has variables of its own.
    fn other_locals<'h>(&self, expr: &'h HirExpr, shown: &[SemaLocalId]) -> Vec<&'h HirExpr> {
        let mut seen: HashSet<_> = shown.iter().copied().collect();
        let mut found = Vec::new();
        visit::visit_expr(expr, &mut |part: &'h HirExpr| {
            if let HirExprKind::Local(id) = part.kind
                && self.locals.contains_key(&id)
                && self
                    .hir_locals_meta
                    .get(&id)
                    .is_some_and(|local| !local.is_self && !local.is_temporary)
                && seen.insert(id)
            {
                found.push(part);
            }
            !matches!(part.kind, HirExprKind::Closure { .. })
        });
        found
    }

    /// A part with a name, if a program can print its type and keeping it
    /// changes nothing. `always` tells whether it runs with the condition.
    fn part<'h>(
        &mut self,
        expr: &'h HirExpr,
        always: bool,
        last: bool,
        condition: &Condition<'_>,
    ) -> Option<Part<'h>> {
        let label = condition.label(expr.span)?;
        let ty = self.resolve_ty(&expr.ty);
        if ty.is_noncopyable()
            || matches!(ty, Ty::Void | Ty::Never)
            || !self.ctx.concrete_bound(&ty, WellKnown::Debug.def_id())
        {
            return None;
        }
        let owner = root(expr);
        if owner.is_some_and(|id| condition.moved.contains(&id)) {
            return None;
        }
        let source = if is_literal(expr) || self.reads_the_same(expr, condition) {
            Source::Again
        } else {
            // Another task may own what was passed to a call. A value with a
            // `Drop` has to end before the operand after this one runs.
            let observed = self.lower_ty(&ty).release_is_observable(&self.ctx.module);
            if owner.is_none() && (!self.ctx.is_ty_send(&ty) || (observed && !last)) {
                return None;
            }
            self.watch(expr, &ty, always)
        };
        Some(Part {
            expr,
            label,
            ty,
            source,
        })
    }

    /// A variable that has its value from before the condition afterwards too.
    fn reads_the_same(&self, expr: &HirExpr, condition: &Condition<'_>) -> bool {
        let HirExprKind::Local(id) = expr.kind else {
            return false;
        };
        let bound = match self.locals.get(&id) {
            None | Some(LocalBinding::ParLet { .. } | LocalBinding::InitSelf { .. }) => false,
            Some(_) => true,
        };
        bound
            && self.hir_locals_meta.get(&id).is_some_and(|local| {
                !local.is_var || (!local.needs_mutable_box && !condition.assigns)
            })
    }

    fn watch(&mut self, expr: &HirExpr, ty: &Ty, always: bool) -> Source {
        let kept = if always {
            Kept::Always(None)
        } else {
            let optional = self.ctx.ensure_optional_enum(ty);
            let none = Rvalue::variant(optional, OPT_NONE_TAG, Vec::new());
            let slot = self
                .b
                .compute_as("check_slot", MirType::Enum(optional), none, expr.span);
            Kept::Perhaps(slot, optional)
        };
        self.watched.push(Watched { node: expr, kept });
        Source::Watched(self.watched.len() - 1)
    }

    /// Release what [`Self::watch_condition`] kept on this path.
    pub(super) fn forget_parts(&mut self, evidence: &Evidence<'_>, span: Span) {
        for index in (evidence.first_watched..self.watched.len()).rev() {
            match self.watched[index].kept {
                Kept::Always(Some(local)) | Kept::Perhaps(local, _) => {
                    self.b.storage_dead(local, span);
                }
                Kept::Always(None) => {}
            }
        }
    }

    /// The condition is lowered. Expressions of the next one can have the
    /// same addresses.
    pub(super) fn stop_watching(&mut self, evidence: &Evidence<'_>) {
        self.watched.truncate(evidence.first_watched);
    }

    /// Add to `text` what ran and speaks for the failure.
    pub(super) fn append_evidence(&mut self, text: LocalId, evidence: &Evidence<'_>, span: Span) {
        for leaf in &evidence.leaves {
            let Some(value) = &leaf.value else {
                self.append_leaf(text, leaf, span);
                continue;
            };
            self.with_part(value, span, |this, ran| {
                let failing = this.b.new_block();
                let other = this.b.new_block();
                let next = this.b.new_block();
                let (yes, no) = if leaf.failing {
                    (failing, other)
                } else {
                    (other, failing)
                };
                this.b.branch(ran, yes, no, span);
                this.b.switch_to_block(other);
                this.append_bool(text, &value.label, !leaf.failing, span);
                this.b.goto(next, span);
                this.b.switch_to_block(failing);
                if leaf.compared.is_none() {
                    this.append_bool(text, &value.label, leaf.failing, span);
                }
                this.append_leaf(text, leaf, span);
                this.b.goto(next, span);
                this.b.switch_to_block(next);
            });
        }
    }

    fn append_bool(&mut self, text: LocalId, label: &str, value: bool, span: Span) {
        let line = format!("\n  {label} was {value}");
        self.ctx.append_str_const(&mut self.b, text, line, span);
    }

    fn append_leaf(&mut self, text: LocalId, leaf: &Leaf<'_>, span: Span) {
        if let Some(compared) = &leaf.compared {
            self.with_part(&compared.left, span, |this, left| {
                this.with_part(&compared.right, span, |this, right| {
                    this.append_comparison(text, compared, left, right, span);
                });
            });
        }
        for part in &leaf.parts {
            self.with_part(part, span, |this, value| {
                let value = this.diagnostic_value(value, &part.ty, span);
                this.append_part(text, format!("\n  {} was ", part.label), value, span);
            });
        }
    }

    /// The runtime cuts both sides at the same place.
    fn append_comparison(
        &mut self,
        text: LocalId,
        compared: &Compared<'_>,
        left: Operand,
        right: Operand,
        span: Span,
    ) {
        let are_texts = compared.left.ty == Ty::String && compared.right.ty == Ty::String;
        let [left, right] =
            [(left, &compared.left), (right, &compared.right)].map(|(value, side)| {
                if are_texts {
                    self.b.save(value, MirType::String, span)
                } else {
                    self.emit_debug_string(value, &side.ty, span)
                }
            });
        let label = Operand::const_str(compared.left.label.clone());
        let relation = Operand::const_str(compared.relation.to_owned());
        let [label, relation] =
            [label, relation].map(|text| self.b.save(text, MirType::String, span));
        let lines = self
            .b
            .new_temp(MirType::String, Some("comparison".into()), span);
        self.b.call_next(
            MirCallee::Builtin(BuiltinId::rt_test_comparison),
            vec![
                Operand::move_local(label),
                Operand::move_local(relation),
                Operand::move_local(left),
                Operand::move_local(right),
                Operand::const_bool(are_texts),
            ],
            Some(Place::local(lines)),
            span,
        );
        self.ctx.append_str_local(&mut self.b, text, lines, span);
    }

    /// Run `show` with the value of a part, on the paths where it has one.
    fn with_part(&mut self, part: &Part<'_>, span: Span, show: impl FnOnce(&mut Self, Operand)) {
        let index = match part.source {
            Source::Again => {
                let value = self.lower_expr(part.expr);
                return show(self, value);
            }
            Source::Watched(index) => index,
        };
        match self.watched[index].kept {
            // This kind of expression has a shorter way than `lower_expr`.
            Kept::Always(None) => {}
            Kept::Always(Some(local)) => show(self, Operand::copy_local(local)),
            Kept::Perhaps(slot, _) => {
                let ty = self.lower_ty(&part.ty);
                let (ran, next) = self.b.branch_on_tag(slot, OPT_SOME_TAG, span);
                self.b.switch_to_block(ran);
                let value = self.read_payload(&Place::local(slot), OPT_SOME_TAG, ty, span);
                show(self, value);
                self.b.goto(next, span);
                self.b.switch_to_block(next);
            }
        }
    }
}
