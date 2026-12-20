//! Imports are visible throughout a module. When a sibling depends on one,
//! suggest moving it and point to the actual reference in that file.

use std::collections::BTreeMap;
use std::path::Path;

use finch_diagnostics::{FileId, Span};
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
        let mut imports = Vec::new();
        let mut declarations = BTreeMap::new();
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
            if imp.is_test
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
            let keyword = if imp.is_test {
                "@Test import"
            } else {
                "import"
            };
            let declaration = format!("{keyword} {name}");
            let duplicate = uses
                .iter()
                .filter(|site| !here || site.file == span.file)
                .filter_map(|site| declarations.get(&(name.clone(), imp.is_test, site.file)))
                .find(|&&other| other != span);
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
                unused(ctx, span, &declaration, uses);
            }
        }
    }
}

fn unused(ctx: &mut LintContext<'_>, span: Span, declaration: &str, uses: &[Span]) {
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
        format!("move `{declaration}` to `{sibling}`")
    } else {
        format!(
            "move `{declaration}` to `{sibling}` or another of the {} files that use it",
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
