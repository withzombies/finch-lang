//! Monomorphization needs finitely many distinct versions of each declaration.
//! Track type parameters separately. Swapping two parameters or replacing one
//! with a fixed type can terminate. Passing a parameter back to itself inside
//! a new array, tuple or nominal type on every trip around a cycle cannot.

use std::collections::{BTreeMap, HashSet};

use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::hir::{CallTarget, HirExpr, HirExprKind, HirGenericParam, HirModule};
use crate::ids::{DefId, ModuleId, TypeParamId};
use crate::{Diagnostic, DiagnosticBag, Span, Ty, visit};

// Methods in one impl can share a type parameter without calling each other.
type Slot = (DefId, TypeParamId);

struct Edge {
    target: Slot,
    span: Span,
    grows: bool,
}

#[derive(Default)]
struct Flow(BTreeMap<Slot, Vec<Edge>>);

impl Flow {
    fn argument(&mut self, from: DefId, target: Slot, arg: &Ty, span: Span) {
        // A projection can remove a layer (`T.Item`) or normalize to T itself.
        // The concrete specialization check handles those cases separately.
        if arg.mentions_assoc_proj() {
            return;
        }
        arg.visit_components(|part| {
            if let Ty::Param { id, .. } = part {
                self.0.entry((from, *id)).or_default().push(Edge {
                    target,
                    span,
                    grows: !matches!(arg, Ty::Param { .. }),
                });
            }
        });
    }

    fn arguments(
        &mut self,
        from: DefId,
        to: DefId,
        params: &[HirGenericParam],
        args: &[Ty],
        span: Span,
    ) {
        for (param, arg) in params.iter().zip(args) {
            self.argument(from, (to, param.id), arg, span);
        }
    }

    fn field(&mut self, ctx: &SemaContext, owner: DefId, ty: &Ty, span: Span) {
        // A reference breaks an inline layout cycle, but the compiler still
        // needs the concrete types of the fields on both sides of it.
        ty.visit_components(|part| {
            let Some((def, args)) = nominal(part) else {
                return;
            };
            let params = ctx
                .structs
                .get(&def)
                .map(|s| &s.generics)
                .or_else(|| ctx.classes.get(&def).map(|c| &c.generics))
                .or_else(|| ctx.enums.get(&def).map(|e| &e.generics));
            if let Some(params) = params {
                self.arguments(owner, def, params, args, span);
            }
        });
    }

    fn call(&mut self, ctx: &SemaContext, from: DefId, expression: &HirExpr) {
        let (to, actual, args): (_, _, &[Ty]) = match &expression.kind {
            HirExprKind::Call {
                target:
                    CallTarget::Direct {
                        def_id,
                        static_receiver,
                        type_args,
                    },
                receiver,
                ..
            } => (
                *def_id,
                static_receiver
                    .as_deref()
                    .or_else(|| receiver.as_ref().map(|e| &e.ty)),
                type_args,
            ),
            HirExprKind::Call {
                target:
                    CallTarget::TraitConformance {
                        method_def,
                        conformance,
                        static_receiver,
                        type_args,
                        ..
                    },
                receiver,
                ..
            } => {
                let Some(requirement) = ctx.funcs.get(method_def) else {
                    return;
                };
                let Some(implementation) = ctx
                    .conformances
                    .iter()
                    .find(|c| c.id == *conformance)
                    .and_then(|c| c.method_impls.get(&requirement.callable_key))
                else {
                    return;
                };
                (
                    *implementation,
                    static_receiver
                        .as_deref()
                        .or_else(|| receiver.as_ref().map(|e| &e.ty)),
                    type_args,
                )
            }
            HirExprKind::ComputedPropAccess { receiver, prop_def } => {
                (*prop_def, Some(&receiver.ty), &[])
            }
            _ => return,
        };
        let Some(sig) = ctx.funcs.get(&to) else {
            return;
        };
        self.arguments(from, to, &sig.generics, args, expression.span);
        if let Some((owner, params)) = sig.owner_ty.as_ref().and_then(nominal)
            && let Some((receiver, values)) = actual.and_then(nominal)
            && owner == receiver
        {
            for (param, arg) in params.iter().zip(values) {
                if let Ty::Param { id, .. } = param {
                    self.argument(from, (to, *id), arg, expression.span);
                }
            }
        }
    }

    fn diagnose(&self, ctx: &SemaContext, bag: &mut DiagnosticBag) {
        let graph = Dependencies::build(self.0.keys().copied(), |slot| {
            self.0
                .get(&slot)
                .into_iter()
                .flatten()
                .map(|edge| edge.target)
        });
        let mut reported = HashSet::new();
        for cycle in graph.cycles {
            let slots: HashSet<_> = cycle.iter().copied().collect();
            let witness = cycle
                .iter()
                .flat_map(|key| &self.0[key])
                .find(|edge| edge.grows && slots.contains(&edge.target));
            let Some(edge) = witness else { continue };
            if !reported.insert(edge.span) {
                continue;
            }
            let Some(def) = ctx.defs.get(&edge.target.0) else {
                continue;
            };
            bag.emit(
                Diagnostic::error(format!("recursive specialization of `{}` keeps growing", def.name))
                    .with_code("E0378")
                    .with_primary_label(edge.span, "each step wraps a type parameter in a larger type")
                    .with_secondary_label(def.span, "the compiler would need infinitely many concrete versions")
                    .with_help("keep the type arguments stable across recursion or move the changing data into a value"),
            );
        }
    }
}

fn nominal(ty: &Ty) -> Option<(DefId, &[Ty])> {
    match ty {
        Ty::Class { def, args } | Ty::Struct { def, args } | Ty::Enum { def, args } => {
            Some((*def, args))
        }
        _ => None,
    }
}

pub(crate) fn check(
    ctx: &SemaContext,
    modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let mut flow = Flow::default();
    for module in modules.values() {
        let fields = module
            .structs
            .iter()
            .map(|s| (s.def_id, &s.fields))
            .chain(module.classes.iter().map(|c| (c.def_id, &c.fields)));
        for (owner, fields) in fields {
            for field in fields {
                flow.field(ctx, owner, &field.ty, field.span);
            }
        }
        for e in &module.enums {
            for case in &e.cases {
                for field in &case.payload {
                    flow.field(ctx, e.def_id, field, case.span);
                }
            }
        }
        for f in module.callables() {
            if let Some(body) = &f.body
                && (!f.generics.is_empty() || f.owner_ty.is_some())
            {
                visit::visit_block(body, &mut |expr: &HirExpr| {
                    flow.call(ctx, f.def_id, expr);
                    true
                });
            }
        }
    }
    flow.diagnose(ctx, bag);
}
