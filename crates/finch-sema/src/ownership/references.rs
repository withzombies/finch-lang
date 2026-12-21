//! Determine whether a value can preserve the identity of an input. For
//! example, mapping an error to an enum containing only text cannot keep
//! the reader that produced the error, even if the enum is stored later.

use std::collections::{HashMap, HashSet};

use super::{DefId, Origin, Roots, SemaContext, Ty};

pub(super) struct References {
    /// These definitions can only carry references through type arguments.
    values: HashSet<DefId>,
}

impl References {
    pub(super) fn new(ctx: &SemaContext) -> Self {
        // Follow the stored fields once per package. Propagating backwards
        // also handles recursive values behind arrays without expanding
        // generic types or recursing down a chain of nominal declarations.
        let mut values: HashSet<_> = ctx
            .structs
            .keys()
            .chain(ctx.enums.keys())
            .copied()
            .collect();
        let mut users = HashMap::<DefId, Vec<DefId>>::new();
        let mut pending = Vec::new();
        let mut inspect = |owner: DefId, field: &Ty| {
            field.visit_components(|part| match part {
                Ty::Struct { def, .. } | Ty::Enum { def, .. } if values.contains(def) => {
                    users.entry(*def).or_default().push(owner);
                }
                Ty::Param { id, .. } if ctx.nominal_generics(owner).iter().any(|p| p.id == *id) => {
                }
                part if may_alias(part) => pending.push(owner),
                _ => {}
            });
        };
        for (&id, s) in &ctx.structs {
            for field in &s.fields {
                inspect(id, &field.ty);
            }
        }
        for (&id, e) in &ctx.enums {
            for field in e.cases.iter().flat_map(|c| &c.payload) {
                inspect(id, field);
            }
        }
        while let Some(def) = pending.pop() {
            if values.remove(&def)
                && let Some(dependents) = users.remove(&def)
            {
                pending.extend(dependents);
            }
        }
        Self { values }
    }

    pub(super) fn carries(&self, ty: &Ty) -> bool {
        ty.find_component(|part| match part {
            Ty::Struct { def, .. } | Ty::Enum { def, .. } => !self.values.contains(def),
            _ => may_alias(part),
        })
        .is_some()
    }

    pub(super) fn roots(&self, ty: &Ty, root: Origin) -> Roots {
        if self.carries(ty) {
            Roots::from([root])
        } else {
            Roots::new()
        }
    }
}

/// `Ty::find_component` visits collection elements and generic arguments
/// separately. An opaque handle, closure or unknown type can retain aliases.
fn may_alias(part: &Ty) -> bool {
    !matches!(
        part,
        Ty::Error
            | Ty::Void
            | Ty::Never
            | Ty::Bool
            | Ty::Int(_)
            | Ty::Float64
            | Ty::String
            | Ty::Array(_)
            | Ty::Set(_)
            | Ty::Optional(_)
            | Ty::Dict(..)
            | Ty::Result { .. }
            | Ty::Tuple(_)
    )
}
