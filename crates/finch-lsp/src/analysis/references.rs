//! Every place that names one symbol. Typed bodies supply uses of values,
//! members and cases. Type and trait names come from the source tree,
//! because typed bodies do not keep the spelling of a type.

use finch_diagnostics::{DiagnosticBag, Span};
use finch_sema::hir::{CallNames, HirAssignTarget};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirExpr, HirExprKind, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
    LocalId, ModuleId,
};
use finch_syntax::ast::{self, DeclKind, Ident, TypeExpr, TypeKind};
use finch_syntax::lexer::token::TokenKind;

use crate::analysis::goto::{SymbolTarget, declaration_span, find_local_decl_in_package};
use crate::analysis::{
    in_test_body, resolve_call_target_def, resolve_module_qualifier, resolve_qualified_def,
    resolve_visible_type,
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
        SymbolTarget::Module(module) => return imports_of(snap, *module),
        _ => None,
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
    /// The name of a local, for the places that assign it.
    name: String,
    include_declaration: bool,
    found: Vec<Occurrence>,
}

impl Visitor<'_> for Uses<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        let HirStmtKind::Assign { target, value, .. } = &stmt.kind else {
            return;
        };
        match self.target {
            SymbolTarget::Local { local_id, .. } if assigns_local(target, *local_id) => {
                let mut place = stmt.span;
                if !value.span.is_dummy() && value.span.file == place.file {
                    place.end = value.span.start.min(place.end);
                }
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
                    name_span,
                    ..
                } = target
                    && index == field_index
                    && receiver.ty.nominal_def() == Some(*owner_def)
                {
                    self.found.push((*name_span, DocumentHighlightKind::Write));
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
                    name_span,
                    ..
                },
                SymbolTarget::EnumCase { enum_def, tag, .. },
            ) if (def, case) == (enum_def, tag) => self.read(*name_span),
            _ => {}
        }
        for part in pattern.children() {
            self.pattern(part);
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
                    name_span,
                }
                | HirExprKind::Call {
                    target:
                        CallTarget::EnumVariant {
                            enum_def: def,
                            tag: case,
                        },
                    names:
                        CallNames {
                            callee: name_span, ..
                        },
                    ..
                } = &expr.kind
                    && (def, case) == (enum_def, tag)
                {
                    self.read(*name_span);
                }
            }
            SymbolTarget::Module(_) => {}
        }
        true
    }
}

impl Uses<'_> {
    /// A dummy span stands for a use that the compiler added, such as the
    /// default value of a parameter. Nothing in the source names it.
    fn read(&mut self, span: Span) {
        self.found.push((span, DocumentHighlightKind::Read));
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
            HirExprKind::ComputedPropAccess {
                prop_def,
                name_span,
                ..
            } if *prop_def == wanted => self.read(*name_span),
            HirExprKind::Call { target, names, .. }
                if resolve_call_target_def(self.snap, target) == Some(wanted) =>
            {
                self.read(match target {
                    // A dummy for `.some(1)`, which does not write the type.
                    CallTarget::EnumVariant { .. } => names.case_owner,
                    // `size.copy(x: 3)` does not write it either.
                    CallTarget::StructCopy { .. } => return,
                    CallTarget::StructInit { .. } | CallTarget::ClassInit { .. } => names.callee,
                    // An operator stands for its method without a name.
                    _ if names.callee.is_dummy() => expr.span,
                    _ => names.callee,
                });
            }
            _ => {}
        }
    }

    fn field(&mut self, expr: &HirExpr, owner: DefId, index: usize) {
        match &expr.kind {
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                name_span,
                ..
            } if *field_index == index && receiver.ty.nominal_def() == Some(owner) => {
                self.read(*name_span);
            }
            HirExprKind::Call { target, names, .. } => {
                if let Some((def, fields)) = target.supplied_fields()
                    && def == owner
                {
                    let labels = fields.iter().zip(&names.labels);
                    let named = labels.filter(|(field, _)| **field == index);
                    self.found
                        .extend(named.map(|(_, label)| (*label, DocumentHighlightKind::Write)));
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
        let tokens = finch_syntax::lex(place.file, text, &mut DiagnosticBag::new());
        let mut depth = 0usize;
        let mut after_dot = false;
        for token in &tokens {
            let start = token.span.start.to_usize();
            let spelling = text.get(start..token.span.end.to_usize()).unwrap_or("");
            match &token.kind {
                TokenKind::LBracket => depth += 1,
                TokenKind::RBracket => depth = depth.saturating_sub(1),
                TokenKind::Ident(name) if depth == 0 && !after_dot && *name == self.name => {
                    self.found
                        .push((self.name_at(place, start), DocumentHighlightKind::Write));
                }
                // The assignment operator ends the place.
                _ if depth == 0 && spelling.contains('=') => break,
                _ => {}
            }
            after_dot = matches!(token.kind, TokenKind::Dot | TokenKind::QuestionDot);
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
