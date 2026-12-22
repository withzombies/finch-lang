//! What the checks of the whole public library share. They read the
//! compiler's own tables, so a new type is covered without being named.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;

use finch_sema::{
    DefId, SupportedTarget,
    collect::{DefInfo, DefKind, SemaContext},
    module_loader::STDLIB_MODULES,
};

use super::collect;

pub(super) fn library() -> SemaContext {
    let imports = STDLIB_MODULES
        .iter()
        .map(|(name, _)| format!("import {name}\n"))
        .collect();
    let (_, analysis) = collect::analyze(SupportedTarget::MacOsArm64, imports).unwrap();
    analysis.ctx
}

pub(super) fn qualified(ctx: &SemaContext, id: DefId) -> String {
    let def = &ctx.defs[&id];
    format!("{}.{}", ctx.modules[&def.module_id].name, def.name)
}

/// Every public type that is one of `kinds`, including the compiler's own.
pub(super) fn public_types<'a>(
    ctx: &'a SemaContext,
    kinds: &'a [DefKind],
) -> impl Iterator<Item = &'a DefInfo> {
    collect::public(ctx).filter(|def| kinds.contains(&def.kind))
}

/// A reviewed list has to name exactly the types that a check found.
pub(super) fn assert_reviewed(
    found: &BTreeSet<String>,
    listed: &BTreeSet<String>,
    list: &str,
    remedy: &str,
) {
    let missing: Vec<_> = found.difference(listed).collect();
    assert!(
        missing.is_empty(),
        "{remedy} or add a reason to {list}: {missing:#?}"
    );
    let stale: Vec<_> = listed.difference(found).collect();
    assert!(stale.is_empty(), "remove from {list}: {stale:?}");
}
