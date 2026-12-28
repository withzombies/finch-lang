//! Finds the places of one body, asks for their other forms and builds them.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::Ty;
use finch_sema::hir::{AssignOp, BinaryOp, HirExpr, HirExprKind, HirStmt, HirStmtKind};
use finch_sema::rewrite::Tools;
use finch_sema::visit::mutable::{Visitor, visit_block, visit_expr, walk_expr};

use crate::build::{self, Answers, Build, LazyForms};
use crate::convert::{assignment, fits, known, literal, what, written};
use crate::interface::{Form, Neighbor, Operand, Operator, Place, Sign, What};
use crate::neighbors::{Instead, Known, Value};
use crate::rewriter::Forms;
use crate::unchanged::unchanged_arguments;
use crate::written::{Source, WrittenNodes};

pub(crate) struct Body<'a, 'f> {
    module: &'a str,
    nodes: WrittenNodes,
    known: &'a Known,
    forms: &'a mut Forms<'f>,
    tools: &'a mut dyn Tools,
    /// Compound assignments that already stand in a form of their own. The walk
    /// comes to each of these copies once.
    copies: HashMap<Span, usize>,
    /// The expressions around the walk. The compiler can put a node of its own
    /// around a written one, and both have one span.
    around: Vec<Span>,
}

impl<'a, 'f> Body<'a, 'f> {
    pub(crate) fn new(
        module: &'a str,
        nodes: WrittenNodes,
        known: &'a Known,
        forms: &'a mut Forms<'f>,
        tools: &'a mut dyn Tools,
    ) -> Self {
        Self {
            module,
            nodes,
            known,
            forms,
            tools,
            copies: HashMap::new(),
            around: Vec::new(),
        }
    }

    fn build(&mut self, span: Span) -> Build<'_> {
        Build {
            tools: self.tools,
            span,
        }
    }
}

impl Visitor for Body<'_, '_> {
    /// `x += e`. The values inside of it change afterwards, in each copy.
    fn statement(&mut self, stmt: &mut HirStmt) {
        let HirStmtKind::Assign { op, value, .. } = &stmt.kind else {
            return;
        };
        if let Some(left) = self.copies.get_mut(&stmt.span)
            && *left > 0
        {
            *left -= 1;
            return;
        }
        let Some(operator) = op.binary().and_then(known) else {
            return;
        };
        if self.nodes.update(stmt.span) != Some(*op) {
            return;
        }
        let text = self.forms.text(stmt.span);
        let place = Place {
            what: What::Update(operator),
            is_condition: false,
            text: &text,
            neighbors: &[],
        };
        let tools = &self.tools;
        let ty = &value.ty;
        let forms = self.forms.of(
            stmt.span,
            place,
            |form| {
                assignment(form)
                    .is_some_and(|op| op.binary().is_none_or(|op| tools.has_operator(op, ty)))
            },
            |form| assignment(form).map_or("", AssignOp::text).to_owned(),
        );
        let others: Vec<_> = forms
            .into_iter()
            .filter_map(|(number, form)| Some((number, assignment(form)?)))
            .collect();
        if others.is_empty() {
            return;
        }
        *self.copies.entry(stmt.span).or_default() += others.len() + 1;
        let span = stmt.span;
        let written = std::mem::replace(
            stmt,
            HirStmt {
                kind: HirStmtKind::Break,
                span,
            },
        );
        *stmt = build::update(self.build(span), written, others);
    }

    fn expression(&mut self, expr: &mut HirExpr) -> bool {
        match &mut expr.kind {
            HirExprKind::Check { .. } => return false,
            HirExprKind::Closure { body, locals, .. } => {
                let start = self.tools.locals().len();
                visit_block(body, self);
                locals.extend_from_slice(&self.tools.locals()[start..]);
                return false;
            }
            HirExprKind::Call {
                receiver,
                target,
                args,
                ..
            } => {
                if let Some(unchanged) = unchanged_arguments(target, self.module, self.tools) {
                    if let Some(receiver) = receiver {
                        visit_expr(receiver, self);
                    }
                    for (position, arg) in args.iter_mut().enumerate() {
                        if !unchanged.has(position) {
                            visit_expr(arg, self);
                        }
                    }
                    return false;
                }
            }
            _ => {}
        }
        let found = self.place(expr);
        if found.is_none() {
            return true;
        }
        self.around.push(expr.span);
        walk_expr(expr, self);
        self.around.pop();
        if let Some(found) = found {
            let nothing = HirExprKind::Error;
            let span = expr.span;
            let ty = expr.ty.clone();
            let written = std::mem::replace(
                expr,
                HirExpr {
                    kind: nothing,
                    ty,
                    span,
                },
            );
            *expr = found.build(written, self.build(span));
        }
        false
    }
}

/// The other forms of an expression, found before anything in it changed.
struct Found {
    what: What,
    op: Option<BinaryOp>,
    forms: Vec<(u32, Form)>,
    is_free: bool,
    free_sides: (bool, bool),
    neighbors: Vec<(u32, Instead)>,
}

impl Body<'_, '_> {
    fn place(&mut self, expr: &HirExpr) -> Option<Found> {
        let span = expr.span;
        if self.around.contains(&span) {
            return None;
        }
        let source = self.nodes.expression(span);
        let rows = match source {
            Some(Source::Named) => self.known.rows(expr),
            _ => &[],
        };
        let is_condition = expr.ty == Ty::Bool && self.nodes.is_condition(span);
        let what = match source.and_then(|source| what(source, expr)) {
            Some(what) => what,
            None if is_condition || !rows.is_empty() => What::Other,
            None => return None,
        };
        let neighbors: Vec<_> = rows.iter().map(|(row, _)| *row).collect();
        let op = match source {
            Some(Source::Binary { op, .. }) => Some(op),
            _ => None,
        };
        let text = self.forms.text(span);
        let sides = match source {
            Some(Source::Binary { first, second, .. }) => [first, second],
            Some(Source::Unary { operand, .. }) => [operand; 2],
            _ => [span; 2],
        };
        let sides = sides.map(|side| self.forms.text(side));
        let is_joined = matches!(source, Some(Source::Binary { .. }));
        let tools = &self.tools;
        let shown: Vec<_> = rows
            .iter()
            .map(|(row, instead)| (*row, instead, self.shown(expr, row, instead)))
            .collect();
        let find = |row: &Neighbor| shown.iter().find(|(known, ..)| std::ptr::eq(*known, row));
        let place = Place {
            what,
            is_condition,
            text: &text,
            neighbors: &neighbors,
        };
        let forms = self.forms.of(
            span,
            place,
            |form| fits(form, what, expr, &**tools),
            |form| match form {
                Form::Operator(operator) => written(operator).text().to_owned(),
                Form::Only(Operand::First) => sides[0].clone(),
                Form::Only(Operand::Second) => sides[1].clone(),
                Form::Truth(value) => value.to_string(),
                Form::Reversed if is_joined => format!("!({text})"),
                Form::Reversed => format!("!{text}"),
                Form::Number(number) => number.to_string(),
                Form::Store => "=".to_owned(),
                Form::Neighbor(row) => find(row).map_or_else(String::new, |(.., text)| text.clone()),
            },
        );
        let neighbors = forms.iter().filter_map(|&(number, form)| match form {
            Form::Neighbor(row) => Some((number, find(row)?.1.clone())),
            _ => None,
        });
        let neighbors = neighbors.collect();
        (!forms.is_empty()).then(|| Found {
            what,
            op,
            forms,
            is_free: build::is_effect_free(expr),
            free_sides: build::free_sides(expr),
            neighbors,
        })
    }

    /// What the report shows for a row of the library.
    fn shown(&self, expr: &HirExpr, row: &Neighbor, instead: &Instead) -> String {
        match instead {
            Instead::Named(_) => {
                let name = row.instead.split('(').next();
                let name = name.and_then(|name| name.rsplit('.').next());
                name.unwrap_or(row.instead).to_owned()
            }
            Instead::Value(value) => self.shown_value(expr, row, value),
        }
    }

    fn shown_value(&self, expr: &HirExpr, row: &Neighbor, value: &Value) -> String {
        let HirExprKind::Call { args, names, .. } = &expr.kind else {
            return row.instead.to_owned();
        };
        match value {
            // Also in `name?.trimmed()`, where the receiver has no place.
            Value::Receiver => {
                let before = self.forms.text(Span {
                    end: names.callee.start,
                    ..expr.span
                });
                let before = before.trim_end();
                let before = before.strip_suffix('.').unwrap_or(before);
                before.strip_suffix('?').unwrap_or(before).trim_end().to_owned()
            }
            Value::Argument(position) => {
                let arg = args.get(*position);
                arg.map_or_else(String::new, |arg| self.forms.text(arg.span))
            }
            Value::Ok(inner) if **inner != Value::Nothing => {
                format!(".ok({})", self.shown_value(expr, row, inner))
            }
            Value::True | Value::Nothing | Value::Ok(_) | Value::Run(..) => {
                row.instead.to_owned()
            }
        }
    }
}

impl Found {
    fn build(self, mut expr: HirExpr, mut build: Build<'_>) -> HirExpr {
        let mut answers = Answers::default();
        let mut operators = Vec::new();
        let mut lazy = LazyForms::default();
        let mut literals = Vec::new();
        for (number, form) in self.forms {
            match (self.what, form) {
                (What::Truth(_), Form::Truth(value)) => {
                    literals.push((number, HirExprKind::BoolLit(value)));
                }
                (_, Form::Truth(value)) => answers.fixed.push((number, value)),
                (_, Form::Reversed)
                | (What::Binary(Operator::Eq | Operator::Ne), Form::Operator(_))
                | (What::Unary(Sign::Not), Form::Only(_)) => answers.reversed.push(number),
                (What::Binary(Operator::And | Operator::Or), Form::Operator(_)) => {
                    lazy.other_operator = Some(number);
                }
                (What::Binary(_), Form::Only(Operand::First)) => lazy.only_first = Some(number),
                (What::Binary(_), Form::Only(Operand::Second)) => lazy.only_second = Some(number),
                (What::Unary(_), Form::Only(_)) => {
                    return build::unsigned(build, expr, number);
                }
                (_, Form::Operator(operator)) => operators.push((number, written(operator))),
                (What::Negative(value), Form::Only(_)) => {
                    literals.extend(literal(value.opposite(), &expr.ty).map(|kind| (number, kind)));
                }
                (_, Form::Number(value)) => {
                    literals.extend(literal(value, &expr.ty).map(|kind| (number, kind)));
                }
                (_, Form::Store | Form::Only(_) | Form::Neighbor(_)) => {}
            }
        }
        if !literals.is_empty() {
            return build::literals(build, expr, literals);
        }
        if let (Some(op), [(number, _), ..]) = (self.op, operators.as_slice()) {
            if matches!(op, BinaryOp::RangeHalfOpen | BinaryOp::RangeClosed) {
                return build::range(build, expr, op, *number);
            }
            expr = build::operators(build.again(), expr, op, operators);
        }
        if lazy.is_some() {
            expr = build::lazy(build.again(), expr, lazy, self.free_sides);
        }
        if !self.neighbors.is_empty() {
            expr = build::neighbors(build.again(), expr, self.neighbors);
        }
        if answers.is_some() {
            expr = build::answers(build, expr, answers, self.is_free);
        }
        expr
    }
}
