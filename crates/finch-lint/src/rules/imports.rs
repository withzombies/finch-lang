//! Imports are visible throughout a module. When a sibling depends on one,
//! suggest moving it and point to the actual reference in that file.

use std::collections::BTreeMap;
use std::path::Path;

use finch_diagnostics::{FileId, Span};
use finch_syntax::ast::{DeclKind, SourceFile};

use super::LintContext;
use crate::{CheckedModules, LintCode};

pub fn check_modules(
    modules: &CheckedModules,
    asts: &BTreeMap<FileId, &SourceFile>,
    ctx: &mut LintContext<'_>,
) {
    for module in modules.values() {
        let mut ordinary = BTreeMap::new();
        let mut imports = Vec::new();
        let mut declarations = BTreeMap::new();
        for file in module.files.iter().filter_map(|id| asts.get(id)) {
            for decl in &file.decls {
                let DeclKind::Import(imp) = &decl.kind else {
                    continue;
                };
                let name = imp.path.dotted();
                if !imp.is_test {
                    ordinary.entry(name.clone()).or_insert(imp.span);
                }
                declarations
                    .entry((name.clone(), imp.is_test, imp.span.file))
                    .or_insert(imp.span);
                imports.push((name, imp));
            }
        }
        for (name, imp) in imports {
            let span = imp.span;
            let in_test_file = module.test_files.contains(&span.file);
            let marked = ctx
                .source_map
                .snippet(span)
                .is_some_and(|s| s.starts_with('@'));
            if in_test_file && marked {
                if ctx.emit_warning(
                    LintCode::L0013,
                    span,
                    "every import in this file is for tests".to_owned(),
                    "`@Test` is not needed here",
                    format!("write `import {name}`"),
                ) {
                    ctx.fix(LintCode::L0013, span, span, format!("import {name}"));
                }
                continue;
            }
            if imp.is_test
                && !in_test_file
                && let Some(&original) = ordinary.get(&name)
            {
                if ctx.emit_warning_with_candidates(
                    LintCode::L0013,
                    span,
                    &[span],
                    format!("tests can already use `{name}`"),
                    "redundant test-only import",
                    format!("remove `@Test import {name}`"),
                    Some((original, "this import also applies to tests".to_owned())),
                ) {
                    remove_line(ctx, LintCode::L0013, span, &format!("@Test import {name}"));
                }
                continue;
            }
            // Production-only checks never load test-only dependencies.
            let Some(uses) = module.import_uses.get(&name) else {
                continue;
            };
            let here = uses.iter().any(|site| site.file == span.file);
            let keyword = if marked { "@Test import" } else { "import" };
            let declaration = format!("{keyword} {name}");
            let declared = |test, site: &Span| declarations.get(&(name.clone(), test, site.file));
            let duplicate = uses
                .iter()
                .filter(|site| !here || site.file == span.file)
                .filter_map(|site| declared(imp.is_test, site))
                .find(|&&other| other != span)
                .or_else(|| {
                    // Only test files use it, and each has its own import.
                    let only_tests =
                        !here && uses.iter().all(|site| declared(true, site).is_some());
                    uses.first()
                        .filter(|_| only_tests)
                        .and_then(|site| declared(true, site))
                });
            if let Some(&other) = duplicate {
                ctx.emit_warning_with_candidates(
                    LintCode::L0015,
                    span,
                    &[span],
                    format!("redundant import `{declaration}`"),
                    "already available in this module",
                    format!("remove `{declaration}` here"),
                    Some((other, "this import already covers the use".into())),
                );
            } else if !here {
                // A test file writes a plain `import`.
                let to_tests = uses
                    .first()
                    .is_some_and(|site| module.test_files.contains(&site.file));
                let moved = if to_tests {
                    format!("import {name}")
                } else {
                    declaration.clone()
                };
                unused(ctx, span, &declaration, &moved, uses);
            }
        }
    }
}

fn unused(ctx: &mut LintContext<'_>, span: Span, declaration: &str, moved: &str, uses: &[Span]) {
    let Some(&site) = uses.first() else {
        if ctx.emit_warning(
            LintCode::L0015,
            span,
            format!("unused import `{declaration}`"),
            "no references in this module",
            format!("remove `{declaration}`"),
        ) {
            remove_line(ctx, LintCode::L0015, span, declaration);
        }
        return;
    };
    let sibling = ctx
        .source_map
        .get(site.file)
        .and_then(|file| Path::new(file.name()).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("the file that uses it");
    let help = if uses.len() == 1 {
        format!("move `{moved}` to `{sibling}`")
    } else {
        format!(
            "move `{moved}` to `{sibling}` or another of the {} files that use it",
            uses.len()
        )
    };
    ctx.emit_warning_with_candidates(
        LintCode::L0015,
        span,
        &[span],
        format!("`{declaration}` is only used in other files"),
        "unused in this file",
        help,
        Some((site, "this file relies on the import".to_owned())),
    );
}

/// Only a complete, unadorned import on its own line is machine-removable.
/// A sibling reference gets a move suggestion, never a deletion.
fn remove_line(ctx: &mut LintContext<'_>, code: LintCode, span: Span, declaration: &str) {
    let Some(file) = ctx.source_map.get(span.file) else {
        return;
    };
    let source = file.source();
    let Some(prefix) = source.get(..span.start.to_usize()) else {
        return;
    };
    let start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let Some(line) = source[start..].split_inclusive('\n').next() else {
        return;
    };
    if line.trim() != declaration {
        return;
    }
    if let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(start + line.len())) {
        ctx.fix(code, span, Span::from_offsets(span.file, start, end), "");
    }
}
