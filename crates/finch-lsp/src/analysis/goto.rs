//! Semantic symbol resolution, `textDocument/definition`, `textDocument/references`,
//! and `textDocument/documentHighlight` across package files and modules.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId, Span};
use finch_sema::collect::DefKind;
use finch_sema::hir::{HirAssignTarget, HirCondition};
use finch_sema::{
    CallTarget, DefId, HirBlock, HirExpr, HirExprKind, HirFunction, HirPattern, HirPatternKind,
    HirStmt, HirStmtKind, LocalId, ModuleId, Ty,
};
use finch_syntax::ast::{self, DeclKind, ImplItem, TypeExpr, TypeKind};

use crate::analysis::{
    ast_name_span_for_decl, find_enclosing_function, find_innermost_expr, find_local_at_span,
    find_pattern_at_offset, ident_at_offset, in_test_body, iter_module_functions,
    resolve_call_target_def, resolve_module_qualifier, resolve_qualified_def, resolve_visible_type,
    span_contains_inclusive, span_to_location,
};
use crate::position::{span_to_range, utf16_to_byte_pos};
use crate::protocol::{DocumentHighlight, DocumentHighlightKind, Location, Position};
use crate::workspace::AnalysisSnapshot;

/// Canonical semantic identity of a symbol under the cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SymbolTarget {
    Local {
        func_def: DefId,
        local_id: LocalId,
    },
    Def(DefId),
    Field {
        owner_def: DefId,
        field_index: usize,
        field_name: String,
    },
    EnumCase {
        enum_def: DefId,
        tag: u32,
        case_name: String,
    },
    Module(ModuleId),
}

/// Resolves the semantic symbol located at `(uri, pos)`.
pub fn resolve_symbol_at_position(
    snap: &AnalysisSnapshot,
    uri: &str,
    pos: Position,
) -> Option<(SymbolTarget, Span)> {
    let file_id = snap.file_id_for_uri(uri)?;
    let file = snap.source_map.get(file_id)?;
    let offset = utf16_to_byte_pos(file, pos);
    resolve_symbol_at(snap, file_id, offset)
}

/// Resolves the semantic symbol located at `(file_id, offset)`.
pub fn resolve_symbol_at(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    let file = snap.source_map.get(file_id)?;
    let mod_id = snap
        .module_for_file(file_id)
        .unwrap_or(snap.ctx.root_module);

    // 1. Check if cursor is on an AST declaration name itself (struct, class, enum, field, case, func, trait, typealias, module let).
    if let Some(hit) = resolve_on_ast_decl_name(snap, file_id, mod_id, offset) {
        return Some(hit);
    }

    // 2. Check enclosing function body (locals, parameters, patterns, expressions, calls, fields, enum cases).
    if let Some(func) = find_enclosing_function(snap, file_id, offset) {
        // Check parameter name spans first.
        for param in &func.params {
            if param.span.file == file_id
                && span_contains_inclusive(param.span, offset)
                && let Some((ident, id_span)) = ident_at_offset(file, offset)
                && ident == param.int_name
            {
                return Some((
                    SymbolTarget::Local {
                        func_def: func.def_id,
                        local_id: param.local_id,
                    },
                    id_span,
                ));
            }
        }

        // Check innermost HIR expression at offset.
        if let Some((expr, _locals)) = find_innermost_expr(func, file_id, offset)
            && let Some(hit) = resolve_in_hir_expr(snap, file, func, expr, offset)
        {
            return Some(hit);
        }

        // Check patterns (e.g. `let x = ...`, `case .ok(v):`, `for item in ...`).
        if let Some(pat) = find_pattern_at_offset(func, file_id, offset) {
            match &pat.kind {
                HirPatternKind::Binding(local_id) => {
                    return Some((
                        SymbolTarget::Local {
                            func_def: func.def_id,
                            local_id: *local_id,
                        },
                        pat.span,
                    ));
                }
                HirPatternKind::EnumCase {
                    enum_def,
                    tag,
                    case_name,
                    ..
                } => {
                    return Some((
                        SymbolTarget::EnumCase {
                            enum_def: *enum_def,
                            tag: *tag,
                            case_name: case_name.clone(),
                        },
                        pat.span,
                    ));
                }
                _ => {}
            }
        }

        // Check assignment targets (`x = ...`, `obj.field = ...`).
        if let Some(body) = &func.body
            && let Some(hit) = resolve_in_assign_targets(snap, file, func, body, offset)
        {
            return Some(hit);
        }

        // Check local declaration spans (e.g. `let x = ...`, `par let a = ...`, `guard let u = ...`).
        if let Some(local) = find_local_at_span(func, file_id, offset)
            && let Some((ident, id_span)) = ident_at_offset(file, offset)
            && ident == local.name
        {
            return Some((
                SymbolTarget::Local {
                    func_def: func.def_id,
                    local_id: local.id,
                },
                id_span,
            ));
        }
    }

    // 3. Check module `let` initializer expressions.
    if let Some(hir_mod) = snap.hir_modules.get(&mod_id) {
        for ml in &hir_mod.module_lets {
            if ml.span.file == file_id
                && span_contains_inclusive(ml.span, offset)
                && let Some((ident, id_span)) = ident_at_offset(file, offset)
                && ident == ml.name
            {
                return Some((SymbolTarget::Def(ml.def_id), id_span));
            }
        }
    }

    // 4. Check AST type references, imports, and qualified paths (`mod.Type`, `Type`, `Trait`).
    if let Some(hit) = resolve_in_ast_paths(snap, file_id, mod_id, offset) {
        return Some(hit);
    }

    // 5. Fallback: resolve identifier at cursor against visible module defs / imports / prelude.
    let (ident, id_span) = ident_at_offset(file, offset)?;
    let in_test = in_test_body(snap, file_id, offset);
    // Check if preceded by `qualifier.`
    if let Some(qualifier) = preceding_qualifier(file.source(), id_span.start.to_usize()) {
        if let Some(def_id) = resolve_qualified_def(&snap.ctx, mod_id, &qualifier, &ident, in_test)
        {
            return Some((SymbolTarget::Def(def_id), id_span));
        }
        if let Some(type_def) = resolve_visible_type(&snap.ctx, mod_id, &qualifier, in_test) {
            if let Some(enum_info) = snap.ctx.enums.get(&type_def)
                && let Some(case) = enum_info.cases.iter().find(|c| c.name == ident)
            {
                return Some((
                    SymbolTarget::EnumCase {
                        enum_def: type_def,
                        tag: case.tag,
                        case_name: case.name.clone(),
                    },
                    id_span,
                ));
            }
            if let Some(methods) = snap.ctx.inherent_methods.get(&type_def) {
                for &m_id in methods {
                    if snap.ctx.funcs.get(&m_id).is_some_and(|f| f.name == ident) {
                        return Some((SymbolTarget::Def(m_id), id_span));
                    }
                }
            }
        }
    }

    if let Some(def_id) = resolve_visible_type(&snap.ctx, mod_id, &ident, in_test) {
        return Some((SymbolTarget::Def(def_id), id_span));
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        if let Some(&def_id) = scope.values.get(&ident) {
            return Some((SymbolTarget::Def(def_id), id_span));
        }
        if let Some(ids) = scope.funcs_by_base.get(&ident)
            && let Some(&def_id) = ids.first()
        {
            return Some((SymbolTarget::Def(def_id), id_span));
        }
    }
    if let Some(prelude) = snap.ctx.modules.get(&ModuleId::PRELUDE)
        && let Some(ids) = prelude.funcs_by_base.get(&ident)
        && let Some(&def_id) = ids.first()
    {
        return Some((SymbolTarget::Def(def_id), id_span));
    }
    if let Some(target_mod) = resolve_module_qualifier(&snap.ctx, mod_id, &ident, in_test) {
        return Some((SymbolTarget::Module(target_mod), id_span));
    }

    None
}

/// Computes `textDocument/definition` for `(uri, pos)`.
pub fn goto_definition(snap: &AnalysisSnapshot, uri: &str, pos: Position) -> Option<Location> {
    let (target, _) = resolve_symbol_at_position(snap, uri, pos)?;
    definition_location(snap, &target)
}

/// Returns the declaration [`Location`] for a [`SymbolTarget`].
pub fn definition_location(snap: &AnalysisSnapshot, target: &SymbolTarget) -> Option<Location> {
    match target {
        SymbolTarget::Local { func_def, local_id } => {
            let local = find_local_decl_in_package(snap, *func_def, *local_id)?;
            span_to_location(snap, local.span)
        }
        SymbolTarget::Def(def_id) => {
            if let Some(loc) = snap.external_def_locations.get(def_id) {
                return Some(loc.clone());
            }
            let info = snap.ctx.defs.get(def_id)?;
            if info.span.is_dummy() {
                return None;
            }
            // Guard against synthetic zero-width external/prelude spans never mapping to byte 0 of FileId(0).
            if info.span.is_empty()
                && info.span.start.raw() == 0
                && ast_name_span_for_decl(snap, info.span).is_none()
                && (info.module_id == ModuleId::PRELUDE
                    || !snap.file_to_module.values().any(|&m| m == info.module_id))
            {
                return None;
            }
            let span = ast_name_span_for_decl(snap, info.span).unwrap_or(info.span);
            span_to_location(snap, span)
        }
        SymbolTarget::Field {
            owner_def,
            field_index,
            ..
        } => {
            let field_span = if let Some(st) = snap.ctx.structs.get(owner_def) {
                st.fields.get(*field_index).map(|f| f.span)
            } else if let Some(cl) = snap.ctx.classes.get(owner_def) {
                cl.fields.get(*field_index).map(|f| f.span)
            } else {
                None
            }?;
            let span = ast_name_span_for_decl(snap, field_span).unwrap_or(field_span);
            span_to_location(snap, span)
        }
        SymbolTarget::EnumCase { enum_def, tag, .. } => {
            let en = snap.ctx.enums.get(enum_def)?;
            let case = en.cases.iter().find(|c| c.tag == *tag)?;
            let span = ast_name_span_for_decl(snap, case.span).unwrap_or(case.span);
            span_to_location(snap, span)
        }
        SymbolTarget::Module(mod_id) => {
            if let Some(loc) = snap.external_module_locations.get(mod_id) {
                return Some(loc.clone());
            }
            // Jump to the first file belonging to `mod_id`.
            let mut file_ids: Vec<FileId> = snap
                .file_to_module
                .iter()
                .filter_map(|(&fid, &mid)| if mid == *mod_id { Some(fid) } else { None })
                .collect();
            file_ids.sort();
            let first = *file_ids.first()?;
            span_to_location(snap, Span::from_offsets(first, 0, 0))
        }
    }
}

/// Computes `textDocument/references` across all files in the package.
pub fn find_references(
    snap: &AnalysisSnapshot,
    uri: &str,
    pos: Position,
    include_declaration: bool,
) -> Vec<Location> {
    let Some((target, _)) = resolve_symbol_at_position(snap, uri, pos) else {
        return Vec::new();
    };
    let mut locations = references_to(snap, &target, include_declaration);
    dedup_and_sort_locations(&mut locations);
    locations
}

pub(crate) fn references_to(
    snap: &AnalysisSnapshot,
    target: &SymbolTarget,
    include_declaration: bool,
) -> Vec<Location> {
    collect_target_occurrences(snap, target, include_declaration)
        .into_iter()
        .filter_map(|(span, _)| span_to_location(snap, span))
        .collect()
}

/// Computes `textDocument/documentHighlight` for `(uri, pos)` within `uri`.
pub fn document_highlights(
    snap: &AnalysisSnapshot,
    uri: &str,
    pos: Position,
) -> Vec<DocumentHighlight> {
    let Some(file_id) = snap.file_id_for_uri(uri) else {
        return Vec::new();
    };
    let Some(file) = snap.source_map.get(file_id) else {
        return Vec::new();
    };
    let Some((target, _)) = resolve_symbol_at_position(snap, uri, pos) else {
        return Vec::new();
    };

    let hits = collect_target_occurrences(snap, &target, true);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (span, kind) in hits {
        if span.file != file_id || span.is_dummy() {
            continue;
        }
        let range = span_to_range(file, span);
        if seen.insert((range.start, range.end)) {
            out.push(DocumentHighlight {
                range,
                kind: Some(kind as u8),
            });
        }
    }
    out.sort_by_key(|h| (h.range.start, h.range.end));
    out
}

// ---------------------------------------------------------------------------
// Internal Resolution Helpers
// ---------------------------------------------------------------------------

fn resolve_on_ast_decl_name(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    mod_id: ModuleId,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    let ast_file = snap.ast_files.get(&file_id)?;
    for decl in &ast_file.decls {
        match &decl.kind {
            DeclKind::Struct(s) => {
                if span_contains_inclusive(s.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, s.span, decl.span, DefKind::Struct)
                {
                    return Some((SymbolTarget::Def(def_id), s.name.span));
                }
                for (idx, field) in s.fields.iter().enumerate() {
                    if span_contains_inclusive(field.name.span, offset)
                        && let Some(owner_def) =
                            find_def_by_span_and_kind(snap, s.span, decl.span, DefKind::Struct)
                    {
                        return Some((
                            SymbolTarget::Field {
                                owner_def,
                                field_index: idx,
                                field_name: field.name.name.clone(),
                            },
                            field.name.span,
                        ));
                    }
                }
                for prop in &s.computed_props {
                    if span_contains_inclusive(prop.name.span, offset)
                        && let Some(def_id) = find_def_by_span_and_kind(
                            snap,
                            prop.span,
                            prop.span,
                            DefKind::ComputedProp,
                        )
                    {
                        return Some((SymbolTarget::Def(def_id), prop.name.span));
                    }
                }
            }
            DeclKind::Class(c) => {
                if span_contains_inclusive(c.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, c.span, decl.span, DefKind::Class)
                {
                    return Some((SymbolTarget::Def(def_id), c.name.span));
                }
                for (idx, field) in c.fields.iter().enumerate() {
                    if span_contains_inclusive(field.name.span, offset)
                        && let Some(owner_def) =
                            find_def_by_span_and_kind(snap, c.span, decl.span, DefKind::Class)
                    {
                        return Some((
                            SymbolTarget::Field {
                                owner_def,
                                field_index: idx,
                                field_name: field.name.name.clone(),
                            },
                            field.name.span,
                        ));
                    }
                }
                for prop in &c.computed_props {
                    if span_contains_inclusive(prop.name.span, offset)
                        && let Some(def_id) = find_def_by_span_and_kind(
                            snap,
                            prop.span,
                            prop.span,
                            DefKind::ComputedProp,
                        )
                    {
                        return Some((SymbolTarget::Def(def_id), prop.name.span));
                    }
                }
            }
            DeclKind::Enum(e) => {
                if span_contains_inclusive(e.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, e.span, decl.span, DefKind::Enum)
                {
                    return Some((SymbolTarget::Def(def_id), e.name.span));
                }
                for (idx, case) in e.cases.iter().enumerate() {
                    if span_contains_inclusive(case.name.span, offset)
                        && let Some(enum_def) =
                            find_def_by_span_and_kind(snap, e.span, decl.span, DefKind::Enum)
                    {
                        return Some((
                            SymbolTarget::EnumCase {
                                enum_def,
                                tag: idx as u32,
                                case_name: case.name.name.clone(),
                            },
                            case.name.span,
                        ));
                    }
                }
            }
            DeclKind::Trait(t) => {
                if span_contains_inclusive(t.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, t.span, decl.span, DefKind::Trait)
                {
                    return Some((SymbolTarget::Def(def_id), t.name.span));
                }
                for m in &t.methods {
                    if span_contains_inclusive(m.name.span, offset)
                        && let Some(def_id) =
                            find_def_by_span_and_kind(snap, m.span, m.span, DefKind::TraitMethod)
                    {
                        return Some((SymbolTarget::Def(def_id), m.name.span));
                    }
                }
            }
            DeclKind::Impl(imp) => {
                for item in &imp.items {
                    if let ImplItem::Method(m) = item
                        && span_contains_inclusive(m.name.span, offset)
                        && let Some(def_id) = find_func_def_by_span(snap, m.span, m.span)
                    {
                        return Some((SymbolTarget::Def(def_id), m.name.span));
                    }
                }
            }
            DeclKind::Func(f) => {
                if span_contains_inclusive(f.name.span, offset)
                    && let Some(def_id) = find_func_def_by_span(snap, f.span, decl.span)
                {
                    return Some((SymbolTarget::Def(def_id), f.name.span));
                }
            }
            DeclKind::TypeAlias(ta) => {
                if span_contains_inclusive(ta.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, ta.span, decl.span, DefKind::TypeAlias)
                {
                    return Some((SymbolTarget::Def(def_id), ta.name.span));
                }
            }
            DeclKind::ModuleLet(ml) => {
                if span_contains_inclusive(ml.name.span, offset)
                    && let Some(def_id) =
                        find_def_by_span_and_kind(snap, ml.span, decl.span, DefKind::ModuleLet)
                {
                    return Some((SymbolTarget::Def(def_id), ml.name.span));
                }
            }
            DeclKind::Import(imp) => {
                if span_contains_inclusive(imp.path.span, offset) {
                    let mod_name = imp
                        .path
                        .segments
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if let Some(target_mod) =
                        resolve_module_qualifier(&snap.ctx, mod_id, &mod_name, imp.is_test)
                    {
                        return Some((SymbolTarget::Module(target_mod), imp.path.span));
                    }
                }
            }
            DeclKind::Error => {}
        }
    }
    None
}

fn resolve_in_hir_expr(
    snap: &AnalysisSnapshot,
    file: &finch_diagnostics::SourceFile,
    func: &HirFunction,
    expr: &HirExpr,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    match &expr.kind {
        HirExprKind::Local(local_id)
        | HirExprKind::Move {
            local: local_id, ..
        } => Some((
            SymbolTarget::Local {
                func_def: func.def_id,
                local_id: *local_id,
            },
            expr.span,
        )),
        HirExprKind::ModuleLet(def_id) => Some((SymbolTarget::Def(*def_id), expr.span)),
        HirExprKind::FuncRef { def_id, .. } => Some((SymbolTarget::Def(*def_id), expr.span)),
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            field_name,
            ..
        } => {
            let owner_def = receiver.ty.nominal_def()?;
            if snap.ctx.structs.contains_key(&owner_def)
                || snap.ctx.classes.contains_key(&owner_def)
            {
                let span = ident_at_offset(file, offset)
                    .map(|(_, s)| s)
                    .unwrap_or(expr.span);
                return Some((
                    SymbolTarget::Field {
                        owner_def,
                        field_index: *field_index,
                        field_name: field_name.clone(),
                    },
                    span,
                ));
            }
            None
        }
        HirExprKind::ComputedPropAccess { prop_def, .. } => {
            let span = ident_at_offset(file, offset)
                .map(|(_, s)| s)
                .unwrap_or(expr.span);
            Some((SymbolTarget::Def(*prop_def), span))
        }
        HirExprKind::EnumUnit { enum_def, tag } => {
            let case_name = snap
                .ctx
                .enums
                .get(enum_def)
                .and_then(|e| e.cases.iter().find(|c| c.tag == *tag))
                .map(|c| c.name.clone())
                .unwrap_or_default();
            Some((
                SymbolTarget::EnumCase {
                    enum_def: *enum_def,
                    tag: *tag,
                    case_name,
                },
                expr.span,
            ))
        }
        HirExprKind::Call { target, .. } => {
            let span = ident_at_offset(file, offset)
                .map(|(_, s)| s)
                .unwrap_or(expr.span);
            match target {
                CallTarget::StructInit { struct_def, .. }
                | CallTarget::StructCopy { struct_def, .. } => {
                    // If cursor is on an argument label matching a field name, resolve to that field!
                    if let Some((ident, id_span)) = ident_at_offset(file, offset)
                        && let Some(st) = snap.ctx.structs.get(struct_def)
                        && let Some((idx, f)) =
                            st.fields.iter().enumerate().find(|(_, f)| f.name == ident)
                    {
                        // Only treat as field label if followed by `:`!
                        if followed_by_colon(file.source(), id_span.end.to_usize()) {
                            return Some((
                                SymbolTarget::Field {
                                    owner_def: *struct_def,
                                    field_index: idx,
                                    field_name: f.name.clone(),
                                },
                                id_span,
                            ));
                        }
                    }
                    Some((SymbolTarget::Def(*struct_def), span))
                }
                CallTarget::ClassInit { class_def, .. } => {
                    if let Some((ident, id_span)) = ident_at_offset(file, offset)
                        && let Some(cl) = snap.ctx.classes.get(class_def)
                        && let Some((idx, f)) =
                            cl.fields.iter().enumerate().find(|(_, f)| f.name == ident)
                        && followed_by_colon(file.source(), id_span.end.to_usize())
                    {
                        return Some((
                            SymbolTarget::Field {
                                owner_def: *class_def,
                                field_index: idx,
                                field_name: f.name.clone(),
                            },
                            id_span,
                        ));
                    }
                    Some((SymbolTarget::Def(*class_def), span))
                }
                CallTarget::EnumVariant { enum_def, tag } => {
                    let case_name = snap
                        .ctx
                        .enums
                        .get(enum_def)
                        .and_then(|e| e.cases.iter().find(|c| c.tag == *tag))
                        .map(|c| c.name.clone())
                        .unwrap_or_default();
                    Some((
                        SymbolTarget::EnumCase {
                            enum_def: *enum_def,
                            tag: *tag,
                            case_name,
                        },
                        span,
                    ))
                }
                other => {
                    let def_id = resolve_call_target_def(&snap.ctx, other)?;
                    // In qualified calls like `stats.weightedSum(...)` or `stats.Accumulator.new(...)`,
                    // resolve the specific segment under the cursor (`stats` -> module, `Accumulator` -> type,
                    // `new`/`weightedSum` -> function/method).
                    if let Some((ident, id_span)) = ident_at_offset(file, offset)
                        && let Some(sig) = snap.ctx.funcs.get(&def_id)
                        && ident != sig.name
                    {
                        if let Some(owner_def) = sig.owner_def
                            && snap.ctx.def_name(owner_def) == ident
                        {
                            return Some((SymbolTarget::Def(owner_def), id_span));
                        }
                        let cur_mod = snap
                            .module_for_file(file.id())
                            .unwrap_or(snap.ctx.root_module);
                        if let Some(target_mod) = resolve_module_qualifier(
                            &snap.ctx,
                            cur_mod,
                            &ident,
                            in_test_body(snap, file.id(), offset),
                        ) {
                            return Some((SymbolTarget::Module(target_mod), id_span));
                        }
                    }
                    Some((SymbolTarget::Def(def_id), span))
                }
            }
        }
        _ => None,
    }
}

fn resolve_in_assign_targets(
    snap: &AnalysisSnapshot,
    file: &finch_diagnostics::SourceFile,
    func: &HirFunction,
    block: &HirBlock,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    for stmt in &block.stmts {
        if stmt.span.file != file.id() || !span_contains_inclusive(stmt.span, offset) {
            continue;
        }
        match &stmt.kind {
            HirStmtKind::Assign { target, .. } => {
                if let Some(hit) = resolve_assign_target(snap, file, func, target, offset) {
                    return Some(hit);
                }
            }
            HirStmtKind::Guard { else_body, .. }
            | HirStmtKind::While {
                body: else_body, ..
            }
            | HirStmtKind::For {
                body: else_body, ..
            } => {
                if let Some(hit) = resolve_in_assign_targets(snap, file, func, else_body, offset) {
                    return Some(hit);
                }
            }
            _ => {}
        }
    }
    None
}

fn resolve_assign_target(
    snap: &AnalysisSnapshot,
    file: &finch_diagnostics::SourceFile,
    func: &HirFunction,
    target: &HirAssignTarget,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    match target {
        HirAssignTarget::Local(local_id) => {
            let (ident, id_span) = ident_at_offset(file, offset)?;
            if func
                .locals
                .iter()
                .any(|l| l.id == *local_id && l.name == ident)
            {
                return Some((
                    SymbolTarget::Local {
                        func_def: func.def_id,
                        local_id: *local_id,
                    },
                    id_span,
                ));
            }
            None
        }
        HirAssignTarget::Field {
            receiver,
            field_index,
            field_name,
            ..
        } => {
            let (ident, id_span) = ident_at_offset(file, offset)?;
            if ident == *field_name {
                let owner_def = receiver.ty.nominal_def()?;
                if snap.ctx.structs.contains_key(&owner_def)
                    || snap.ctx.classes.contains_key(&owner_def)
                {
                    return Some((
                        SymbolTarget::Field {
                            owner_def,
                            field_index: *field_index,
                            field_name: field_name.clone(),
                        },
                        id_span,
                    ));
                }
            }
            None
        }
        HirAssignTarget::Tuple(elems) => elems
            .iter()
            .find_map(|e| resolve_assign_target(snap, file, func, e, offset)),
        HirAssignTarget::Index { .. } | HirAssignTarget::Wildcard => None,
    }
}

fn resolve_in_ast_paths(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    mod_id: ModuleId,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    let ast_file = snap.ast_files.get(&file_id)?;
    for decl in &ast_file.decls {
        if !span_contains_inclusive(decl.span, offset) {
            continue;
        }
        match &decl.kind {
            DeclKind::Func(f) => {
                if let Some(hit) = resolve_in_func_decl_types(snap, mod_id, f, offset) {
                    return Some(hit);
                }
            }
            DeclKind::Struct(s) => {
                for path in &s.synthesized_traits {
                    if let Some(hit) = resolve_ast_path(snap, mod_id, path, offset) {
                        return Some(hit);
                    }
                }
                for f in &s.fields {
                    if let Some(hit) = resolve_in_type_expr(snap, mod_id, &f.ty, offset) {
                        return Some(hit);
                    }
                }
                for p in &s.computed_props {
                    if let Some(hit) = resolve_in_type_expr(snap, mod_id, &p.ty, offset) {
                        return Some(hit);
                    }
                }
            }
            DeclKind::Class(c) => {
                for path in &c.synthesized_traits {
                    if let Some(hit) = resolve_ast_path(snap, mod_id, path, offset) {
                        return Some(hit);
                    }
                }
                for f in &c.fields {
                    if let Some(hit) = resolve_in_type_expr(snap, mod_id, &f.ty, offset) {
                        return Some(hit);
                    }
                }
                for p in &c.computed_props {
                    if let Some(hit) = resolve_in_type_expr(snap, mod_id, &p.ty, offset) {
                        return Some(hit);
                    }
                }
            }
            DeclKind::Enum(e) => {
                for path in &e.synthesized_traits {
                    if let Some(hit) = resolve_ast_path(snap, mod_id, path, offset) {
                        return Some(hit);
                    }
                }
                for case in &e.cases {
                    for ty in &case.payload {
                        if let Some(hit) = resolve_in_type_expr(snap, mod_id, ty, offset) {
                            return Some(hit);
                        }
                    }
                }
            }
            DeclKind::Trait(t) => {
                for st in &t.supertraits {
                    if let Some(hit) = resolve_ast_path(snap, mod_id, &st.path, offset) {
                        return Some(hit);
                    }
                }
                for m in &t.methods {
                    if let Some(hit) = resolve_in_func_decl_types(snap, mod_id, m, offset) {
                        return Some(hit);
                    }
                }
            }
            DeclKind::Impl(imp) => {
                if let Some(tr) = &imp.trait_ref
                    && let Some(hit) = resolve_ast_path(snap, mod_id, &tr.path, offset)
                {
                    return Some(hit);
                }
                if let Some(hit) = resolve_in_type_expr(snap, mod_id, &imp.target_ty, offset) {
                    return Some(hit);
                }
                for item in &imp.items {
                    match item {
                        ImplItem::Method(m) => {
                            if let Some(hit) = resolve_in_func_decl_types(snap, mod_id, m, offset) {
                                return Some(hit);
                            }
                        }
                        ImplItem::Init(init) => {
                            for p in &init.params {
                                if let Some(hit) = resolve_in_type_expr(snap, mod_id, &p.ty, offset)
                                {
                                    return Some(hit);
                                }
                            }
                        }
                    }
                }
            }
            DeclKind::TypeAlias(ta) => {
                if let Some(hit) = resolve_in_type_expr(snap, mod_id, &ta.target, offset) {
                    return Some(hit);
                }
            }
            DeclKind::ModuleLet(ml) => {
                if let Some(ty) = &ml.ty
                    && let Some(hit) = resolve_in_type_expr(snap, mod_id, ty, offset)
                {
                    return Some(hit);
                }
            }
            DeclKind::Import(_) | DeclKind::Error => {}
        }
    }
    None
}

fn resolve_in_func_decl_types(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    f: &ast::FuncDecl,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    for gp in &f.generics {
        for b in &gp.bounds {
            if let Some(hit) = resolve_ast_path(snap, mod_id, &b.path, offset) {
                return Some(hit);
            }
        }
    }
    for p in &f.params {
        if let Some(hit) = resolve_in_type_expr(snap, mod_id, &p.ty, offset) {
            return Some(hit);
        }
    }
    if let Some(ret) = &f.ret_ty
        && let Some(hit) = resolve_in_type_expr(snap, mod_id, ret, offset)
    {
        return Some(hit);
    }
    None
}

fn resolve_in_type_expr(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    ty: &TypeExpr,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    if !span_contains_inclusive(ty.span, offset) {
        return None;
    }
    match &ty.kind {
        TypeKind::Path { segments } => {
            for seg in segments {
                for a in &seg.args {
                    if let Some(hit) = resolve_in_type_expr(snap, mod_id, a, offset) {
                        return Some(hit);
                    }
                }
            }
            match segments.as_slice() {
                [single] if span_contains_inclusive(single.name.span, offset) => {
                    let def_id = resolve_visible_type(
                        &snap.ctx,
                        mod_id,
                        &single.name.name,
                        in_test_body(snap, single.name.span.file, single.name.span.start),
                    )?;
                    Some((SymbolTarget::Def(def_id), single.name.span))
                }
                [qual, member] => {
                    if span_contains_inclusive(qual.name.span, offset)
                        && let Some(target_mod) = resolve_module_qualifier(
                            &snap.ctx,
                            mod_id,
                            &qual.name.name,
                            in_test_body(snap, qual.name.span.file, qual.name.span.start),
                        )
                    {
                        return Some((SymbolTarget::Module(target_mod), qual.name.span));
                    }
                    if span_contains_inclusive(member.name.span, offset) {
                        let def_id = resolve_qualified_def(
                            &snap.ctx,
                            mod_id,
                            &qual.name.name,
                            &member.name.name,
                            in_test_body(snap, member.name.span.file, member.name.span.start),
                        )?;
                        return Some((SymbolTarget::Def(def_id), member.name.span));
                    }
                    None
                }
                _ => None,
            }
        }
        TypeKind::Optional(inner) | TypeKind::Array(inner) => {
            resolve_in_type_expr(snap, mod_id, inner, offset)
        }
        TypeKind::Dict { key, value } => resolve_in_type_expr(snap, mod_id, key, offset)
            .or_else(|| resolve_in_type_expr(snap, mod_id, value, offset)),
        TypeKind::Tuple(elems) => elems
            .iter()
            .find_map(|e| resolve_in_type_expr(snap, mod_id, &e.ty, offset)),
        TypeKind::Func { params, ret } => params
            .iter()
            .find_map(|p| resolve_in_type_expr(snap, mod_id, p, offset))
            .or_else(|| resolve_in_type_expr(snap, mod_id, ret, offset)),
        TypeKind::Existential(bounds) => bounds
            .iter()
            .find_map(|b| resolve_ast_path(snap, mod_id, &b.path, offset)),
        TypeKind::Error => None,
    }
}

fn resolve_ast_path(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    path: &ast::Path,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    if !span_contains_inclusive(path.span, offset) {
        return None;
    }
    match path.segments.as_slice() {
        [single] => {
            let def_id = resolve_visible_type(
                &snap.ctx,
                mod_id,
                &single.name,
                in_test_body(snap, single.span.file, single.span.start),
            )?;
            Some((SymbolTarget::Def(def_id), single.span))
        }
        [qual, member] => {
            if span_contains_inclusive(qual.span, offset)
                && let Some(target_mod) = resolve_module_qualifier(
                    &snap.ctx,
                    mod_id,
                    &qual.name,
                    in_test_body(snap, qual.span.file, qual.span.start),
                )
            {
                return Some((SymbolTarget::Module(target_mod), qual.span));
            }
            let def_id = resolve_qualified_def(
                &snap.ctx,
                mod_id,
                &qual.name,
                &member.name,
                in_test_body(snap, member.span.file, member.span.start),
            )?;
            Some((SymbolTarget::Def(def_id), member.span))
        }
        _ => None,
    }
}

fn find_def_by_span_and_kind(
    snap: &AnalysisSnapshot,
    primary: Span,
    fallback: Span,
    expected: DefKind,
) -> Option<DefId> {
    for (&def_id, info) in &snap.ctx.defs {
        if info.kind == expected && (info.span == primary || info.span == fallback) {
            return Some(def_id);
        }
    }
    None
}

fn find_func_def_by_span(snap: &AnalysisSnapshot, primary: Span, fallback: Span) -> Option<DefId> {
    for (&def_id, info) in &snap.ctx.defs {
        if matches!(
            info.kind,
            DefKind::FreeFunc
                | DefKind::InherentMethod
                | DefKind::StaticMethod
                | DefKind::TraitMethod
                | DefKind::TraitImplMethod
        ) && (info.span == primary || info.span == fallback)
        {
            return Some(def_id);
        }
    }
    None
}

fn find_local_decl_in_package(
    snap: &AnalysisSnapshot,
    func_def: DefId,
    local_id: LocalId,
) -> Option<&finch_sema::HirLocal> {
    for hir_mod in snap.hir_modules.values() {
        for f in iter_module_functions(hir_mod) {
            if f.def_id == func_def {
                if let Some(l) = f.locals.iter().find(|l| l.id == local_id) {
                    return Some(l);
                }
                if let Some(body) = &f.body
                    && let Some(l) = find_closure_local_by_id_in_block(body, local_id)
                {
                    return Some(l);
                }
            }
        }
    }
    None
}

fn find_closure_local_by_id_in_block(
    block: &HirBlock,
    local_id: LocalId,
) -> Option<&finch_sema::HirLocal> {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e)
            | HirStmtKind::Assign { value: e, .. } => {
                if let Some(l) = find_closure_local_by_id_in_expr(e, local_id) {
                    return Some(l);
                }
            }
            HirStmtKind::Guard { else_body, .. }
            | HirStmtKind::While {
                body: else_body, ..
            } => {
                if let Some(l) = find_closure_local_by_id_in_block(else_body, local_id) {
                    return Some(l);
                }
            }
            HirStmtKind::For { iterable, body, .. } => {
                if let Some(l) = find_closure_local_by_id_in_expr(iterable, local_id)
                    .or_else(|| find_closure_local_by_id_in_block(body, local_id))
                {
                    return Some(l);
                }
            }
            _ => {}
        }
    }
    block
        .tail_expr
        .as_deref()
        .and_then(|e| find_closure_local_by_id_in_expr(e, local_id))
}

fn find_closure_local_by_id_in_expr(
    expr: &HirExpr,
    local_id: LocalId,
) -> Option<&finch_sema::HirLocal> {
    match &expr.kind {
        HirExprKind::Closure { locals, body, .. } => locals
            .iter()
            .find(|l| l.id == local_id)
            .or_else(|| find_closure_local_by_id_in_block(body, local_id)),
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => callee
            .as_deref()
            .and_then(|c| find_closure_local_by_id_in_expr(c, local_id))
            .or_else(|| {
                receiver
                    .as_deref()
                    .and_then(|r| find_closure_local_by_id_in_expr(r, local_id))
            })
            .or_else(|| {
                args.iter()
                    .find_map(|a| find_closure_local_by_id_in_expr(a, local_id))
            }),
        HirExprKind::Block(b) => find_closure_local_by_id_in_block(b, local_id),
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => find_closure_local_by_id_in_block(then_branch, local_id).or_else(|| {
            else_branch
                .as_deref()
                .and_then(|e| find_closure_local_by_id_in_expr(e, local_id))
        }),
        HirExprKind::Match { subject, arms } => find_closure_local_by_id_in_expr(subject, local_id)
            .or_else(|| {
                arms.iter()
                    .find_map(|arm| find_closure_local_by_id_in_expr(&arm.body, local_id))
            }),
        _ => None,
    }
}

fn preceding_qualifier(src: &str, ident_start: usize) -> Option<String> {
    let prefix = src.get(..ident_start)?.trim_end();
    let before_dot = prefix.strip_suffix('.')?.trim_end();
    let bytes = before_dot.as_bytes();
    let mut start = bytes.len();
    while start > 0 && crate::analysis::is_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    let qual = before_dot.get(start..)?;
    if qual.is_empty() {
        None
    } else {
        Some(qual.to_string())
    }
}

fn followed_by_colon(src: &str, ident_end: usize) -> bool {
    src.get(ident_end..)
        .map(|rest| rest.trim_start().starts_with(':'))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Reference & Highlight Collection
// ---------------------------------------------------------------------------

fn collect_target_occurrences(
    snap: &AnalysisSnapshot,
    target: &SymbolTarget,
    include_declaration: bool,
) -> Vec<(Span, DocumentHighlightKind)> {
    let mut out = Vec::new();

    if include_declaration && let Some(decl_span) = declaration_span_for_target(snap, target) {
        out.push((decl_span, DocumentHighlightKind::Write));
    }

    match target {
        SymbolTarget::Local { func_def, local_id } => {
            let local_name =
                find_local_decl_in_package(snap, *func_def, *local_id).map(|l| l.name.as_str());
            let ctx = LocalRefCollector {
                snap,
                local_id: *local_id,
                local_name,
                include_declaration,
            };
            for hir_mod in snap.hir_modules.values() {
                for f in iter_module_functions(hir_mod) {
                    if f.def_id == *func_def
                        && let Some(body) = &f.body
                    {
                        collect_local_refs_in_block(&ctx, body, &mut out);
                    }
                }
            }
        }
        SymbolTarget::Def(def_id) => {
            // 1. Collect all HIR usages across all modules.
            for hir_mod in snap.hir_modules.values() {
                for f in iter_module_functions(hir_mod) {
                    if let Some(body) = &f.body {
                        collect_def_refs_in_block(snap, body, *def_id, &mut out);
                    }
                }
                for ml in &hir_mod.module_lets {
                    collect_def_refs_in_expr(snap, &ml.init, *def_id, &mut out);
                }
            }
            // 2. Collect all AST type/trait path references across all files.
            for (&file_id, ast_file) in &snap.ast_files {
                let mod_id = snap
                    .module_for_file(file_id)
                    .unwrap_or(snap.ctx.root_module);
                collect_ast_type_refs(snap, ast_file, mod_id, *def_id, &mut out);
            }
        }
        SymbolTarget::Field {
            owner_def,
            field_index,
            field_name,
        } => {
            for hir_mod in snap.hir_modules.values() {
                for f in iter_module_functions(hir_mod) {
                    if let Some(body) = &f.body {
                        collect_field_refs_in_block(
                            snap,
                            body,
                            *owner_def,
                            *field_index,
                            field_name,
                            &mut out,
                        );
                    }
                }
                for ml in &hir_mod.module_lets {
                    collect_field_refs_in_expr(
                        snap,
                        &ml.init,
                        *owner_def,
                        *field_index,
                        field_name,
                        &mut out,
                    );
                }
            }
        }
        SymbolTarget::EnumCase {
            enum_def,
            tag,
            case_name,
        } => {
            for hir_mod in snap.hir_modules.values() {
                for f in iter_module_functions(hir_mod) {
                    if let Some(body) = &f.body {
                        collect_enum_case_refs_in_block(
                            snap, body, *enum_def, *tag, case_name, &mut out,
                        );
                    }
                }
                for ml in &hir_mod.module_lets {
                    collect_enum_case_refs_in_expr(
                        snap, &ml.init, *enum_def, *tag, case_name, &mut out,
                    );
                }
            }
        }
        SymbolTarget::Module(target_mod) => {
            for (&file_id, ast_file) in &snap.ast_files {
                let mod_id = snap
                    .module_for_file(file_id)
                    .unwrap_or(snap.ctx.root_module);
                for decl in &ast_file.decls {
                    if let DeclKind::Import(imp) = &decl.kind {
                        let name = imp
                            .path
                            .segments
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join(".");
                        if resolve_module_qualifier(&snap.ctx, mod_id, &name, imp.is_test)
                            == Some(*target_mod)
                        {
                            out.push((imp.path.span, DocumentHighlightKind::Read));
                        }
                    }
                }
            }
        }
    }

    out
}

fn declaration_span_for_target(snap: &AnalysisSnapshot, target: &SymbolTarget) -> Option<Span> {
    match target {
        SymbolTarget::Local { func_def, local_id } => {
            let local = find_local_decl_in_package(snap, *func_def, *local_id)?;
            if local.span.is_dummy() {
                None
            } else {
                Some(local.span)
            }
        }
        SymbolTarget::Def(def_id) => {
            let info = snap.ctx.defs.get(def_id)?;
            let span = ast_name_span_for_decl(snap, info.span).unwrap_or(info.span);
            if span.is_dummy() { None } else { Some(span) }
        }
        SymbolTarget::Field {
            owner_def,
            field_index,
            ..
        } => {
            let f_span = snap
                .ctx
                .structs
                .get(owner_def)
                .and_then(|s| s.fields.get(*field_index))
                .map(|f| f.span)
                .or_else(|| {
                    snap.ctx
                        .classes
                        .get(owner_def)
                        .and_then(|c| c.fields.get(*field_index))
                        .map(|f| f.span)
                })?;
            let span = ast_name_span_for_decl(snap, f_span).unwrap_or(f_span);
            if span.is_dummy() { None } else { Some(span) }
        }
        SymbolTarget::EnumCase { enum_def, tag, .. } => {
            let c_span = snap
                .ctx
                .enums
                .get(enum_def)?
                .cases
                .iter()
                .find(|c| c.tag == *tag)?
                .span;
            let span = ast_name_span_for_decl(snap, c_span).unwrap_or(c_span);
            if span.is_dummy() { None } else { Some(span) }
        }
        SymbolTarget::Module(_) => None,
    }
}

struct LocalRefCollector<'a> {
    snap: &'a AnalysisSnapshot,
    local_id: LocalId,
    local_name: Option<&'a str>,
    include_declaration: bool,
}

fn collect_local_refs_in_block(
    ctx: &LocalRefCollector<'_>,
    block: &HirBlock,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for stmt in &block.stmts {
        collect_local_refs_in_stmt(ctx, stmt, out);
    }
    if let Some(tail) = &block.tail_expr {
        collect_local_refs_in_expr(ctx, tail, out);
    }
}

fn collect_local_refs_in_stmt(
    ctx: &LocalRefCollector<'_>,
    stmt: &HirStmt,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &stmt.kind {
        HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
            if ctx.include_declaration {
                collect_local_in_pattern(pattern, ctx.local_id, out);
            }
            if let Some(e) = init {
                collect_local_refs_in_expr(ctx, e, out);
            }
        }
        HirStmtKind::ParLet { init, .. } => collect_local_refs_in_expr(ctx, init, out),
        HirStmtKind::Assign { target, value, .. } => {
            collect_local_in_assign_target(ctx, stmt.span, value.span, target, out);
            collect_local_refs_in_expr(ctx, value, out);
        }
        HirStmtKind::Return(Some(e)) | HirStmtKind::Expr(e) => {
            collect_local_refs_in_expr(ctx, e, out);
        }
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                collect_local_in_cond(ctx, c, out);
            }
            collect_local_refs_in_block(ctx, else_body, out);
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                collect_local_in_cond(ctx, c, out);
            }
            collect_local_refs_in_block(ctx, body, out);
        }
        HirStmtKind::For {
            pattern,
            iterable,
            body,
            ..
        } => {
            if ctx.include_declaration {
                collect_local_in_pattern(pattern, ctx.local_id, out);
            }
            collect_local_refs_in_expr(ctx, iterable, out);
            collect_local_refs_in_block(ctx, body, out);
        }
        HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
    }
}

fn collect_local_in_assign_target(
    ctx: &LocalRefCollector<'_>,
    stmt_span: Span,
    value_span: Span,
    target: &HirAssignTarget,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match target {
        HirAssignTarget::Local(id) if *id == ctx.local_id => {
            if let Some(local_name) = ctx.local_name
                && let Some(lhs_span) =
                    find_local_write_span_in_assign_lhs(ctx.snap, stmt_span, value_span, local_name)
            {
                out.push((lhs_span, DocumentHighlightKind::Write));
            }
        }
        HirAssignTarget::Field { receiver, .. } => {
            collect_local_refs_in_expr(ctx, receiver, out);
        }
        HirAssignTarget::Index {
            receiver, index, ..
        } => {
            collect_local_refs_in_expr(ctx, receiver, out);
            collect_local_refs_in_expr(ctx, index, out);
        }
        HirAssignTarget::Tuple(elems) => {
            let mut has_direct_local = false;
            for e in elems {
                match e {
                    HirAssignTarget::Local(id) if *id == ctx.local_id => {
                        has_direct_local = true;
                    }
                    _ => collect_local_in_assign_target(ctx, stmt_span, value_span, e, out),
                }
            }
            if has_direct_local && let Some(local_name) = ctx.local_name {
                collect_local_write_spans_in_tuple_lhs(
                    ctx.snap, stmt_span, value_span, local_name, out,
                );
            }
        }
        HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => {}
    }
}

/// Locates the identifier span of a direct local assignment LHS (`acc = ...`, `acc += ...`)
/// within `stmt_span`.
fn find_local_write_span_in_assign_lhs(
    snap: &AnalysisSnapshot,
    stmt_span: Span,
    value_span: Span,
    local_name: &str,
) -> Option<Span> {
    if stmt_span.is_dummy() || local_name.is_empty() {
        return None;
    }
    let file = snap.source_map.get(stmt_span.file)?;
    let src = file.source();
    let start = stmt_span.start.to_usize();
    let end = if !value_span.is_dummy() && value_span.file == stmt_span.file {
        value_span.start.to_usize().min(stmt_span.end.to_usize())
    } else {
        stmt_span.end.to_usize()
    };
    let lhs = src.get(start..end)?;
    let trimmed_offset = lhs.len().saturating_sub(lhs.trim_start().len());
    let rest = lhs.get(trimmed_offset..)?;
    if rest.starts_with(local_name) {
        let after = rest.as_bytes().get(local_name.len()).copied();
        let boundary_ok = after.is_none_or(|b| !crate::analysis::is_ident_continue(b));
        if boundary_ok {
            let span_start = start.saturating_add(trimmed_offset);
            let span_end = span_start.saturating_add(local_name.len());
            return Some(Span::from_offsets(
                stmt_span.file,
                span_start as u32,
                span_end as u32,
            ));
        }
    }
    None
}

/// Locates top-level identifier spans matching `local_name` inside a tuple assignment LHS
/// such as `(a, acc) = ...`, skipping subscript indices `[...]` and member accesses `.field`.
fn collect_local_write_spans_in_tuple_lhs(
    snap: &AnalysisSnapshot,
    stmt_span: Span,
    value_span: Span,
    local_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    if stmt_span.is_dummy() || local_name.is_empty() {
        return;
    }
    let Some(file) = snap.source_map.get(stmt_span.file) else {
        return;
    };
    let src = file.source();
    let start = stmt_span.start.to_usize();
    let end = if !value_span.is_dummy() && value_span.file == stmt_span.file {
        value_span.start.to_usize().min(stmt_span.end.to_usize())
    } else {
        stmt_span.end.to_usize()
    };
    let Some(lhs) = src.get(start..end) else {
        return;
    };
    let bytes = lhs.as_bytes();
    let mut i = 0usize;
    let mut bracket_depth = 0usize;
    let mut prev_was_dot = false;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'[' => {
                bracket_depth += 1;
                prev_was_dot = false;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                prev_was_dot = false;
                i += 1;
            }
            b'=' if bracket_depth == 0 => break,
            b'.' => {
                prev_was_dot = true;
                i += 1;
            }
            _ if b.is_ascii_whitespace() => {
                i += 1;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let id_start = i;
                i += 1;
                while i < bytes.len() && crate::analysis::is_ident_continue(bytes[i]) {
                    i += 1;
                }
                if bracket_depth == 0 && !prev_was_dot && lhs.get(id_start..i) == Some(local_name) {
                    let abs_start = start.saturating_add(id_start);
                    let abs_end = start.saturating_add(i);
                    out.push((
                        Span::from_offsets(stmt_span.file, abs_start as u32, abs_end as u32),
                        DocumentHighlightKind::Write,
                    ));
                }
                prev_was_dot = false;
            }
            _ => {
                prev_was_dot = false;
                i += 1;
            }
        }
    }
}

fn collect_local_in_cond(
    ctx: &LocalRefCollector<'_>,
    cond: &HirCondition,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match cond {
        HirCondition::Expr(e) | HirCondition::Let { value: e, .. } => {
            collect_local_refs_in_expr(ctx, e, out);
        }
        HirCondition::Case { pattern, value } => {
            if ctx.include_declaration {
                collect_local_in_pattern(pattern, ctx.local_id, out);
            }
            collect_local_refs_in_expr(ctx, value, out);
        }
    }
}

fn collect_local_in_pattern(
    pat: &HirPattern,
    local_id: LocalId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &pat.kind {
        HirPatternKind::Binding(id) if *id == local_id => {
            out.push((pat.span, DocumentHighlightKind::Write));
        }
        HirPatternKind::Tuple(sub)
        | HirPatternKind::Or(sub)
        | HirPatternKind::EnumCase { args: sub, .. } => {
            for s in sub {
                collect_local_in_pattern(s, local_id, out);
            }
        }
        _ => {}
    }
}

fn collect_local_refs_in_expr(
    ctx: &LocalRefCollector<'_>,
    expr: &HirExpr,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &expr.kind {
        HirExprKind::Local(id) | HirExprKind::Move { local: id, .. } if *id == ctx.local_id => {
            out.push((expr.span, DocumentHighlightKind::Read));
        }
        HirExprKind::InterpolatedString(parts) => {
            for p in parts {
                for e in p.expressions() {
                    collect_local_refs_in_expr(ctx, e, out);
                }
            }
        }
        HirExprKind::FuncRef {
            receiver: Some(rec),
            ..
        }
        | HirExprKind::Unary { operand: rec, .. }
        | HirExprKind::FieldAccess { receiver: rec, .. }
        | HirExprKind::ComputedPropAccess { receiver: rec, .. }
        | HirExprKind::TupleIndex { receiver: rec, .. }
        | HirExprKind::Propagate(rec)
        | HirExprKind::ForceUnwrap(rec)
        | HirExprKind::BoxExistential { inner: rec, .. }
        | HirExprKind::Expect { expr: rec, .. } => {
            collect_local_refs_in_expr(ctx, rec, out);
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            collect_local_refs_in_expr(ctx, lhs, out);
            collect_local_refs_in_expr(ctx, rhs, out);
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                collect_local_refs_in_expr(ctx, e, out);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                collect_local_refs_in_expr(ctx, k, out);
                collect_local_refs_in_expr(ctx, v, out);
            }
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            collect_local_refs_in_expr(ctx, receiver, out);
            collect_local_refs_in_expr(ctx, index, out);
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                collect_local_refs_in_expr(ctx, c, out);
            }
            if let Some(r) = receiver {
                collect_local_refs_in_expr(ctx, r, out);
            }
            for a in args {
                collect_local_refs_in_expr(ctx, a, out);
            }
        }
        HirExprKind::Closure { body, .. } | HirExprKind::Block(body) => {
            collect_local_refs_in_block(ctx, body, out);
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                collect_local_in_cond(ctx, c, out);
            }
            collect_local_refs_in_block(ctx, then_branch, out);
            if let Some(eb) = else_branch {
                collect_local_refs_in_expr(ctx, eb, out);
            }
        }
        HirExprKind::Match { subject, arms } => {
            collect_local_refs_in_expr(ctx, subject, out);
            for arm in arms {
                if ctx.include_declaration {
                    collect_local_in_pattern(&arm.pattern, ctx.local_id, out);
                }
                if let Some(g) = &arm.guard {
                    collect_local_refs_in_expr(ctx, g, out);
                }
                collect_local_refs_in_expr(ctx, &arm.body, out);
            }
        }
        _ => {}
    }
}

fn collect_def_refs_in_block(
    snap: &AnalysisSnapshot,
    block: &HirBlock,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => collect_def_refs_in_expr(snap, e, target_def, out),
            HirStmtKind::Assign { target, value, .. } => {
                if let HirAssignTarget::Field { receiver, .. } = target {
                    collect_def_refs_in_expr(snap, receiver, target_def, out);
                }
                collect_def_refs_in_expr(snap, value, target_def, out);
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    collect_def_refs_in_cond(snap, c, target_def, out);
                }
                collect_def_refs_in_block(snap, else_body, target_def, out);
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    collect_def_refs_in_cond(snap, c, target_def, out);
                }
                collect_def_refs_in_block(snap, body, target_def, out);
            }
            HirStmtKind::For { iterable, body, .. } => {
                collect_def_refs_in_expr(snap, iterable, target_def, out);
                collect_def_refs_in_block(snap, body, target_def, out);
            }
            _ => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_def_refs_in_expr(snap, tail, target_def, out);
    }
}

fn collect_def_refs_in_cond(
    snap: &AnalysisSnapshot,
    cond: &HirCondition,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => collect_def_refs_in_expr(snap, e, target_def, out),
    }
}

fn collect_def_refs_in_expr(
    snap: &AnalysisSnapshot,
    expr: &HirExpr,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &expr.kind {
        HirExprKind::ModuleLet(d) if *d == target_def => {
            out.push((expr.span, DocumentHighlightKind::Read));
        }
        HirExprKind::FuncRef {
            def_id, receiver, ..
        } => {
            if *def_id == target_def {
                out.push((expr.span, DocumentHighlightKind::Read));
            }
            if let Some(r) = receiver {
                collect_def_refs_in_expr(snap, r, target_def, out);
            }
        }
        HirExprKind::ComputedPropAccess {
            receiver, prop_def, ..
        } => {
            if *prop_def == target_def {
                out.push((
                    narrow_member_span(snap, expr.span, &snap.ctx.def_name(*prop_def)),
                    DocumentHighlightKind::Read,
                ));
            }
            collect_def_refs_in_expr(snap, receiver, target_def, out);
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            if resolve_call_target_def(&snap.ctx, target) == Some(target_def) {
                let name = snap.ctx.def_name(target_def);
                let hit_span = narrow_call_name_span(snap, expr.span, receiver.as_deref(), &name);
                out.push((hit_span, DocumentHighlightKind::Read));
            }
            if let Some(c) = callee {
                collect_def_refs_in_expr(snap, c, target_def, out);
            }
            if let Some(r) = receiver {
                collect_def_refs_in_expr(snap, r, target_def, out);
            }
            for a in args {
                collect_def_refs_in_expr(snap, a, target_def, out);
            }
        }
        HirExprKind::InterpolatedString(parts) => {
            for p in parts {
                for e in p.expressions() {
                    collect_def_refs_in_expr(snap, e, target_def, out);
                }
            }
        }
        HirExprKind::Unary { operand: rec, .. }
        | HirExprKind::FieldAccess { receiver: rec, .. }
        | HirExprKind::TupleIndex { receiver: rec, .. }
        | HirExprKind::Propagate(rec)
        | HirExprKind::ForceUnwrap(rec)
        | HirExprKind::BoxExistential { inner: rec, .. }
        | HirExprKind::Expect { expr: rec, .. } => {
            collect_def_refs_in_expr(snap, rec, target_def, out);
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            collect_def_refs_in_expr(snap, lhs, target_def, out);
            collect_def_refs_in_expr(snap, rhs, target_def, out);
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                collect_def_refs_in_expr(snap, e, target_def, out);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                collect_def_refs_in_expr(snap, k, target_def, out);
                collect_def_refs_in_expr(snap, v, target_def, out);
            }
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            collect_def_refs_in_expr(snap, receiver, target_def, out);
            collect_def_refs_in_expr(snap, index, target_def, out);
        }
        HirExprKind::Closure { body, .. } | HirExprKind::Block(body) => {
            collect_def_refs_in_block(snap, body, target_def, out);
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                collect_def_refs_in_cond(snap, c, target_def, out);
            }
            collect_def_refs_in_block(snap, then_branch, target_def, out);
            if let Some(eb) = else_branch {
                collect_def_refs_in_expr(snap, eb, target_def, out);
            }
        }
        HirExprKind::Match { subject, arms } => {
            collect_def_refs_in_expr(snap, subject, target_def, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_def_refs_in_expr(snap, g, target_def, out);
                }
                collect_def_refs_in_expr(snap, &arm.body, target_def, out);
            }
        }
        _ => {}
    }
}

fn collect_ast_type_refs(
    snap: &AnalysisSnapshot,
    ast_file: &ast::SourceFile,
    mod_id: ModuleId,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for decl in &ast_file.decls {
        match &decl.kind {
            DeclKind::Func(f) => collect_func_type_refs(snap, mod_id, f, target_def, out),
            DeclKind::Struct(s) => {
                for p in &s.synthesized_traits {
                    collect_path_ref(snap, mod_id, p, target_def, out);
                }
                for f in &s.fields {
                    collect_type_expr_refs(snap, mod_id, &f.ty, target_def, out);
                }
                for p in &s.computed_props {
                    collect_type_expr_refs(snap, mod_id, &p.ty, target_def, out);
                }
            }
            DeclKind::Class(c) => {
                for p in &c.synthesized_traits {
                    collect_path_ref(snap, mod_id, p, target_def, out);
                }
                for f in &c.fields {
                    collect_type_expr_refs(snap, mod_id, &f.ty, target_def, out);
                }
                for p in &c.computed_props {
                    collect_type_expr_refs(snap, mod_id, &p.ty, target_def, out);
                }
            }
            DeclKind::Enum(e) => {
                for p in &e.synthesized_traits {
                    collect_path_ref(snap, mod_id, p, target_def, out);
                }
                for case in &e.cases {
                    for ty in &case.payload {
                        collect_type_expr_refs(snap, mod_id, ty, target_def, out);
                    }
                }
            }
            DeclKind::Trait(t) => {
                for st in &t.supertraits {
                    collect_path_ref(snap, mod_id, &st.path, target_def, out);
                }
                for m in &t.methods {
                    collect_func_type_refs(snap, mod_id, m, target_def, out);
                }
            }
            DeclKind::Impl(imp) => {
                if let Some(tr) = &imp.trait_ref {
                    collect_path_ref(snap, mod_id, &tr.path, target_def, out);
                }
                collect_type_expr_refs(snap, mod_id, &imp.target_ty, target_def, out);
                for item in &imp.items {
                    match item {
                        ImplItem::Method(m) => {
                            collect_func_type_refs(snap, mod_id, m, target_def, out)
                        }
                        ImplItem::Init(init) => {
                            for p in &init.params {
                                collect_type_expr_refs(snap, mod_id, &p.ty, target_def, out);
                            }
                        }
                    }
                }
            }
            DeclKind::TypeAlias(ta) => {
                collect_type_expr_refs(snap, mod_id, &ta.target, target_def, out);
            }
            DeclKind::ModuleLet(ml) => {
                if let Some(ty) = &ml.ty {
                    collect_type_expr_refs(snap, mod_id, ty, target_def, out);
                }
            }
            DeclKind::Import(_) | DeclKind::Error => {}
        }
    }
}

fn collect_func_type_refs(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    f: &ast::FuncDecl,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for gp in &f.generics {
        for b in &gp.bounds {
            collect_path_ref(snap, mod_id, &b.path, target_def, out);
        }
    }
    for p in &f.params {
        collect_type_expr_refs(snap, mod_id, &p.ty, target_def, out);
    }
    if let Some(ret) = &f.ret_ty {
        collect_type_expr_refs(snap, mod_id, ret, target_def, out);
    }
}

fn collect_type_expr_refs(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    ty: &TypeExpr,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &ty.kind {
        TypeKind::Path { segments } => {
            match segments.as_slice() {
                [single]
                    if resolve_visible_type(
                        &snap.ctx,
                        mod_id,
                        &single.name.name,
                        in_test_body(snap, single.name.span.file, single.name.span.start),
                    ) == Some(target_def) =>
                {
                    out.push((single.name.span, DocumentHighlightKind::Read));
                }
                [qual, member]
                    if resolve_qualified_def(
                        &snap.ctx,
                        mod_id,
                        &qual.name.name,
                        &member.name.name,
                        in_test_body(snap, member.name.span.file, member.name.span.start),
                    ) == Some(target_def) =>
                {
                    out.push((member.name.span, DocumentHighlightKind::Read));
                }
                _ => {}
            }
            for seg in segments {
                for a in &seg.args {
                    collect_type_expr_refs(snap, mod_id, a, target_def, out);
                }
            }
        }
        TypeKind::Optional(inner) | TypeKind::Array(inner) => {
            collect_type_expr_refs(snap, mod_id, inner, target_def, out);
        }
        TypeKind::Dict { key, value } => {
            collect_type_expr_refs(snap, mod_id, key, target_def, out);
            collect_type_expr_refs(snap, mod_id, value, target_def, out);
        }
        TypeKind::Tuple(elems) => {
            for e in elems {
                collect_type_expr_refs(snap, mod_id, &e.ty, target_def, out);
            }
        }
        TypeKind::Func { params, ret } => {
            for p in params {
                collect_type_expr_refs(snap, mod_id, p, target_def, out);
            }
            collect_type_expr_refs(snap, mod_id, ret, target_def, out);
        }
        TypeKind::Existential(bounds) => {
            for b in bounds {
                collect_path_ref(snap, mod_id, &b.path, target_def, out);
            }
        }
        TypeKind::Error => {}
    }
}

fn collect_path_ref(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    path: &ast::Path,
    target_def: DefId,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match path.segments.as_slice() {
        [single]
            if resolve_visible_type(
                &snap.ctx,
                mod_id,
                &single.name,
                in_test_body(snap, single.span.file, single.span.start),
            ) == Some(target_def) =>
        {
            out.push((single.span, DocumentHighlightKind::Read));
        }
        [qual, member]
            if resolve_qualified_def(
                &snap.ctx,
                mod_id,
                &qual.name,
                &member.name,
                in_test_body(snap, member.span.file, member.span.start),
            ) == Some(target_def) =>
        {
            out.push((member.span, DocumentHighlightKind::Read));
        }
        _ => {}
    }
}

fn collect_field_refs_in_block(
    snap: &AnalysisSnapshot,
    block: &HirBlock,
    owner_def: DefId,
    field_index: usize,
    field_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => {
                collect_field_refs_in_expr(snap, e, owner_def, field_index, field_name, out);
            }
            HirStmtKind::Assign { target, value, .. } => {
                if let HirAssignTarget::Field {
                    receiver,
                    field_index: fi,
                    ..
                } = target
                {
                    if receiver.ty.nominal_def() == Some(owner_def) && *fi == field_index {
                        out.push((
                            narrow_member_span(snap, stmt.span, field_name),
                            DocumentHighlightKind::Write,
                        ));
                    }
                    collect_field_refs_in_expr(
                        snap,
                        receiver,
                        owner_def,
                        field_index,
                        field_name,
                        out,
                    );
                }
                collect_field_refs_in_expr(snap, value, owner_def, field_index, field_name, out);
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    let (HirCondition::Expr(e)
                    | HirCondition::Let { value: e, .. }
                    | HirCondition::Case { value: e, .. }) = c;
                    collect_field_refs_in_expr(snap, e, owner_def, field_index, field_name, out);
                }
                collect_field_refs_in_block(
                    snap,
                    else_body,
                    owner_def,
                    field_index,
                    field_name,
                    out,
                );
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    let (HirCondition::Expr(e)
                    | HirCondition::Let { value: e, .. }
                    | HirCondition::Case { value: e, .. }) = c;
                    collect_field_refs_in_expr(snap, e, owner_def, field_index, field_name, out);
                }
                collect_field_refs_in_block(snap, body, owner_def, field_index, field_name, out);
            }
            HirStmtKind::For { iterable, body, .. } => {
                collect_field_refs_in_expr(snap, iterable, owner_def, field_index, field_name, out);
                collect_field_refs_in_block(snap, body, owner_def, field_index, field_name, out);
            }
            _ => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_field_refs_in_expr(snap, tail, owner_def, field_index, field_name, out);
    }
}

fn collect_field_refs_in_expr(
    snap: &AnalysisSnapshot,
    expr: &HirExpr,
    owner_def: DefId,
    field_index: usize,
    field_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &expr.kind {
        HirExprKind::FieldAccess {
            receiver,
            field_index: fi,
            ..
        } => {
            if receiver.ty.nominal_def() == Some(owner_def) && *fi == field_index {
                out.push((
                    narrow_member_span(snap, expr.span, field_name),
                    DocumentHighlightKind::Read,
                ));
            }
            collect_field_refs_in_expr(snap, receiver, owner_def, field_index, field_name, out);
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            if (matches!(
                target,
                CallTarget::StructInit { struct_def, .. }
                    | CallTarget::StructCopy { struct_def, .. }
                    if *struct_def == owner_def
            ) || matches!(target, CallTarget::ClassInit { class_def, .. } if *class_def == owner_def))
                && let Some(lbl_span) = find_arg_label_span(snap, expr.span, field_name)
            {
                out.push((lbl_span, DocumentHighlightKind::Write));
            }
            if let Some(c) = callee {
                collect_field_refs_in_expr(snap, c, owner_def, field_index, field_name, out);
            }
            if let Some(r) = receiver {
                collect_field_refs_in_expr(snap, r, owner_def, field_index, field_name, out);
            }
            for a in args {
                collect_field_refs_in_expr(snap, a, owner_def, field_index, field_name, out);
            }
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            collect_field_refs_in_expr(snap, lhs, owner_def, field_index, field_name, out);
            collect_field_refs_in_expr(snap, rhs, owner_def, field_index, field_name, out);
        }
        HirExprKind::Unary { operand: rec, .. }
        | HirExprKind::ComputedPropAccess { receiver: rec, .. }
        | HirExprKind::TupleIndex { receiver: rec, .. }
        | HirExprKind::Propagate(rec)
        | HirExprKind::ForceUnwrap(rec)
        | HirExprKind::BoxExistential { inner: rec, .. }
        | HirExprKind::Expect { expr: rec, .. } => {
            collect_field_refs_in_expr(snap, rec, owner_def, field_index, field_name, out);
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                collect_field_refs_in_expr(snap, e, owner_def, field_index, field_name, out);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                collect_field_refs_in_expr(snap, k, owner_def, field_index, field_name, out);
                collect_field_refs_in_expr(snap, v, owner_def, field_index, field_name, out);
            }
        }
        HirExprKind::Closure { body, .. } | HirExprKind::Block(body) => {
            collect_field_refs_in_block(snap, body, owner_def, field_index, field_name, out);
        }
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_field_refs_in_block(snap, then_branch, owner_def, field_index, field_name, out);
            if let Some(eb) = else_branch {
                collect_field_refs_in_expr(snap, eb, owner_def, field_index, field_name, out);
            }
        }
        HirExprKind::Match { subject, arms } => {
            collect_field_refs_in_expr(snap, subject, owner_def, field_index, field_name, out);
            for arm in arms {
                collect_field_refs_in_expr(
                    snap,
                    &arm.body,
                    owner_def,
                    field_index,
                    field_name,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn collect_enum_case_refs_in_block(
    snap: &AnalysisSnapshot,
    block: &HirBlock,
    enum_def: DefId,
    tag: u32,
    case_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                collect_enum_case_in_pattern(snap, pattern, enum_def, tag, case_name, out);
                if let Some(e) = init {
                    collect_enum_case_refs_in_expr(snap, e, enum_def, tag, case_name, out);
                }
            }
            HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e)
            | HirStmtKind::Assign { value: e, .. } => {
                collect_enum_case_refs_in_expr(snap, e, enum_def, tag, case_name, out);
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    if let HirCondition::Case { pattern, value } = c {
                        collect_enum_case_in_pattern(snap, pattern, enum_def, tag, case_name, out);
                        collect_enum_case_refs_in_expr(snap, value, enum_def, tag, case_name, out);
                    }
                }
                collect_enum_case_refs_in_block(snap, else_body, enum_def, tag, case_name, out);
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    if let HirCondition::Case { pattern, value } = c {
                        collect_enum_case_in_pattern(snap, pattern, enum_def, tag, case_name, out);
                        collect_enum_case_refs_in_expr(snap, value, enum_def, tag, case_name, out);
                    }
                }
                collect_enum_case_refs_in_block(snap, body, enum_def, tag, case_name, out);
            }
            HirStmtKind::For { iterable, body, .. } => {
                collect_enum_case_refs_in_expr(snap, iterable, enum_def, tag, case_name, out);
                collect_enum_case_refs_in_block(snap, body, enum_def, tag, case_name, out);
            }
            _ => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        collect_enum_case_refs_in_expr(snap, tail, enum_def, tag, case_name, out);
    }
}

fn collect_enum_case_in_pattern(
    snap: &AnalysisSnapshot,
    pat: &HirPattern,
    enum_def: DefId,
    tag: u32,
    case_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &pat.kind {
        HirPatternKind::EnumCase {
            enum_def: ed,
            tag: t,
            args,
            ..
        } => {
            if *ed == enum_def && *t == tag {
                out.push((
                    narrow_member_span(snap, pat.span, case_name),
                    DocumentHighlightKind::Read,
                ));
            }
            for a in args {
                collect_enum_case_in_pattern(snap, a, enum_def, tag, case_name, out);
            }
        }
        HirPatternKind::Tuple(sub) | HirPatternKind::Or(sub) => {
            for s in sub {
                collect_enum_case_in_pattern(snap, s, enum_def, tag, case_name, out);
            }
        }
        _ => {}
    }
}

fn collect_enum_case_refs_in_expr(
    snap: &AnalysisSnapshot,
    expr: &HirExpr,
    enum_def: DefId,
    tag: u32,
    case_name: &str,
    out: &mut Vec<(Span, DocumentHighlightKind)>,
) {
    match &expr.kind {
        HirExprKind::EnumUnit {
            enum_def: ed,
            tag: t,
        } if *ed == enum_def && *t == tag => {
            out.push((
                narrow_member_span(snap, expr.span, case_name),
                DocumentHighlightKind::Read,
            ));
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            if matches!(target, CallTarget::EnumVariant { enum_def: ed, tag: t } if *ed == enum_def && *t == tag)
            {
                out.push((
                    narrow_member_span(snap, expr.span, case_name),
                    DocumentHighlightKind::Read,
                ));
            }
            if let Some(c) = callee {
                collect_enum_case_refs_in_expr(snap, c, enum_def, tag, case_name, out);
            }
            if let Some(r) = receiver {
                collect_enum_case_refs_in_expr(snap, r, enum_def, tag, case_name, out);
            }
            for a in args {
                collect_enum_case_refs_in_expr(snap, a, enum_def, tag, case_name, out);
            }
        }
        HirExprKind::Match { subject, arms } => {
            collect_enum_case_refs_in_expr(snap, subject, enum_def, tag, case_name, out);
            for arm in arms {
                collect_enum_case_in_pattern(snap, &arm.pattern, enum_def, tag, case_name, out);
                collect_enum_case_refs_in_expr(snap, &arm.body, enum_def, tag, case_name, out);
            }
        }
        HirExprKind::Block(b) | HirExprKind::Closure { body: b, .. } => {
            collect_enum_case_refs_in_block(snap, b, enum_def, tag, case_name, out);
        }
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            collect_enum_case_refs_in_block(snap, then_branch, enum_def, tag, case_name, out);
            if let Some(eb) = else_branch {
                collect_enum_case_refs_in_expr(snap, eb, enum_def, tag, case_name, out);
            }
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            collect_enum_case_refs_in_expr(snap, lhs, enum_def, tag, case_name, out);
            collect_enum_case_refs_in_expr(snap, rhs, enum_def, tag, case_name, out);
        }
        HirExprKind::Unary { operand: e, .. }
        | HirExprKind::Propagate(e)
        | HirExprKind::ForceUnwrap(e) => {
            collect_enum_case_refs_in_expr(snap, e, enum_def, tag, case_name, out);
        }
        _ => {}
    }
}

fn narrow_member_span(snap: &AnalysisSnapshot, full: Span, member_name: &str) -> Span {
    if member_name.is_empty() {
        return full;
    }
    let Some(snippet) = snap.source_map.snippet(full) else {
        return full;
    };
    if let Some(rel) = snippet.rfind(member_name) {
        let start = full.start.0.saturating_add(rel as u32);
        let end = start.saturating_add(member_name.len() as u32);
        if end <= full.end.0 {
            return Span::from_offsets(full.file, start, end);
        }
    }
    full
}

fn narrow_call_name_span(
    snap: &AnalysisSnapshot,
    call_span: Span,
    receiver: Option<&HirExpr>,
    name: &str,
) -> Span {
    if name.is_empty() {
        return call_span;
    }
    let search_start = receiver
        .filter(|r| r.span.file == call_span.file && r.span.end.0 >= call_span.start.0)
        .map(|r| r.span.end.0)
        .unwrap_or(call_span.start.0);
    let head_span = Span::from_offsets(call_span.file, search_start, call_span.end.0);
    if let Some(snippet) = snap.source_map.snippet(head_span)
        && let Some(rel) = snippet.find(name)
    {
        let start = search_start.saturating_add(rel as u32);
        let end = start.saturating_add(name.len() as u32);
        if end <= call_span.end.0 {
            return Span::from_offsets(call_span.file, start, end);
        }
    }
    call_span
}

fn find_arg_label_span(snap: &AnalysisSnapshot, call_span: Span, field_name: &str) -> Option<Span> {
    let snippet = snap.source_map.snippet(call_span)?;
    let needle = format!("{field_name}:");
    let rel = snippet.find(&needle)?;
    let start = call_span.start.0.saturating_add(rel as u32);
    let end = start.saturating_add(field_name.len() as u32);
    if end <= call_span.end.0 {
        Some(Span::from_offsets(call_span.file, start, end))
    } else {
        None
    }
}

pub(crate) fn dedup_and_sort_locations(locs: &mut Vec<Location>) {
    locs.sort_by(|a, b| {
        a.uri
            .cmp(&b.uri)
            .then(a.range.start.cmp(&b.range.start))
            .then(a.range.end.cmp(&b.range.end))
    });
    locs.dedup();
}

/// Helper to retrieve the nominal type [`Ty`] of a `DefId` when needed.
pub fn nominal_def_of_ty(ty: &Ty) -> Option<DefId> {
    ty.nominal_def()
}
