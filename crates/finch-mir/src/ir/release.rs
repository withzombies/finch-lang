//! Which releases a program can see.

use std::collections::BTreeSet;

use super::{ClassId, ClassKind, MirFunction, MirModule, MirType};

/// The types whose last release a program can see. It can if that
///
/// - runs a `drop` method, here or in a native handle,
/// - clears a `weak` reference that somebody reads later, or
/// - may do one of these in a value that the type does not name. A closure, a
///   trait object, a stream and a native handle can hide any object.
///
/// Lending must not move such a release. The function that gets the value, or
/// one that it passes the value on to, ends it at a time that the guide
/// promises. So the caller hands it over instead of lending it. This holds for
/// known functions, and for calls through a closure or a trait.
///
/// [`MirType::release_is_observable`] asks less precisely, for one type and
/// without the program around it. It takes every object for a visible one, and
/// is for the passes that run before the module is complete.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VisibleReleases {
    /// Something in the program can see a release at all.
    any: bool,
    classes: Vec<bool>,
    structs: Vec<bool>,
    enums: Vec<bool>,
}

impl VisibleReleases {
    /// Look at the types of a module and at the weak references in its types
    /// and functions.
    pub(crate) fn of(module: &MirModule, functions: &[MirFunction]) -> Self {
        let class_fields = module.classes.iter().flat_map(|class| &class.fields);
        let struct_fields = module.structs.iter().flat_map(|def| &def.fields);
        let fields = class_fields.chain(struct_fields).filter(|f| f.is_weak);
        let locals = functions.iter().flat_map(|func| &func.locals);
        let weak = fields
            .map(|field| &field.ty)
            .chain(locals.filter(|decl| decl.is_weak).map(|decl| &decl.ty));
        let mut watched = BTreeSet::new();
        let mut watches_all = false;
        for ty in weak {
            match class_of(module, ty) {
                Some(class) => _ = watched.insert(class),
                None => watches_all = true,
            }
        }
        let mut all = Self {
            any: watches_all
                || !watched.is_empty()
                || module.classes.iter().any(|class| class.has_drop)
                || module.opaques.iter().any(|def| def.has_drop),
            classes: vec![false; module.classes.len()],
            structs: vec![false; module.structs.len()],
            enums: vec![false; module.enums.len()],
        };
        if !all.any {
            return all;
        }
        // A type is visible if one of its strong parts is. Types can refer to
        // each other in a circle, so repeat until nothing changes.
        let mut changed = true;
        while changed {
            changed = false;
            for (index, class) in module.classes.iter().enumerate() {
                // The runtime keeps values in its own kinds of objects.
                let known = matches!(
                    class.kind,
                    ClassKind::User | ClassKind::Actor | ClassKind::ClosureEnv
                );
                let mut fields = class.fields.iter().filter(|field| !field.is_weak);
                let seen = !known
                    || class.has_drop
                    || watches_all
                    || watched.contains(&class.id)
                    || fields.any(|field| all.contains(&field.ty));
                changed |= seen && !std::mem::replace(&mut all.classes[index], seen);
            }
            for (index, def) in module.structs.iter().enumerate() {
                let mut fields = def.fields.iter().filter(|field| !field.is_weak);
                let seen = fields.any(|field| all.contains(&field.ty));
                changed |= seen && !std::mem::replace(&mut all.structs[index], seen);
            }
            for (index, def) in module.enums.iter().enumerate() {
                let mut fields = def.variants.iter().flat_map(|variant| &variant.fields);
                let seen = fields.any(|field| all.contains(field));
                changed |= seen && !std::mem::replace(&mut all.enums[index], seen);
            }
        }
        all
    }

    /// Can a program see when the last reference to such a value goes away?
    /// A type that was added later counts as visible.
    pub(crate) fn contains(&self, ty: &MirType) -> bool {
        let known = |list: &[bool], index: usize| list.get(index).copied().unwrap_or(true);
        self.any
            && match ty {
                MirType::Closure { .. }
                | MirType::Existential { .. }
                | MirType::Stream(_)
                | MirType::OpaqueHandle(_) => true,
                MirType::Array(item) | MirType::Set(item) => self.contains(item),
                MirType::Dict(key, value) => self.contains(key) || self.contains(value),
                MirType::Tuple(items) => items.iter().any(|item| self.contains(item)),
                MirType::Struct(id) => known(&self.structs, id.index()),
                MirType::Enum(id) => known(&self.enums, id.index()),
                MirType::Class(id) => known(&self.classes, id.index()),
                MirType::Void
                | MirType::Bool
                | MirType::Int { .. }
                | MirType::Float64
                | MirType::String
                | MirType::FnPtr { .. }
                | MirType::RawPtr => false,
            }
    }
}

/// The class behind a weak reference, which is declared as an optional.
fn class_of(module: &MirModule, ty: &MirType) -> Option<ClassId> {
    match ty {
        MirType::Class(id) => Some(*id),
        MirType::Enum(id) => module
            .enum_def(*id)?
            .variants
            .iter()
            .flat_map(|variant| &variant.fields)
            .find_map(|field| match field {
                MirType::Class(id) => Some(*id),
                _ => None,
            }),
        _ => None,
    }
}
