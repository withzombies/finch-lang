//! `OrderedDict`, `OrderedSet` and `Deque` have what the native type has that they
//! stand in for. Only the names and labels are compared here. That calls also mean
//! the same is tested by `tests/drop_in.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use finch_sema::{
    CallableKey, DefId, Ty, assoc::WhereEnv, collect::SemaContext,
    presentation::builtin_properties_for_ty, traits::satisfies_trait,
};

use super::audit::{assert_reviewed, library, qualified};

struct Pair {
    variant: &'static str,
    native: Ty,
    /// The key of the native methods in the tables of the compiler.
    methods: &'static str,
    /// What the variant does not have, with the reason.
    missing: &'static [(&'static str, &'static str)],
}

fn pairs() -> [Pair; 3] {
    [
        Pair {
            variant: "collections.OrderedDict",
            native: Ty::dict(Ty::String, Ty::int()),
            methods: "Dict",
            missing: &[],
        },
        Pair {
            variant: "collections.OrderedSet",
            native: Ty::set(Ty::String),
            methods: "Set",
            missing: &[],
        },
        Pair {
            variant: "collections.Deque",
            native: Ty::array(Ty::String),
            methods: "Array",
            missing: &[],
        },
    ]
}

/// `get(_:default:)` for a method and `count` for a property.
fn spelled(key: &CallableKey) -> String {
    if key.is_property {
        return key.base_name.clone();
    }
    let labels: String = key
        .labels
        .iter()
        .map(|label| format!("{}:", label.as_deref().unwrap_or("_")))
        .collect();
    format!("{}({labels})", key.base_name)
}

/// The public traits of `ty`, and the members that they give it.
fn traits(ctx: &SemaContext, ty: &Ty, members: &mut BTreeSet<String>) {
    for (&id, info) in &ctx.traits {
        if !info.vis.is_pub() || !satisfies_trait(ctx, ty, id, &WhereEnv::default()) {
            continue;
        }
        members.insert(format!("trait {}", qualified(ctx, id)));
        members.extend(
            info.methods
                .iter()
                .map(|m| spelled(&ctx.funcs[m].callable_key)),
        );
    }
}

fn native_members(ctx: &SemaContext, pair: &Pair) -> BTreeSet<String> {
    let mut members: BTreeSet<_> = ctx.builtin_methods[pair.methods]
        .iter()
        .map(|id| spelled(&ctx.funcs[id].callable_key))
        .collect();
    members.extend(
        builtin_properties_for_ty(ctx, &pair.native)
            .into_iter()
            .map(|(name, ..)| name),
    );
    traits(ctx, &pair.native, &mut members);
    members
}

fn variant_members(ctx: &SemaContext, pair: &Pair) -> BTreeSet<String> {
    let def: DefId = ctx
        .structs
        .keys()
        .copied()
        .find(|&id| qualified(ctx, id) == pair.variant)
        .unwrap();
    let args = match &pair.native {
        Ty::Dict(key, value) => vec![(**key).clone(), (**value).clone()],
        Ty::Array(item) | Ty::Set(item) => vec![(**item).clone()],
        other => panic!("{other:?} is not a collection"),
    };
    let mut members: BTreeSet<_> = ctx
        .funcs
        .values()
        .filter(|f| f.owner_def == Some(def) && f.vis.is_pub())
        .map(|f| spelled(&f.callable_key))
        .collect();
    let info = &ctx.structs[&def];
    members.extend(
        info.computed_props
            .iter()
            .filter(|p| p.vis.is_pub())
            .map(|p| p.name.clone()),
    );
    traits(ctx, &Ty::Struct { def, args }, &mut members);
    members
}

#[test]
fn a_variant_has_every_member_of_the_native_type() {
    let ctx = library();
    for pair in pairs() {
        let native = native_members(&ctx, &pair);
        let found = native
            .difference(&variant_members(&ctx, &pair))
            .cloned()
            .collect();
        let listed = pair
            .missing
            .iter()
            .map(|(name, reason)| {
                assert!(!reason.is_empty(), "{name}");
                (*name).to_owned()
            })
            .collect();
        assert_reviewed(
            &found,
            &listed,
            &format!("`missing` of {}", pair.variant),
            &format!("add these members of the native type to {}", pair.variant),
        );
        assert!(native.len() > 25, "{}: {native:?}", pair.variant);
    }
}
