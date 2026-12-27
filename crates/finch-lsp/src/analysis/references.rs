//! Every place that names one symbol. Typed bodies supply uses of values,
//! members and cases. Type and trait names come from the source tree,
//! because typed bodies do not keep the spelling of a type.

use finch_diagnostics::Span;
use finch_sema::hir::HirAssignTarget;
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirExpr, HirExprKind, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
    LocalId, ModuleId,
};
use finch_syntax::ast::{self, DeclKind, Ident, TypeExpr, TypeKind};

use crate::analysis::goto::{SymbolTarget, declaration_span, find_local_decl_in_package};
use crate::analysis::{
    in_test_body, is_ident_continue, resolve_call_target_def, resolve_module_qualifier,
    resolve_qualified_def, resolve_visible_type,
};
use crate::protocol::DocumentHighlightKind;
use crate::workspace::AnalysisSnapshot;

pub(super) type Occurrence = (Span, DocumentHighlightKind);

pub(super) fn occurrences(
    snap: &AnalysisSnapshot,
    target: &SymbolTarget,
    include_declaration: bool,
) -> Vec<Occurrence> {
    let mut uses = Uses {
        snap,
        target,
        name: String::new(),
        include_declaration,
        found: Vec::new(),
    };
    if include_declaration && let Some(span) = declaration_span(snap, target) {
        uses.found.push((span, DocumentHighlightKind::Write));
    }
    let only_in = match target {
        SymbolTarget::Local { func_def, local_id } => {
            if let Some(local) = find_local_decl_in_package(snap, *func_def, *local_id) {
                uses.name.clone_from(&local.name);
            }
            Some(*func_def)
        }
        SymbolTarget::Def(def_id) => {
            uses.name = snap.ctx.def_name(*def_id);
            None
        }
        SymbolTarget::Field { field_name, .. } => {
            uses.name.clone_from(field_name);
            None
        }
        SymbolTarget::EnumCase { case_name, .. } => {
            uses.name.clone_from(case_name);
            None
        }
        SymbolTarget::Module(module) => return imports_of(snap, *module),
    };
    for module in snap.hir_modules.values() {
        for func in module.callables() {
            if only_in.is_none_or(|id| id == func.def_id)
                && let Some(body) = func.written_body()
            {
                visit::visit_block(body, &mut uses);
            }
        }
        if only_in.is_none() {
            for binding in &module.module_lets {
                visit::visit_expr(&binding.init, &mut uses);
            }
        }
    }
    if let SymbolTarget::Def(def_id) = target {
        uses.type_names(*def_id);
    }
    uses.found
}

fn imports_of(snap: &AnalysisSnapshot, module: ModuleId) -> Vec<Occurrence> {
    let mut found = Vec::new();
    for (&file, ast) in &snap.ast_files {
        let from = snap.module_for_file(file).unwrap_or(snap.ctx.root_module);
        for decl in &ast.decls {
            if let DeclKind::Import(import) = &decl.kind
                && resolve_module_qualifier(&snap.ctx, from, &import.path.dotted(), import.is_test)
                    == Some(module)
            {
                found.push((import.path.span, DocumentHighlightKind::Read));
            }
        }
    }
    found
}

struct Uses<'a> {
    snap: &'a AnalysisSnapshot,
    target: &'a SymbolTarget,
    name: String,
    include_declaration: bool,
    found: Vec<Occurrence>,
}

impl Visitor<'_> for Uses<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        let HirStmtKind::Assign { target, value, .. } = &stmt.kind else {
            return;
        };
        let mut place = stmt.span;
        if !value.span.is_dummy() && value.span.file == place.file {
            place.end = value.span.start.min(place.end);
        }
        match self.target {
            SymbolTarget::Local { local_id, .. } if assigns_local(target, *local_id) => {
                self.written_names(place);
            }
            SymbolTarget::Field {
                owner_def,
                field_index,
                ..
            } => {
                if let HirAssignTarget::Field {
                    receiver,
                    field_index: index,
                    ..
                } = target
                    && index == field_index
                    && receiver.ty.nominal_def() == Some(*owner_def)
                {
                    self.member(place, DocumentHighlightKind::Write);
                }
            }
            _ => {}
        }
    }

    fn pattern(&mut self, pattern: &HirPattern) {
        match (&pattern.kind, self.target) {
            (HirPatternKind::Binding(id), SymbolTarget::Local { local_id, .. })
                if self.include_declaration && id == local_id =>
            {
                self.found
                    .push((pattern.span, DocumentHighlightKind::Write));
            }
            (
                HirPatternKind::EnumCase {
                    enum_def: def,
                    tag: case,
                    ..
                },
                SymbolTarget::EnumCase { enum_def, tag, .. },
            ) if (def, case) == (enum_def, tag) => {
                self.member(pattern.span, DocumentHighlightKind::Read);
            }
            _ => {}
        }
        if let HirPatternKind::Tuple(parts)
        | HirPatternKind::Or(parts)
        | HirPatternKind::EnumCase { args: parts, .. } = &pattern.kind
        {
            for part in parts {
                self.pattern(part);
            }
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        // The compiler wrote this, for example to read a field for a trait.
        if expr.span.is_empty() {
            return true;
        }
        match self.target {
            SymbolTarget::Local { local_id, .. } => {
                if let HirExprKind::Local(id) | HirExprKind::Move { local: id, .. } = &expr.kind
                    && id == local_id
                {
                    self.read(expr.span);
                }
            }
            SymbolTarget::Def(def) => self.definition(expr, *def),
            SymbolTarget::Field {
                owner_def,
                field_index,
                ..
            } => self.field(expr, *owner_def, *field_index),
            SymbolTarget::EnumCase { enum_def, tag, .. } => {
                if let HirExprKind::EnumUnit {
                    enum_def: def,
                    tag: case,
                }
                | HirExprKind::Call {
                    target:
                        CallTarget::EnumVariant {
                            enum_def: def,
                            tag: case,
                        },
                    ..
                } = &expr.kind
                    && (def, case) == (enum_def, tag)
                {
                    self.member(expr.span, DocumentHighlightKind::Read);
                }
            }
            SymbolTarget::Module(_) => {}
        }
        true
    }
}

impl Uses<'_> {
    fn read(&mut self, span: Span) {
        self.found.push((span, DocumentHighlightKind::Read));
    }

    /// The name of a member at the end of `full`, or all of it when the
    /// source does not spell the name.
    fn member(&mut self, full: Span, kind: DocumentHighlightKind) {
        let start = self
            .snap
            .source_map
            .snippet(full)
            .and_then(|text| text.rfind(&self.name))
            .filter(|_| !self.name.is_empty());
        self.found
            .push((start.map_or(full, |at| self.name_at(full, at)), kind));
    }

    /// The span of the symbol's name `offset` bytes into `within`.
    fn name_at(&self, within: Span, offset: usize) -> Span {
        let start = within.start.to_usize().saturating_add(offset);
        let end = start.saturating_add(self.name.len());
        Span::from_offsets(within.file, start as u32, end as u32)
    }

    fn definition(&mut self, expr: &HirExpr, wanted: DefId) {
        match &expr.kind {
            HirExprKind::ModuleLet(def) | HirExprKind::FuncRef { def_id: def, .. }
                if *def == wanted =>
            {
                self.read(expr.span);
            }
            HirExprKind::ComputedPropAccess { prop_def, .. } if *prop_def == wanted => {
                self.member(expr.span, DocumentHighlightKind::Read);
            }
            HirExprKind::Call {
                target, receiver, ..
            } if resolve_call_target_def(self.snap, target) == Some(wanted) => {
                // The receiver may contain the same name.
                let mut after = expr.span;
                if let Some(receiver) = receiver
                    && receiver.span.file == after.file
                    && receiver.span.end >= after.start
                {
                    after.start = receiver.span.end;
                }
                let start = self
                    .snap
                    .source_map
                    .snippet(after)
                    .and_then(|text| text.find(&self.name))
                    .filter(|_| !self.name.is_empty());
                self.read(start.map_or(expr.span, |at| self.name_at(after, at)));
            }
            _ => {}
        }
    }

    fn field(&mut self, expr: &HirExpr, owner: DefId, index: usize) {
        match &expr.kind {
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                ..
            } if *field_index == index && receiver.ty.nominal_def() == Some(owner) => {
                self.member(expr.span, DocumentHighlightKind::Read);
            }
            HirExprKind::Call {
                target:
                    CallTarget::StructInit {
                        struct_def: def, ..
                    }
                    | CallTarget::StructCopy {
                        struct_def: def, ..
                    }
                    | CallTarget::ClassInit { class_def: def, .. },
                ..
            } if *def == owner => {
                if let Some(text) = self.snap.source_map.snippet(expr.span)
                    && let Some(at) = text.find(&format!("{}:", self.name))
                {
                    self.found
                        .push((self.name_at(expr.span, at), DocumentHighlightKind::Write));
                }
            }
            _ => {}
        }
    }

    /// Names assigned in `place`, the text before the new value. Skip
    /// subscripts and members, as in `(a, acc[i].next) = ...`.
    fn written_names(&mut self, place: Span) {
        let Some(text) = self.snap.source_map.snippet(place) else {
            return;
        };
        let mut depth = 0usize;
        let mut after_dot = false;
        let mut at = 0usize;
        while let Some(&byte) = text.as_bytes().get(at) {
            let start = at;
            at += 1;
            match byte {
                b'=' if depth == 0 => break,
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                b'.' => {
                    after_dot = true;
                    continue;
                }
                _ if byte.is_ascii_whitespace() => continue,
                _ if byte.is_ascii_alphabetic() || byte == b'_' => {
                    while text
                        .as_bytes()
                        .get(at)
                        .copied()
                        .is_some_and(is_ident_continue)
                    {
                        at += 1;
                    }
                    if depth == 0 && !after_dot && text.get(start..at) == Some(&self.name) {
                        self.found
                            .push((self.name_at(place, start), DocumentHighlightKind::Write));
                    }
                }
                _ => {}
            }
            after_dot = false;
        }
    }

    fn type_names(&mut self, wanted: DefId) {
        let snap = self.snap;
        for (&file, ast) in &snap.ast_files {
            let module = snap.module_for_file(file).unwrap_or(snap.ctx.root_module);
            ast::visit::Visitor::visit_source_file(
                &mut TypeNames(|qualifier: Option<&Ident>, name: &Ident| {
                    if resolve_type_name(snap, module, qualifier, name) == Some(wanted) {
                        self.found.push((name.span, DocumentHighlightKind::Read));
                    }
                }),
                ast,
            );
        }
    }
}

fn assigns_local(target: &HirAssignTarget, id: LocalId) -> bool {
    match target {
        HirAssignTarget::Local(local) => *local == id,
        HirAssignTarget::Tuple(parts) => parts.iter().any(|part| assigns_local(part, id)),
        _ => false,
    }
}

/// Calls a function with each type or trait name in the source, and with the
/// module or type that qualifies it.
pub(super) struct TypeNames<F>(pub F);

impl<'ast, F> ast::visit::Visitor<'ast> for TypeNames<F>
where
    F: FnMut(Option<&'ast Ident>, &'ast Ident),
{
    fn visit_type(&mut self, ty: &'ast TypeExpr) {
        if let TypeKind::Path { segments } = &ty.kind {
            match segments.as_slice() {
                [name] => (self.0)(None, &name.name),
                [qualifier, name] => (self.0)(Some(&qualifier.name), &name.name),
                _ => {}
            }
        }
        ast::visit::walk_type(self, ty);
    }

    fn visit_trait_name(&mut self, path: &'ast ast::Path) {
        match path.segments.as_slice() {
            [name] => (self.0)(None, name),
            [qualifier, name] => (self.0)(Some(qualifier), name),
            _ => {}
        }
    }
}

pub(super) fn resolve_type_name(
    snap: &AnalysisSnapshot,
    module: ModuleId,
    qualifier: Option<&Ident>,
    name: &Ident,
) -> Option<DefId> {
    let in_test = in_test_body(snap, name.span.file, name.span.start);
    match qualifier {
        Some(qualifier) => {
            resolve_qualified_def(&snap.ctx, module, &qualifier.name, &name.name, in_test)
        }
        None => resolve_visible_type(&snap.ctx, module, &name.name, in_test),
    }
}
