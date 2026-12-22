//! Semantic symbol resolution, `textDocument/definition`, `textDocument/references`,
//! and `textDocument/documentHighlight` across package files and modules.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId, Span};
use finch_sema::collect::DefKind;
use finch_sema::hir::{HirAssignTarget, HirModule};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirExpr, HirExprKind, HirFunction, HirLocal, HirPatternKind, HirStmt,
    HirStmtKind, LocalId, ModuleId,
};
use finch_syntax::ast::visit::Visitor as _;
use finch_syntax::ast::{ComputedPropDecl, DeclKind, FieldDecl, Ident, ImplItem};

use crate::analysis::references::{TypeNames, occurrences, resolve_type_name};
use crate::analysis::{
    ast_name_span_for_decl, find_declared_local, find_enclosing_function, find_innermost_expr,
    find_pattern_at_offset, ident_at_offset, in_test_body, resolve_call_target_def,
    resolve_module_qualifier, resolve_qualified_def, resolve_visible_type, span_contains_inclusive,
    span_covers, span_to_location,
};
use crate::position::{span_to_range, utf16_to_byte_pos};
use crate::protocol::{DocumentHighlight, Location, Position};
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
            if span_covers(param.span, file_id, offset)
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
        if let Some(body) = &func.body {
            let mut search = AssignedAt {
                snap,
                file,
                func,
                offset,
                found: None,
            };
            visit::visit_block(body, &mut search);
            if search.found.is_some() {
                return search.found;
            }
        }

        // Check local declaration spans (e.g. `let x = ...`, `par let a = ...`, `guard let u = ...`).
        if let Some(local) = find_declared_local(func, |l| span_covers(l.span, file_id, offset))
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
        SymbolTarget::Def(def_id) => {
            if let Some(loc) = snap.external_def_locations.get(def_id) {
                return Some(loc.clone());
            }
            let info = snap.ctx.defs.get(def_id)?;
            // Guard against synthetic zero-width external/prelude spans never mapping to byte 0 of FileId(0).
            if info.span.is_empty()
                && info.span.start.raw() == 0
                && ast_name_span_for_decl(snap, info.span).is_none()
                && (info.module_id == ModuleId::PRELUDE
                    || !snap.file_to_module.values().any(|&m| m == info.module_id))
            {
                return None;
            }
            span_to_location(snap, declaration_span(snap, target)?)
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
        _ => span_to_location(snap, declaration_span(snap, target)?),
    }
}

/// The name in a symbol's declaration, if this package declares it.
pub(super) fn declaration_span(snap: &AnalysisSnapshot, target: &SymbolTarget) -> Option<Span> {
    let declared = match target {
        SymbolTarget::Local { func_def, local_id } => {
            let local = find_local_decl_in_package(snap, *func_def, *local_id)?;
            return Some(local.span).filter(|span| !span.is_dummy());
        }
        SymbolTarget::Def(def_id) => snap.ctx.defs.get(def_id)?.span,
        SymbolTarget::Field {
            owner_def,
            field_index,
            ..
        } => {
            let fields = match snap.ctx.structs.get(owner_def) {
                Some(info) => &info.fields,
                None => &snap.ctx.classes.get(owner_def)?.fields,
            };
            fields.get(*field_index)?.span
        }
        SymbolTarget::EnumCase { enum_def, tag, .. } => {
            let cases = &snap.ctx.enums.get(enum_def)?.cases;
            cases.iter().find(|case| case.tag == *tag)?.span
        }
        SymbolTarget::Module(_) => return None,
    };
    let span = ast_name_span_for_decl(snap, declared).unwrap_or(declared);
    Some(span).filter(|span| !span.is_dummy())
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
    occurrences(snap, target, include_declaration)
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

    let hits = occurrences(snap, &target, true);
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
    for decl in &snap.ast_files.get(&file_id)?.decls {
        let hit = match &decl.kind {
            DeclKind::Struct(s) => resolve_on_type_name(
                snap,
                (&s.name, [s.span, decl.span], DefKind::Struct),
                (&s.fields, &s.computed_props),
                offset,
            ),
            DeclKind::Class(c) => resolve_on_type_name(
                snap,
                (&c.name, [c.span, decl.span], DefKind::Class),
                (&c.fields, &c.computed_props),
                offset,
            ),
            DeclKind::Enum(e) => {
                let owner = (&e.name, [e.span, decl.span], DefKind::Enum);
                resolve_on_type_name(snap, owner, (&[], &[]), offset).or_else(|| {
                    let (tag, case) = e
                        .cases
                        .iter()
                        .enumerate()
                        .find(|(_, case)| span_contains_inclusive(case.name.span, offset))?;
                    let enum_def = find_def(snap, owner.1, |kind| kind == DefKind::Enum)?;
                    Some((
                        SymbolTarget::EnumCase {
                            enum_def,
                            tag: tag as u32,
                            case_name: case.name.name.clone(),
                        },
                        case.name.span,
                    ))
                })
            }
            DeclKind::Trait(t) => {
                let owner = (&t.name, [t.span, decl.span], DefKind::Trait);
                resolve_on_type_name(snap, owner, (&[], &[]), offset).or_else(|| {
                    t.methods.iter().find_map(|m| {
                        let kind = |kind| kind == DefKind::TraitMethod;
                        resolve_on_name(snap, &m.name, [m.span; 2], kind, offset)
                    })
                })
            }
            DeclKind::Impl(imp) => imp.items.iter().find_map(|item| match item {
                ImplItem::Method(m) => {
                    resolve_on_name(snap, &m.name, [m.span; 2], is_function, offset)
                }
                ImplItem::Init(_) => None,
            }),
            DeclKind::Func(f) => {
                resolve_on_name(snap, &f.name, [f.span, decl.span], is_function, offset)
            }
            DeclKind::TypeAlias(ta) => {
                let kind = |kind| kind == DefKind::TypeAlias;
                resolve_on_name(snap, &ta.name, [ta.span, decl.span], kind, offset)
            }
            DeclKind::ModuleLet(ml) => {
                let kind = |kind| kind == DefKind::ModuleLet;
                resolve_on_name(snap, &ml.name, [ml.span, decl.span], kind, offset)
            }
            DeclKind::Import(imp) if span_contains_inclusive(imp.path.span, offset) => {
                resolve_module_qualifier(&snap.ctx, mod_id, &imp.path.dotted(), imp.is_test)
                    .map(|module| (SymbolTarget::Module(module), imp.path.span))
            }
            DeclKind::Import(_) | DeclKind::Error => None,
        };
        if hit.is_some() {
            return hit;
        }
    }
    None
}

/// The name of a declaration recorded with one of the two `spans`.
fn resolve_on_name(
    snap: &AnalysisSnapshot,
    name: &Ident,
    spans: [Span; 2],
    kind: impl Fn(DefKind) -> bool,
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    if !span_contains_inclusive(name.span, offset) {
        return None;
    }
    let def_id = find_def(snap, spans, kind)?;
    Some((SymbolTarget::Def(def_id), name.span))
}

/// The name of a type, or of one of its fields or computed properties.
fn resolve_on_type_name(
    snap: &AnalysisSnapshot,
    (name, spans, kind): (&Ident, [Span; 2], DefKind),
    (fields, properties): (&[FieldDecl], &[ComputedPropDecl]),
    offset: BytePos,
) -> Option<(SymbolTarget, Span)> {
    let own = |found| found == kind;
    if let Some(hit) = resolve_on_name(snap, name, spans, own, offset) {
        return Some(hit);
    }
    for (field_index, field) in fields.iter().enumerate() {
        if span_contains_inclusive(field.name.span, offset)
            && let Some(owner_def) = find_def(snap, spans, own)
        {
            return Some((
                SymbolTarget::Field {
                    owner_def,
                    field_index,
                    field_name: field.name.name.clone(),
                },
                field.name.span,
            ));
        }
    }
    properties.iter().find_map(|prop| {
        let kind = |kind| kind == DefKind::ComputedProp;
        resolve_on_name(snap, &prop.name, [prop.span; 2], kind, offset)
    })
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

struct AssignedAt<'a> {
    snap: &'a AnalysisSnapshot,
    file: &'a finch_diagnostics::SourceFile,
    func: &'a HirFunction,
    offset: BytePos,
    found: Option<(SymbolTarget, Span)>,
}

impl Visitor<'_> for AssignedAt<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if self.found.is_none()
            && let HirStmtKind::Assign { target, .. } = &stmt.kind
            && span_covers(stmt.span, self.file.id(), self.offset)
        {
            self.found =
                resolve_assign_target(self.snap, self.file, self.func, target, self.offset);
        }
    }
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
            if find_declared_local(func, |l| l.id == *local_id && l.name == ident).is_some() {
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
    let mut found = None;
    let mut names = TypeNames(|qualifier: Option<&Ident>, name: &Ident| {
        if found.is_some() {
            return;
        }
        if let Some(qualifier) = qualifier
            && span_contains_inclusive(qualifier.span, offset)
        {
            let in_test = in_test_body(snap, qualifier.span.file, qualifier.span.start);
            found = resolve_module_qualifier(&snap.ctx, mod_id, &qualifier.name, in_test)
                .map(|module| (SymbolTarget::Module(module), qualifier.span));
        } else if span_contains_inclusive(name.span, offset) {
            found = resolve_type_name(snap, mod_id, qualifier, name)
                .map(|def| (SymbolTarget::Def(def), name.span));
        }
    });
    for decl in &snap.ast_files.get(&file_id)?.decls {
        if span_contains_inclusive(decl.span, offset) {
            names.visit_decl(decl);
        }
    }
    found
}

fn find_def(
    snap: &AnalysisSnapshot,
    spans: [Span; 2],
    kind: impl Fn(DefKind) -> bool,
) -> Option<DefId> {
    snap.ctx
        .defs
        .iter()
        .find(|(_, info)| kind(info.kind) && spans.contains(&info.span))
        .map(|(&def_id, _)| def_id)
}

const fn is_function(kind: DefKind) -> bool {
    matches!(
        kind,
        DefKind::FreeFunc
            | DefKind::InherentMethod
            | DefKind::StaticMethod
            | DefKind::TraitMethod
            | DefKind::TraitImplMethod
    )
}

pub(super) fn find_local_decl_in_package(
    snap: &AnalysisSnapshot,
    func_def: DefId,
    local_id: LocalId,
) -> Option<&HirLocal> {
    snap.hir_modules
        .values()
        .flat_map(HirModule::callables)
        .filter(|func| func.def_id == func_def)
        .find_map(|func| find_declared_local(func, |local| local.id == local_id))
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

pub(crate) fn dedup_and_sort_locations(locs: &mut Vec<Location>) {
    locs.sort_by(|a, b| {
        a.uri
            .cmp(&b.uri)
            .then(a.range.start.cmp(&b.range.start))
            .then(a.range.end.cmp(&b.range.end))
    });
    locs.dedup();
}
