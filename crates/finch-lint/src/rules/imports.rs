//! L0013 — an ordinary module import is already visible to its inline tests.

use std::collections::BTreeMap;

use finch_diagnostics::FileId;
use finch_sema::TypedPackage;
use finch_syntax::ast::{DeclKind, SourceFile};

use super::LintContext;
use crate::LintCode;

pub fn check_package(
    package: &TypedPackage,
    asts: &BTreeMap<FileId, SourceFile>,
    ctx: &mut LintContext<'_>,
) {
    for module in package.modules.values() {
        let mut ordinary = BTreeMap::new();
        let mut tests = Vec::new();
        for file in module.files.iter().filter_map(|id| asts.get(id)) {
            for decl in &file.decls {
                let DeclKind::Import(imp) = &decl.kind else {
                    continue;
                };
                let name = imp
                    .path
                    .segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if imp.is_test {
                    tests.push((name, imp.span));
                } else {
                    ordinary.entry(name).or_insert(imp.span);
                }
            }
        }
        for (name, span) in tests {
            if let Some(&original) = ordinary.get(&name) {
                ctx.emit_warning_with_candidates(
                    LintCode::L0013,
                    span,
                    &[span],
                    format!("tests can already use `{name}`"),
                    "redundant test-only import",
                    format!("remove `@Test import {name}`"),
                    Some((original, "this import also applies to tests".to_owned())),
                );
            }
        }
    }
}
