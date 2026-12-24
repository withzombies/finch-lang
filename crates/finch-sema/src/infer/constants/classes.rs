//! The default of a class field runs for each new object. One that always
//! makes its own class again would run until the stack is full. A generated
//! initializer is part of the code that uses it, so its defaults cannot make
//! the class again even if they do so only sometimes.

use std::collections::{BTreeMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::hir::{BinaryOp, CallTarget, FuncKind, HirClass, HirCondition, HirExpr, HirExprKind};
use crate::ids::DefId;
use crate::visit::{Visitor, visit_expr, walk_expr};

/// A field of a class, by its index.
type Field = (DefId, usize);

struct Edge {
    to: Field,
    site: Span,
    /// The default runs whenever the one that contains it does.
    always: bool,
    /// The code of the default is part of the one that contains it.
    generated: bool,
}

struct Defaults<'a> {
    ctx: &'a SemaContext,
    always: bool,
    edges: Vec<Edge>,
}

impl Defaults<'_> {
    fn omitted(&mut self, class: DefId, supplied: &[usize], generated: bool, site: Span) {
        let fields = self.ctx.classes.get(&class).map(|c| c.fields.as_slice());
        for (i, field) in fields.unwrap_or_default().iter().enumerate() {
            if field.default_expr.is_some() && !supplied.contains(&i) {
                self.edges.push(Edge {
                    to: (class, i),
                    site,
                    always: self.always,
                    generated,
                });
            }
        }
    }

    /// Only `first`, if any, runs whenever `expr` does.
    fn sometimes(&mut self, expr: &HirExpr, first: Option<&HirExpr>) {
        let outer = self.always;
        if let Some(first) = first.filter(|_| outer) {
            visit_expr(first, self);
        }
        self.always = false;
        walk_expr(expr, self);
        self.always = outer;
    }
}

impl Visitor<'_> for Defaults<'_> {
    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Call { target, .. } => {
                match (target, expr.ty.nominal_def()) {
                    (
                        CallTarget::ClassInit {
                            class_def,
                            supplied_fields,
                            ..
                        },
                        _,
                    ) => self.omitted(*class_def, supplied_fields, true, expr.span),
                    // A handwritten `init` runs every default before its body.
                    (CallTarget::Direct { def_id, .. }, Some(class))
                        if self
                            .ctx
                            .funcs
                            .get(def_id)
                            .is_some_and(|f| f.kind == FuncKind::Init) =>
                    {
                        self.omitted(class, &[], false, expr.span);
                    }
                    _ => {}
                }
                true
            }
            HirExprKind::Binary {
                op: BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce,
                lhs: first,
                ..
            }
            | HirExprKind::Match { subject: first, .. } => {
                self.sometimes(expr, Some(first));
                false
            }
            HirExprKind::If { conditions, .. } => {
                let first = conditions.first().map(|condition| match condition {
                    HirCondition::Expr(value)
                    | HirCondition::Let { value, .. }
                    | HirCondition::Case { value, .. } => value,
                });
                self.sometimes(expr, first);
                false
            }
            // A block can leave early.
            HirExprKind::Closure { .. } | HirExprKind::Block(_) => {
                self.sometimes(expr, None);
                false
            }
            _ => true,
        }
    }
}

pub(in crate::infer) fn check<'a>(
    ctx: &SemaContext,
    classes: impl Iterator<Item = &'a HirClass>,
    bag: &mut DiagnosticBag,
) {
    let mut edges = BTreeMap::<Field, Vec<Edge>>::new();
    for class in classes {
        for field in &class.fields {
            if let Some(default) = &field.default_expr {
                let mut defaults = Defaults {
                    ctx,
                    always: true,
                    edges: Vec::new(),
                };
                visit_expr(default, &mut defaults);
                edges.insert((class.def_id, field.index), defaults.edges);
            }
        }
    }
    let endless = |edge: &Edge| edge.always;
    let generated = |edge: &Edge| edge.generated;
    let mut reported = HashSet::new();
    for (follows, label) in [
        (
            &endless as &dyn Fn(&Edge) -> bool,
            "this runs for each new object, so it never ends",
        ),
        (&generated, "the generated initializer would contain itself"),
    ] {
        let graph = Dependencies::build(edges.keys().copied(), |field| {
            let edges = edges.get(&field).into_iter().flatten();
            edges.filter(|e| follows(e)).map(|e| e.to)
        });
        for cycle in graph.cycles {
            let root = cycle.iter().min().copied();
            let Some((root, edge)) = root.and_then(|root| {
                let mut edges = edges[&root].iter();
                Some((root, edges.find(|e| follows(e) && cycle.contains(&e.to))?))
            }) else {
                continue;
            };
            if cycle.iter().any(|field| !reported.insert(*field)) {
                continue;
            }
            let name = &ctx.classes[&root.0].fields[root.1].name;
            let made = ctx.def_name(edge.to.0);
            bag.emit(
                Diagnostic::error(format!(
                    "the default of `{name}` makes a `{made}`, which needs this default again"
                ))
                .with_code("E0302")
                .with_primary_label(edge.site, label)
                .with_help(format!(
                    "make the field optional with the default `nil`, or pass `{name}` when you make the object"
                )),
            );
        }
    }
}
