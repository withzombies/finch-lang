//! Value types must have a finite inline representation. This is separate
//! from ARC cycles. Arrays and class references can point back to their
//! owner without embedding another copy of that owner.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::ids::TypeParamId;
use crate::{DefId, Diagnostic, DiagnosticBag, Span, Ty};

type Slot<'a> = (DefId, Span, &'a Ty);
type Edges = BTreeMap<DefId, Vec<(DefId, Span)>>;

/// Ask which nominal layouts are needed to lay out each stored value.
/// A generic argument only participates if its corresponding parameter
/// is stored inline. `Cell<T> { let value: T }` needs T's layout, whereas
/// `List<T> { let values: [T] }` only needs room for an array handle.
fn inline_dependencies(ctx: &SemaContext) -> Edges {
    let mut work = Vec::new();
    for s in ctx.structs.values() {
        for field in &s.fields {
            work.push((s.def_id, field.span, &field.ty));
        }
    }
    for e in ctx.enums.values() {
        for case in &e.cases {
            for ty in &case.payload {
                work.push((e.def_id, case.span, ty));
            }
        }
    }

    // Process each type occurrence once. Defer an argument until its
    // parameter is known to be stored, even through another wrapper.
    // Never expand specializations like Bad<T> -> Bad<[T]> -> ...
    let mut edges = Edges::new();
    let mut stored = HashSet::new();
    let mut waiting: HashMap<(DefId, TypeParamId), Vec<Slot<'_>>> = HashMap::new();
    while let Some((owner, span, ty)) = work.pop() {
        match ty {
            Ty::Param { id, .. } => {
                let key = (owner, *id);
                if stored.insert(key)
                    && let Some(slots) = waiting.remove(&key)
                {
                    work.extend(slots);
                }
            }
            Ty::Tuple(fields) => work.extend(fields.iter().map(|f| (owner, span, &f.ty))),
            Ty::Optional(inner) => work.push((owner, span, inner)),
            Ty::Result { ok, err } => {
                work.push((owner, span, ok));
                work.push((owner, span, err));
            }
            Ty::Struct { def, args } | Ty::Enum { def, args } => {
                edges.entry(owner).or_default().push((*def, span));
                let Some(params) = ctx
                    .structs
                    .get(def)
                    .map(|s| &s.generics)
                    .or_else(|| ctx.enums.get(def).map(|e| &e.generics))
                else {
                    continue;
                };
                for (param, arg) in params.iter().zip(args) {
                    let key = (*def, param.id);
                    let slot = (owner, span, arg);
                    if stored.contains(&key) {
                        work.push(slot);
                    } else {
                        waiting.entry(key).or_default().push(slot);
                    }
                }
            }
            // Reference-backed types and scalars have a fixed representation.
            _ => {}
        }
    }
    for links in edges.values_mut() {
        links.sort_unstable_by_key(|(id, span)| (span.file, span.start, *id));
    }
    edges
}

pub(crate) fn check(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    let edges = inline_dependencies(ctx);
    let graph = Dependencies::build(edges.keys().copied(), |id| {
        edges.get(&id).into_iter().flatten().map(|(next, _)| *next)
    });
    for component in graph.cycles {
        let members: HashSet<_> = component.iter().copied().collect();
        let mut sites = component.iter().filter_map(|id| {
            let (next, span) = edges
                .get(id)?
                .iter()
                .find(|(next, _)| members.contains(next))?;
            Some((*id, *next, *span))
        });
        let Some((id, next, span)) = sites.next() else {
            continue;
        };
        let name = ctx.def_name(id);
        let mut diag =
            Diagnostic::error(format!("recursive value type `{name}` has no finite size"))
                .with_code("E0374")
                .with_primary_label(
                    span,
                    format!("`{name}` stores `{}` inline", ctx.def_name(next)),
                );
        for (from, to, at) in sites.take(3) {
            diag = diag.with_secondary_label(
                at,
                format!(
                    "`{}` stores `{}` inline",
                    ctx.def_name(from),
                    ctx.def_name(to)
                ),
            );
        }
        bag.emit(diag.with_note("break the cycle with an array of children or a class reference. An optional still stores its payload inline"));
    }
}
