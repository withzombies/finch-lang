//! Recover strong edges after substitution. For example, the declaration
//! Cell<T> has no named edge from its T field. Cell<Link> can nevertheless
//! participate in a cycle if Link owns that same concrete cell.

use std::collections::BTreeMap;

use finch_abi::TypeFlags;
use finch_sema::isolation::StorageCycles;

use crate::ir::{ClassId, EnumId, FieldDef, MirModule, MirType, StructId, WitnessTableId};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Layout {
    Class(ClassId),
    Struct(StructId),
    Enum(EnumId),
    Boxed(WitnessTableId),
}

#[derive(Default)]
struct Edges {
    strong: Vec<Layout>,
    erased: bool,
}

impl Edges {
    fn fields(fields: &[FieldDef]) -> Self {
        Self::stored(fields.iter().filter(|f| !f.is_weak).map(|f| &f.ty))
    }

    fn stored<'a>(types: impl IntoIterator<Item = &'a MirType>) -> Self {
        let mut edges = Self::default();
        let mut work: Vec<_> = types.into_iter().collect();
        while let Some(ty) = work.pop() {
            match ty {
                MirType::Class(id) => edges.strong.push(Layout::Class(*id)),
                MirType::Struct(id) => edges.strong.push(Layout::Struct(*id)),
                MirType::Enum(id) => edges.strong.push(Layout::Enum(*id)),
                MirType::Array(elem) | MirType::Set(elem) => work.push(elem),
                MirType::Dict(key, value) => {
                    work.push(key);
                    work.push(value);
                }
                MirType::Tuple(items) => work.extend(items),
                MirType::Closure { .. } | MirType::Existential { .. } => edges.erased = true,
                _ => {}
            }
        }
        edges
    }
}

/// Run once all recursive placeholders have their final fields, before
/// ownership elaboration chooses releases and publication barriers.
pub(super) fn specialize(module: &mut MirModule) {
    let mut edges = BTreeMap::new();
    for class in &module.classes {
        edges.insert(Layout::Class(class.id), Edges::fields(&class.fields));
    }
    for def in &module.structs {
        edges.insert(Layout::Struct(def.id), Edges::fields(&def.fields));
    }
    for def in &module.enums {
        let fields = def.variants.iter().flat_map(|v| &v.fields);
        edges.insert(Layout::Enum(def.id), Edges::stored(fields));
    }
    // An existential whose payload is a value owns a separate heap box.
    for table in &module.witness_tables {
        if !matches!(table.concrete_ty, MirType::Class(_)) {
            edges.insert(Layout::Boxed(table.id), Edges::stored([&table.concrete_ty]));
        }
    }
    let nodes: Vec<_> = edges.keys().copied().collect();
    let cycles = StorageCycles::analyze(
        &nodes,
        |id| edges[&id].strong.iter().copied(),
        |id| matches!(id, Layout::Class(_)),
        |id| edges[&id].erased,
    );
    // Class witnesses reuse the class allocation and its descriptor.
    for table in &mut module.witness_tables {
        let id = match table.concrete_ty {
            MirType::Class(c) => Layout::Class(c),
            _ => Layout::Boxed(table.id),
        };
        if cycles.can_cycle(id) {
            table.type_flags |= TypeFlags::CAN_CYCLE;
        }
        if cycles.reaches_cycle(id) {
            table.type_flags |= TypeFlags::REACHES_CYCLE;
        }
    }
    for id in nodes {
        let member = cycles.can_cycle(id);
        let reaches = cycles.reaches_cycle(id);
        let (can_cycle, reaches_cycle) = match id {
            Layout::Class(c) => {
                let def = &mut module.classes[c.index()];
                (&mut def.can_cycle, &mut def.reaches_cycle)
            }
            Layout::Struct(s) => {
                let def = &mut module.structs[s.index()];
                (&mut def.can_cycle, &mut def.reaches_cycle)
            }
            Layout::Enum(e) => {
                let def = &mut module.enums[e.index()];
                (&mut def.can_cycle, &mut def.reaches_cycle)
            }
            Layout::Boxed(_) => continue,
        };
        *can_cycle = member;
        *reaches_cycle = reaches;
    }
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::Span;

    use super::*;

    /// `MirType::reaches_cycle` follows an opaque handle to its definition.
    /// The layout of a struct that stores the handle does not. No handle
    /// is in a cycle today: the prelude and the Rust bindings say so.
    #[test]
    fn a_struct_does_not_take_cycle_flags_from_an_opaque_handle() {
        let mut module = MirModule::new("handles");
        let handle =
            MirType::OpaqueHandle(module.add_opaque("Ring", true, false, true, true, false));
        let fields = vec![FieldDef::immutable("ring", handle.clone())];
        let holder = module.add_struct("Holder", fields, false, false, true, Span::DUMMY);
        specialize(&mut module);
        assert!(handle.reaches_cycle(&module));
        assert!(!MirType::Struct(holder).reaches_cycle(&module));
    }
}
