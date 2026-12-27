//! `L0034` (`field-copied-by-call`): a method gets the value of a field and
//! has to copy its collection, because the field keeps the old value.
//!
//! In `self.page = self.page.adding(x)` the field gives its value to `adding`,
//! unless something could find it empty: a wait, a closure that comes from
//! elsewhere, a method of a trait object, native code, or a look at the field
//! itself. The warning names the first of these. A field usually lives longer
//! than a loop, so it does not matter whether the change is in one.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirCondition, HirStmt, HirStmtKind};
use finch_sema::updates::{input_names, rebuild, update};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, ExitEffectSummary, HirBlock, HirExpr, HirExprKind, HirFunction, LocalId, Ty,
    WellKnown,
};
use finch_syntax::ast::BinaryOp;

use super::collection_copies::Program;
use super::quiet::{Closures, Field, Found, Reason, Search, behind_binary, behind_operator};
use crate::LintCode;
use crate::rules::LintContext;

pub(crate) fn check_body(
    program: &Program<'_>,
    effects: &HashMap<DefId, ExitEffectSummary>,
    body: &HirBlock,
    ctx: &mut LintContext<'_>,
) {
    let mut walk = Changes {
        program,
        effects,
        body,
        found: BTreeMap::new(),
        is_shown: &|span: Span| ctx.should_lint_file(span.file),
    };
    visit::visit_block(body, &mut walk);
    for (at, (place, call, found)) in walk.found {
        let place = place.map_or_else(|| "the lock".to_owned(), |name| format!("`{name}`"));
        let call = call.map_or_else(|| "the call".to_owned(), |name| format!("`{name}`"));
        let help = match found.reason {
            Reason::Leaves => {
                "do what can fail before the change, and let the method return the plain value"
                    .to_owned()
            }
            Reason::Reads => {
                format!("read `{}` before the change and pass on what you need", found.name)
            }
            Reason::Closure => {
                "write the closure at this call, or call it before the change and pass on its result"
                    .to_owned()
            }
            _ => format!("do this before or after the change, outside of {call}"),
        };
        ctx.emit_warning_with_candidates(
            LintCode::L0034,
            at,
            &[at],
            format!("this copies the whole collection, because {place} keeps the old value while {call} runs"),
            "the time grows with the size of the collection",
            help,
            Some((found.at, found.label())),
        );
    }
}

/// What an assignment changes.
#[derive(Clone, Copy)]
enum Root<'e> {
    Field {
        field: Field,
        name: &'e str,
    },
    /// The parameter of a function under a lock.
    Local(LocalId),
}

impl<'e> Root<'e> {
    /// The field of the object closest to the value.
    fn of(target: &'e HirAssignTarget) -> Option<Self> {
        match target {
            HirAssignTarget::Field {
                receiver,
                field_index,
                field_name,
                is_class_field: true,
                is_weak: false,
                ..
            } => Self::field(receiver, *field_index, field_name),
            HirAssignTarget::Field {
                receiver,
                is_weak: false,
                ..
            }
            | HirAssignTarget::Index { receiver, .. } => Self::around(receiver),
            _ => None,
        }
    }

    fn around(mut place: &'e HirExpr) -> Option<Self> {
        loop {
            place = match &place.kind {
                HirExprKind::FieldAccess {
                    receiver,
                    field_index,
                    field_name,
                    is_class_field: true,
                    ..
                } => return Self::field(receiver, *field_index, field_name),
                HirExprKind::FieldAccess { receiver, .. }
                | HirExprKind::TupleIndex { receiver, .. }
                | HirExprKind::Index { receiver, .. } => receiver,
                _ => return None,
            };
        }
    }

    fn field(object: &HirExpr, index: usize, name: &'e str) -> Option<Self> {
        let field = (object.ty.nominal_def()?, index);
        Some(Self::Field { field, name })
    }

    fn is_read_by(self, expr: &HirExpr) -> bool {
        let mut found = false;
        visit::visit_expr(expr, &mut |expr: &HirExpr| {
            found |= match (self, &expr.kind) {
                (Self::Local(local), HirExprKind::Local(read)) => local == *read,
                (
                    Self::Field { field, .. },
                    HirExprKind::FieldAccess {
                        receiver,
                        field_index,
                        is_class_field: true,
                        ..
                    },
                ) => receiver.ty.nominal_def() == Some(field.0) && *field_index == field.1,
                _ => false,
            };
            !found
        });
        found
    }
}

/// The field, the call that gets its value and what is in the way.
type Copies<'a> = (Option<&'a str>, Option<&'a str>, Found);

struct Changes<'p, 'a, 's> {
    program: &'p Program<'a>,
    effects: &'p HashMap<DefId, ExitEffectSummary>,
    body: &'a HirBlock,
    found: BTreeMap<Span, Copies<'a>>,
    is_shown: &'s dyn Fn(Span) -> bool,
}

impl<'a> Changes<'_, 'a, '_> {
    /// `value` replaces what `root` holds, or a part of it.
    fn change(&mut self, root: Root<'a>, value: &'a HirExpr, ty: &Ty, at: Span) {
        // From the outermost call to the one that gets the value.
        let mut path = Vec::new();
        if !self.reader(root, value, ty, &mut path) {
            return;
        }
        let Some(call) = path.last().copied() else {
            return;
        };
        if self.evaluated_here(call, 0) || !self.changes_its_input(call, root, ty) {
            return;
        }
        let (field, name) = match root {
            Root::Field { field, name } => (Some(field), Some(name)),
            Root::Local(_) => (None, None),
        };
        let mut search = Search::new(self.program, self.effects, self.is_shown, field);
        let closures = Search::closures(self.body);
        let mut found = search.call(call, &closures);
        for (outer, inner) in path.iter().zip(path.iter().skip(1)).rev() {
            if found.is_some() {
                break;
            }
            if matches!(outer.kind, HirExprKind::Propagate(_)) {
                found = Some(Found {
                    reason: Reason::Leaves,
                    name: "?".to_owned(),
                    at: outer.span,
                });
                break;
            }
            // Its other operands run after the first one gave a value back.
            let mut later = operands(outer);
            later.retain(|operand| !contains(operand, inner));
            found = later
                .into_iter()
                .find_map(|operand| search.expression(operand, &closures))
                .or_else(|| search.call(outer, &closures));
        }
        if field.is_some() && found.is_none() {
            found = search.drops(ty);
        }
        if let Some(found) = found {
            let call = self.method_of(call).map(|f| f.name.as_str());
            self.found.insert(at, (name, call, found));
        }
    }

    /// Follow `value` to the call that gets the old value when nothing reads
    /// it later.
    fn reader(
        &self,
        root: Root<'_>,
        value: &'a HirExpr,
        ty: &Ty,
        path: &mut Vec<&'a HirExpr>,
    ) -> bool {
        path.push(value);
        if let HirExprKind::Propagate(inner) | HirExprKind::ForceUnwrap(inner) = &value.kind {
            return self.reader(root, inner, ty, path);
        }
        if let HirExprKind::Call {
            target: CallTarget::EnumVariant { .. },
            args,
            ..
        } = &value.kind
            && let [inner] = args.as_slice()
        {
            return self.reader(root, inner, ty, path);
        }
        if rebuild(value).is_some() || update(value).is_some() {
            return false;
        }
        let operands = operands(value);
        let readers: Vec<_> = operands.iter().filter(|o| root.is_read_by(o)).collect();
        if let [only] = readers.as_slice() {
            let before = path.len();
            if self.reader(root, only, ty, path) {
                return true;
            }
            path.truncate(before);
        }
        let is_call =
            matches!(value.kind, HirExprKind::Call { .. }) || self.method_of(value).is_some();
        let carries =
            |found: &Ty| found == ty || matches!(found, Ty::Optional(item) if **item == *ty);
        is_call && readers.iter().any(|operand| carries(&operand.ty))
    }

    /// Whether the caller applies the changes in a call itself. It evaluates
    /// everything else before, while the old value is still there.
    fn evaluated_here(&self, expr: &HirExpr, depth: usize) -> bool {
        if update(expr).is_some() {
            return true;
        }
        if let Some(whole) = rebuild(expr) {
            return whole
                .parts
                .iter()
                .any(|(_, part)| self.evaluated_here(part, depth));
        }
        self.program
            .expanded(expr, depth)
            .is_some_and(|body| self.evaluated_here(body, depth + 1))
    }

    /// The function that a call or an operator reaches.
    fn method_of(&self, value: &HirExpr) -> Option<&'a HirFunction> {
        behind_operator(self.program, value).or_else(|| self.program.called(value))
    }

    /// `target += value`, where `+` is a method.
    fn compound(&mut self, root: Root<'a>, op: BinaryOp, ty: &Ty, at: Span) {
        let Some(function) = behind_binary(self.program, op, ty) else {
            return;
        };
        let changes = |param| self.program.changes_part(function, param);
        let Root::Field { field, name } = root else {
            return;
        };
        if input_names(function).next().is_some_and(changes) {
            let mut search = Search::new(self.program, self.effects, self.is_shown, Some(field));
            let found = search.function(function, Closures::default());
            if let Some(found) = found.or_else(|| search.drops(ty)) {
                self.found
                    .insert(at, (Some(name), Some(&function.name), found));
            }
        }
    }

    /// Whether the function changes a collection in what it gets.
    fn changes_its_input(&self, call: &HirExpr, root: Root<'_>, ty: &Ty) -> bool {
        if maps_optional(call) {
            return true;
        }
        if let HirExprKind::Call {
            target: CallTarget::Direct { def_id, .. },
            ..
        } = &call.kind
            && WellKnown::from_def_id(*def_id).is_some()
        {
            // `filter` and others make a new collection anyway.
            return false;
        }
        let Some(function) = self.method_of(call) else {
            // Nobody knows which one runs, so it can be one that does.
            return true;
        };
        let inputs = input_names(function).zip(operands(call));
        inputs
            .filter(|(_, input)| input.ty == *ty && root.is_read_by(input))
            .any(|(param, _)| self.program.changes_part(function, param))
    }
}

impl<'a> Visitor<'a> for Changes<'_, 'a, '_> {
    fn statement(&mut self, statement: &'a HirStmt) {
        if let HirStmtKind::Assign { target, op, value } = &statement.kind
            && let Some(root) = Root::of(target)
        {
            let ty = match &value.ty {
                Ty::Optional(item) => item,
                ty => ty,
            };
            match op.binary() {
                Some(op) => self.compound(root, op, ty, statement.span),
                None => self.change(root, value, ty, statement.span),
            }
        }
    }

    fn expression(&mut self, expr: &'a HirExpr) -> bool {
        match &expr.kind {
            // The compiler wrote both, and takes the first if it is quiet.
            HirExprKind::If {
                conditions,
                then_branch,
                ..
            } if matches!(
                conditions.as_slice(),
                [HirCondition::Expr(asks)] if matches!(asks.kind, HirExprKind::IsQuiet(_))
            ) =>
            {
                visit::visit_block(then_branch, self);
                false
            }
            HirExprKind::Call {
                target: CallTarget::Direct { def_id, .. },
                args,
                ..
            } if WellKnown::from_def_id(*def_id).is_some_and(locks) => {
                if let Some(HirExprKind::Closure { params, body, .. }) =
                    args.last().map(|arg| &arg.kind)
                    && let Some(result) = &body.tail_expr
                {
                    for param in params {
                        for part in parts(result).into_iter().filter(|part| part.ty == param.ty) {
                            self.change(Root::Local(param.local_id), part, &param.ty, part.span);
                        }
                    }
                }
                true
            }
            _ => true,
        }
    }
}

/// The parts of nested tuples.
fn parts(expr: &HirExpr) -> Vec<&HirExpr> {
    match &expr.kind {
        HirExprKind::Tuple(items) => items.iter().flat_map(parts).collect(),
        _ => vec![expr],
    }
}

const fn locks(method: WellKnown) -> bool {
    matches!(
        method,
        WellKnown::MutexWithLockMethod | WellKnown::MutexUpdateMethod
    )
}

fn maps_optional(call: &HirExpr) -> bool {
    matches!(
        &call.kind,
        HirExprKind::Call { target: CallTarget::Direct { def_id, .. }, .. }
            if matches!(
                WellKnown::from_def_id(*def_id),
                Some(WellKnown::OptionalMapMethod | WellKnown::OptionalAndThenMethod)
            )
    )
}

/// What a call or an operator evaluates before it runs, in order.
fn operands(expr: &HirExpr) -> Vec<&HirExpr> {
    match &expr.kind {
        HirExprKind::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem,
            lhs,
            rhs,
        } => vec![lhs, rhs],
        HirExprKind::Unary { operand, .. } => vec![operand],
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            let first = callee.as_deref().into_iter().chain(receiver.as_deref());
            first.chain(args).collect()
        }
        _ => Vec::new(),
    }
}

fn contains(expr: &HirExpr, part: &HirExpr) -> bool {
    let mut found = false;
    visit::visit_expr(expr, &mut |expr: &HirExpr| {
        found |= std::ptr::eq(expr, part);
        !found
    });
    found
}
