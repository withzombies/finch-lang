//! Decide from its type whether a collection can be emptied while an update
//! runs. The variable that held it is empty until the result is stored, so
//! no user method that could read it may run in between.

use std::collections::HashSet;

use super::UpdateKind;
use crate::hir::{HirClass, HirEnum, HirField, HirGenericParam, HirStruct, bind_generics};
use crate::{DefId, Ty, WellKnown};

/// The declarations behind nominal types. Lowering and lint index them
/// differently but have to reach the same decision.
pub trait Declarations {
    fn structure(&self, def: DefId) -> Option<&HirStruct>;
    fn enumeration(&self, def: DefId) -> Option<&HirEnum>;
    fn class(&self, def: DefId) -> Option<&HirClass>;
    /// The stored fields of a struct or class. Other types have none.
    fn fields(&self, def: DefId) -> &[HirField] {
        let fields = self.structure(def).map(|found| &found.fields);
        fields
            .or_else(|| self.class(def).map(|found| &found.fields))
            .map_or(&[], Vec::as_slice)
    }
    /// The type parameters of a struct, class or enum.
    fn generics(&self, def: DefId) -> &[HirGenericParam] {
        let generics = self.structure(def).map(|found| &found.generics);
        generics
            .or_else(|| self.class(def).map(|found| &found.generics))
            .or_else(|| self.enumeration(def).map(|found| &found.generics))
            .map_or(&[], Vec::as_slice)
    }
    /// The declared name of a struct, class or enum.
    fn name(&self, def: DefId) -> Option<&str> {
        let name = self.structure(def).map(|found| &found.name);
        name.or_else(|| self.class(def).map(|found| &found.name))
            .or_else(|| self.enumeration(def).map(|found| &found.name))
            .map(String::as_str)
    }
    /// Whether the compiler wrote the conformance of `ty` to a trait. A type
    /// without one has none that the compiler wrote. Both answers come from
    /// [`ConformancesByTrait::applicable`](crate::hir::ConformancesByTrait::applicable).
    /// Lowering checks the conditions of an implementation. Lint cannot decide
    /// `Send` or normalize types, so it takes them as met: the checker accepts
    /// a key only if they are, and a wrong guess would report a copy that does
    /// not happen.
    fn is_generated(&self, ty: &Ty, conformance: WellKnown) -> bool;
    /// Replace the associated types that remain after a substitution.
    fn normalize(&self, ty: Ty) -> Ty {
        ty
    }
}

/// Why the old collection has to stay complete, which forces a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepsOld {
    /// Hashing or comparing a key can run a method of this type.
    Key(Ty),
    /// A merge can release any number of values that run code when dropped.
    /// Other updates displace one value, whose release can be postponed.
    Values,
}

pub fn keeps_old(
    kind: UpdateKind,
    collection: &Ty,
    declarations: &impl Declarations,
) -> Option<KeepsOld> {
    // Every update of a table hashes and compares keys.
    let (Ty::Dict(key, _) | Ty::Set(key)) = collection else {
        return None;
    };
    foreign_key(key, declarations)
        .map(KeepsOld::Key)
        .or_else(|| {
            (matches!(kind, UpdateKind::DictMerge | UpdateKind::DictCombine)
                && release_runs_code(collection, declarations, &mut HashSet::new()))
            .then_some(KeepsOld::Values)
        })
}

/// The part of a key whose hashing or equality is not generated, if any. A
/// handwritten method or a class can run any code.
pub fn foreign_key(key: &Ty, declarations: &impl Declarations) -> Option<Ty> {
    find_foreign(key, declarations, &mut HashSet::new())
}

fn find_foreign(ty: &Ty, all: &impl Declarations, seen: &mut HashSet<Ty>) -> Option<Ty> {
    match ty {
        Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => None,
        Ty::Optional(item) | Ty::Array(item) | Ty::Set(item) => find_foreign(item, all, seen),
        Ty::Tuple(fields) => fields
            .iter()
            .find_map(|field| find_foreign(&field.ty, all, seen)),
        Ty::Struct { .. } | Ty::Enum { .. } => {
            if !seen.insert(ty.clone()) {
                return None;
            }
            let generated = all.is_generated(ty, WellKnown::Hashable)
                && all.is_generated(ty, WellKnown::Equatable);
            match stored_types(ty, all) {
                Some(stored) if generated => stored
                    .iter()
                    .find_map(|stored| find_foreign(&stored.ty, all, seen)),
                _ => Some(ty.clone()),
            }
        }
        _ => Some(ty.clone()),
    }
}

/// Whether releasing a value can run a `drop` method or let one be observed
/// through a weak reference.
fn release_runs_code(ty: &Ty, all: &impl Declarations, seen: &mut HashSet<Ty>) -> bool {
    match ty {
        Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => false,
        Ty::Optional(item) | Ty::Array(item) | Ty::Set(item) => release_runs_code(item, all, seen),
        Ty::Dict(first, second)
        | Ty::Result {
            ok: first,
            err: second,
        } => release_runs_code(first, all, seen) || release_runs_code(second, all, seen),
        Ty::Tuple(fields) => fields
            .iter()
            .any(|field| release_runs_code(&field.ty, all, seen)),
        Ty::Struct { .. } | Ty::Enum { .. } => {
            seen.insert(ty.clone())
                && stored_types(ty, all).is_none_or(|stored| {
                    stored
                        .iter()
                        .any(|stored| !stored.is_weak && release_runs_code(&stored.ty, all, seen))
                })
        }
        _ => true,
    }
}

struct Stored {
    ty: Ty,
    is_weak: bool,
}

/// Every type that the fields of a struct or the cases of an enum can hold.
fn stored_types(ty: &Ty, all: &impl Declarations) -> Option<Vec<Stored>> {
    let (generics, args, stored): (_, _, Vec<_>) = match ty {
        Ty::Struct { def, args } => {
            let declared = all.structure(*def)?;
            let fields = declared.fields.iter();
            let stored = fields.map(|field| (&field.ty, field.is_weak)).collect();
            (&declared.generics, args, stored)
        }
        Ty::Enum { def, args } => {
            let declared = all.enumeration(*def)?;
            let payloads = declared.cases.iter().flat_map(|case| &case.payload);
            (
                &declared.generics,
                args,
                payloads.map(|ty| (ty, false)).collect(),
            )
        }
        _ => return None,
    };
    let subst = bind_generics(generics, args);
    Some(
        stored
            .into_iter()
            .map(|(stored, is_weak)| Stored {
                ty: all.normalize(stored.substitute(&subst, Some(ty))),
                is_weak,
            })
            .collect(),
    )
}
