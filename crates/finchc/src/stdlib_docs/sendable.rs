//! Which public library types stay on one task.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use finch_sema::{SupportedTarget, Ty, assoc::WhereEnv, collect::DefKind, traits::is_ty_send};

use super::{
    audit::{assert_reviewed, library, public_types, qualified},
    collect,
};

/// The list is the table that readers see, with a reason for every row.
const GUIDE: &str = include_str!("../../../../guide/src/isolation-and-sending.md");

fn listed() -> BTreeSet<String> {
    let (_, section) = GUIDE
        .split_once("## Types that stay on one task\n")
        .unwrap();
    let mut names = BTreeSet::new();
    let rows = section
        .lines()
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .skip(2);
    for row in rows {
        let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
        let [types, reason, instead] = cells[..] else {
            panic!("expected types, a reason and an alternative: {row}");
        };
        assert!(!reason.is_empty() && !instead.is_empty(), "{row}");
        for name in types.split(", ") {
            assert!(
                names.insert(name.replace('`', "")),
                "{name} is listed twice"
            );
        }
    }
    names
}

#[test]
fn public_types_are_sendable_or_have_a_reason() {
    let ctx = library();
    let kinds = [
        DefKind::Struct,
        DefKind::Class,
        DefKind::Enum,
        DefKind::Opaque,
    ];
    let task_local: BTreeSet<_> = public_types(&ctx, &kinds)
        .filter(|def| {
            // `Send` arguments leave only the type's own storage to decide.
            // Every nominal type answers from the same facts.
            let ty = Ty::Struct {
                def: def.id,
                args: vec![],
            };
            !is_ty_send(&ctx, &ty, &WhereEnv::default())
        })
        .map(|def| qualified(&ctx, def.id).replace("prelude.", ""))
        .collect();
    assert_reviewed(
        &task_local,
        &listed(),
        "the guide's table of types that stay on one task",
        "let several tasks use these types",
    );
}

#[test]
fn task_local_types_say_so_in_their_documentation() {
    let modules = collect::load(SupportedTarget::MacOsArm64).unwrap();
    let silent: Vec<_> = listed()
        .into_iter()
        .filter(|name| {
            let (module, name) = name.split_once('.').unwrap_or(("prelude", name));
            !modules[module].items[name]
                .iter()
                .any(|item| item.doc.to_lowercase().contains("task-local"))
        })
        .collect();
    assert!(
        silent.is_empty(),
        "say why these are task-local: {silent:?}"
    );
}
