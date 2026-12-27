//! Semantic symbol resolution, `textDocument/definition`, `textDocument/references`,
//! and `textDocument/documentHighlight` across package files and modules.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId, Span};
use finch_sema::collect::DefKind;
use finch_sema::hir::HirAssignTarget;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirExpr, HirExprKind, HirFunction, HirLocal, HirPattern, HirPatternKind,
    HirStmt, HirStmtKind, LocalId, ModuleId,
};
use finch_syntax::ast::visit::Visitor as _;
use finch_syntax::ast::{DeclKind, Ident, NamedItem, NamedItemKind, TypeDeclKind};

use crate::analysis::cursor_tokens::{CursorTokens, colon_follows};
use crate::analysis::member_lookup::{DotReceiver, dot_receiver_candidates};
use crate::analysis::references::{TypeNames, occurrences, resolve_type_name};
use crate::analysis::{
    ast_name_span_for_decl, checked_function, find_declared_local, find_enclosing_function,
    find_innermost_expr, find_pattern_at_offset, ident_at_offset, in_test_body, module_member,
    resolve_call_target_def, resolve_module_qualifier, resolve_visible_type,
    span_contains_inclusive, span_covers, span_to_location, word_at_cursor,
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

/// A `nil` pattern is the `.none` case under another name. It is not a
/// place where the case is named, so it is no reference to it.
pub(super) fn names_its_case(snap: &AnalysisSnapshot, pattern: &HirPattern) -> bool {
    snap.source_map.snippet(pattern.span) != Some("nil")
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
                } if names_its_case(snap, pat) => {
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
        if let Some(body) = func.written_body() {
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
    let tokens = CursorTokens::through_word(file.source(), offset.to_usize())?;
    let (ident, id_span) = word_at_cursor(file, &tokens)?;
    let ident = ident.to_owned();
    let in_test = in_test_body(snap, file_id, offset);
    // A member of what stands before `qualifier.`: a module or a type.
    let path = tokens.dotted_path(tokens.touching()?);
    if let Some((_, receiver)) = path.split_last() {
        let dot = id_span.start.to_usize();
        for candidate in
            dot_receiver_candidates(snap, Some(file_id), mod_id, in_test, receiver, dot)
        {
            let member = match candidate {
                DotReceiver::Module(module) => {
                    module_member(&snap.ctx, module, &ident).map(SymbolTarget::Def)
                }
                DotReceiver::Type(type_def) => type_member(snap, type_def, &ident),
                DotReceiver::Primitive(_) => None,
            };
            if let Some(target) = member {
                return Some((target, id_span));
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
            let info = snap.def_by_id(*def_id)?;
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
        SymbolTarget::Def(def_id) => snap.def_by_id(*def_id)?.span,
        SymbolTarget::Field {
            owner_def,
            field_index,
            ..
        } => {
            let fields = snap.ctx.stored_fields(*owner_def);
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
        if let DeclKind::Import(imp) = &decl.kind
            && span_contains_inclusive(imp.path.span, offset)
            && let Some(module) =
                resolve_module_qualifier(&snap.ctx, mod_id, &imp.path.dotted(), imp.is_test)
        {
            return Some((SymbolTarget::Module(module), imp.path.span));
        }
        let items = decl.named_items();
        let on_name = items.iter().find_map(|item| {
            let name = item.name?;
            span_contains_inclusive(name.span, offset).then_some((item, name))
        });
        if let Some((item, name)) = on_name
            && let Some(target) = declared_target(snap, items.first(), item, name)
        {
            return Some((target, name.span));
        }
    }
    None
}

/// What the name of `item` declares. A field and a case are addressed
/// through the type that owns them, the first item of their declaration.
fn declared_target(
    snap: &AnalysisSnapshot,
    owner: Option<&NamedItem<'_>>,
    item: &NamedItem<'_>,
    name: &Ident,
) -> Option<SymbolTarget> {
    let def = |item: &NamedItem<'_>| find_def(snap, [item.span; 2], recorded_kind(item.kind)?);
    Some(match item.kind {
        NamedItemKind::Field(_) => SymbolTarget::Field {
            owner_def: def(owner?)?,
            field_index: item.index,
            field_name: name.name.clone(),
        },
        NamedItemKind::Case(_) => SymbolTarget::EnumCase {
            enum_def: def(owner?)?,
            tag: item.index as u32,
            case_name: name.name.clone(),
        },
        _ => SymbolTarget::Def(def(item)?),
    })
}

/// The kinds of definition that sema records at the span of an item. A field,
/// a case and an initializer have no definition of their own.
fn recorded_kind(item: NamedItemKind<'_>) -> Option<fn(DefKind) -> bool> {
    use NamedItemKind as K;
    Some(match item {
        K::Func(_) | K::Method(_) => is_function,
        K::Type(d) => match d.kind {
            TypeDeclKind::Struct => |kind| kind == DefKind::Struct,
            TypeDeclKind::Class | TypeDeclKind::Actor => |kind| kind == DefKind::Class,
        },
        K::Enum(_) => |kind| kind == DefKind::Enum,
        K::Trait(_) => |kind| kind == DefKind::Trait,
        K::TypeAlias(_) => |kind| kind == DefKind::TypeAlias,
        K::ModuleLet(_) | K::Constant(_) => |kind| kind == DefKind::ModuleLet,
        K::ComputedProp(_) => |kind| kind == DefKind::ComputedProp,
        K::AssocType(_) => |kind| kind == DefKind::AssocType,
        K::TraitMethod(_) => |kind| kind == DefKind::TraitMethod,
        K::Field(_) | K::Case(_) | K::Init(_) => return None,
    })
}

fn enum_case(snap: &AnalysisSnapshot, enum_def: DefId, tag: u32) -> SymbolTarget {
    let info = snap.ctx.enums.get(&enum_def);
    let case = info.and_then(|e| e.cases.iter().find(|c| c.tag == tag));
    SymbolTarget::EnumCase {
        enum_def,
        tag,
        case_name: case.map(|c| c.name.clone()).unwrap_or_default(),
    }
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
            Some((enum_case(snap, *enum_def, *tag), expr.span))
        }
        HirExprKind::Call { target, .. } => {
            let span = ident_at_offset(file, offset)
                .map(|(_, s)| s)
                .unwrap_or(expr.span);
            match target {
                CallTarget::StructInit {
                    struct_def: def, ..
                }
                | CallTarget::StructCopy {
                    struct_def: def, ..
                }
                | CallTarget::ClassInit { class_def: def, .. } => {
                    // A label before `:` names a field.
                    if let Some((ident, id_span)) = ident_at_offset(file, offset)
                        && let fields = snap.ctx.stored_fields(*def)
                        && let Some(field_index) = fields.iter().position(|f| f.name == ident)
                        && colon_follows(file.source(), id_span.end.to_usize())
                    {
                        return Some((
                            SymbolTarget::Field {
                                owner_def: *def,
                                field_index,
                                field_name: ident,
                            },
                            id_span,
                        ));
                    }
                    Some((SymbolTarget::Def(*def), span))
                }
                CallTarget::EnumVariant { enum_def, tag } => {
                    Some((enum_case(snap, *enum_def, *tag), span))
                }
                other => {
                    let def_id = resolve_call_target_def(snap, other)?;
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
    snap.find_def_at_spans(spans, kind)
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
    checked_function(snap, func_def)
        .and_then(|func| find_declared_local(func, |local| local.id == local_id))
}

/// The enum case or the inherent method that the type `type_def` calls `name`.
fn type_member(snap: &AnalysisSnapshot, type_def: DefId, name: &str) -> Option<SymbolTarget> {
    let case = snap.ctx.enums.get(&type_def).and_then(|en| {
        let case = en.cases.iter().find(|case| case.name == name)?;
        Some(SymbolTarget::EnumCase {
            enum_def: type_def,
            tag: case.tag,
            case_name: case.name.clone(),
        })
    });
    case.or_else(|| {
        let methods = snap.ctx.inherent_methods.get(&type_def)?;
        let named = |id: &&DefId| snap.ctx.funcs.get(*id).is_some_and(|f| f.name == name);
        methods.iter().find(named).copied().map(SymbolTarget::Def)
    })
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
